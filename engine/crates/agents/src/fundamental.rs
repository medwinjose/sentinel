//! The latent fundamental value of the simulated asset.
//!
//! V(t) is an integer number of ticks that moves on a fixed time grid of step
//! Δ seconds: at each grid time it goes up one tick with probability p, down
//! one tick with probability p, and otherwise stays, with p = σ² · Δ / 2, so
//! its variance per second is σ² ticks². Between grid times it is constant.
//!
//! The path is drawn from its own generator and depends only on that
//! generator and on the grid, not on which agents are present or when they
//! act, so two runs with the same seed and different agents share one path.
//! It uses integer arithmetic and comparisons of uniform draws only (no `ln`
//! or `exp`), so the path is the same on every platform.
//!
//! No agent other than the informed trader observes V. The price is pulled
//! towards V only by the informed trader's orders.

use rand::rngs::StdRng;
use rand::RngExt;

/// Smallest and largest admitted value of V, in ticks; the walk is reflected
/// back inside these bounds (a guard: the standard runs stay far from them).
const MIN_VALUE: i64 = 1;

pub struct Fundamental {
    value: i64,
    step_seconds: f64,
    /// Probability of an up move, and of a down move, at each grid time.
    p_move: f64,
    /// Index of the last grid time applied; grid time k is at k · Δ.
    steps_done: u64,
    rng: StdRng,
}

impl Fundamental {
    /// `sigma_sq` in ticks² per second and `step_seconds` Δ in seconds, with
    /// σ² · Δ ≤ 1 so that p ≤ 1/2. Values outside that range are clamped.
    pub fn new(initial: i64, sigma_sq: f64, step_seconds: f64, rng: StdRng) -> Self {
        let step_seconds = if step_seconds > 0.0 {
            step_seconds
        } else {
            1.0
        };
        let p_move = (sigma_sq.max(0.0) * step_seconds / 2.0).min(0.5);
        Self {
            value: initial.max(MIN_VALUE),
            step_seconds,
            p_move,
            steps_done: 0,
            rng,
        }
    }

    /// Probability of a one-tick up move (and of a down move) per grid step.
    pub fn p_move(&self) -> f64 {
        self.p_move
    }

    /// V at time `t` seconds: every grid step at or before `t` has been
    /// applied. Times must not decrease from one call to the next; an
    /// earlier time returns the value at the latest time already reached.
    pub fn value_at(&mut self, t: f64) -> i64 {
        // Whole grid steps up to t; the small margin keeps a time that is an
        // exact multiple of Δ from landing one step short through rounding.
        let target = if t > 0.0 {
            ((t / self.step_seconds) + 1e-9).floor() as u64
        } else {
            0
        };
        while self.steps_done < target {
            self.steps_done += 1;
            let u: f64 = self.rng.random();
            if u < self.p_move {
                self.value += 1;
            } else if u < 2.0 * self.p_move {
                self.value = (self.value - 1).max(MIN_VALUE);
            }
        }
        self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;

    fn walk(seed: u64) -> Fundamental {
        Fundamental::new(100_000, 1.0, 0.1, StdRng::seed_from_u64(seed))
    }

    #[test]
    fn move_probability_follows_from_variance_and_step() {
        assert!((walk(1).p_move() - 0.05).abs() < 1e-15);
    }

    /// The path does not depend on the times at which it is read.
    #[test]
    fn path_does_not_depend_on_read_times() {
        let mut dense = walk(7);
        let mut sparse = walk(7);
        let mut at_100 = 0;
        for k in 0..=10_000 {
            let v = dense.value_at(k as f64 * 0.01);
            if k == 10_000 {
                at_100 = v;
            }
        }
        assert_eq!(sparse.value_at(37.25), {
            let mut again = walk(7);
            again.value_at(37.25)
        });
        assert_eq!(sparse.value_at(100.0), at_100);
    }

    /// Over 200,000 steps with p = 0.05 the counts of up and down moves are
    /// near 10,000 each (standard deviation about 97), and each move is one tick.
    #[test]
    fn moves_are_single_ticks_at_the_set_rate() {
        let mut f = walk(3);
        let (mut up, mut down) = (0u64, 0u64);
        let mut prev = f.value_at(0.0);
        for k in 1..=200_000u64 {
            let v = f.value_at(k as f64 * 0.1);
            match v - prev {
                1 => up += 1,
                -1 => down += 1,
                0 => {}
                d => panic!("step of {d} ticks"),
            }
            prev = v;
        }
        assert!((9_500..=10_500).contains(&up), "up {up}");
        assert!((9_500..=10_500).contains(&down), "down {down}");
    }

    #[test]
    fn value_is_constant_between_grid_times() {
        let mut f = walk(11);
        let a = f.value_at(5.0);
        let b = f.value_at(5.099);
        assert_eq!(a, b);
    }
}
