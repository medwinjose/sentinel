//! The latent fundamental value of the simulated asset.
//!
//! V(t) is an integer number of ticks that moves on a fixed time grid of step
//! Δ seconds: at each grid time it goes up one tick with probability p, down
//! one tick with probability p, and otherwise stays, with p = σ² · Δ / 2, so
//! its variance per second is σ² ticks². Between grid times it is constant.
//!
//! One tick per grid step cannot carry more than one tick² per step, so for
//! σ² · Δ > 1 the path is a scaled walk instead: a sum S of fair ±1 flips,
//! `FLIPS` of them at each of `SUBSTEPS` times per grid step, and
//! V = V(0) + round(S · √(σ² · Δ / (SUBSTEPS · FLIPS))), whose variance per
//! second is again σ². The flips do not depend on σ², so runs with one seed
//! and different σ² share one path up to its scale.
//!
//! The path is drawn from its own generator and depends only on that
//! generator and on the grid, not on which agents are present or when they
//! act, so two runs with the same seed and different agents share one path.
//! It uses integer arithmetic, comparisons of uniform draws, and one square
//! root and multiplication that IEEE 754 rounds exactly (no `ln` or `exp`),
//! so the path is the same on every platform.
//!
//! No agent other than the informed trader observes V. The price is pulled
//! towards V only by the informed trader's orders.

use rand::rngs::StdRng;
use rand::{Rng, RngExt};

/// Smallest and largest admitted value of V, in ticks; the walk is reflected
/// back inside these bounds (a guard: the standard runs stay far from them).
const MIN_VALUE: i64 = 1;

/// Times per grid step at which the scaled walk moves, and flips at each (the
/// bits of one draw).
const SUBSTEPS: u32 = 8;
const FLIPS: u32 = u64::BITS;

/// State of the scaled walk: V(0), the sum S of the flips, and ticks per flip.
struct ScaledWalk {
    initial: i64,
    sum: i64,
    ticks_per_flip: f64,
}

pub struct Fundamental {
    value: i64,
    step_seconds: f64,
    /// Probability of an up move, and of a down move, at each grid time.
    p_move: f64,
    /// Set when σ² · Δ > 1; `step_seconds` is then Δ / `SUBSTEPS`.
    scaled: Option<ScaledWalk>,
    /// Index of the last step applied; step k is at k · `step_seconds`.
    steps_done: u64,
    rng: StdRng,
}

impl Fundamental {
    /// `sigma_sq` in ticks² per second (below 0 or not finite counts as 0)
    /// and `step_seconds` Δ in seconds (1 s if not positive).
    pub fn new(initial: i64, sigma_sq: f64, step_seconds: f64, rng: StdRng) -> Self {
        let step_seconds = if step_seconds > 0.0 {
            step_seconds
        } else {
            1.0
        };
        let sigma_sq = if sigma_sq.is_finite() {
            sigma_sq.max(0.0)
        } else {
            0.0
        };
        let per_step = sigma_sq * step_seconds;
        let initial = initial.max(MIN_VALUE);
        let scaled = (per_step > 1.0).then(|| ScaledWalk {
            initial,
            sum: 0,
            ticks_per_flip: (per_step / f64::from(SUBSTEPS * FLIPS)).sqrt(),
        });
        Self {
            value: initial,
            step_seconds: if scaled.is_some() {
                step_seconds / f64::from(SUBSTEPS)
            } else {
                step_seconds
            },
            p_move: (per_step / 2.0).min(0.5),
            scaled,
            steps_done: 0,
            rng,
        }
    }

    /// Probability of a one-tick up move (and of a down move) per grid step;
    /// not used by the scaled walk (σ² · Δ > 1).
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
            if let Some(w) = self.scaled.as_mut() {
                w.sum += 2 * i64::from(self.rng.next_u64().count_ones()) - i64::from(FLIPS);
                let moved = (w.sum as f64 * w.ticks_per_flip).round() as i64;
                self.value = (w.initial + moved).max(MIN_VALUE);
                continue;
            }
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

    /// The variance per second equals σ² on both sides of σ² · Δ = 1, the
    /// largest a one-tick step can carry: 400 paths of 100 s, so the estimate
    /// has a relative standard error of √(2/400) = 7 %; the limit is 4 of them.
    #[test]
    fn variance_per_second_is_sigma_sq_at_any_size() {
        for sigma_sq in [1.0, 9.0, 11.0, 65.0, 204.46] {
            let sum: f64 = (0..400)
                .map(|seed| {
                    let rng = StdRng::seed_from_u64(seed);
                    let mut v = Fundamental::new(1_000_000, sigma_sq, 0.1, rng);
                    ((v.value_at(100.0) - 1_000_000) as f64).powi(2)
                })
                .sum();
            let ratio = sum / 400.0 / 100.0 / sigma_sq;
            assert!((ratio - 1.0).abs() < 0.28, "σ² {sigma_sq}: ratio {ratio}");
        }
    }

    /// Above σ² · Δ = 1, two variances with one seed give one path up to scale
    /// (each V rounded to a tick), and steps between calls do not matter.
    #[test]
    fn scaled_walks_share_their_path() {
        let make = |s| Fundamental::new(1_000_000, s, 0.1, StdRng::seed_from_u64(5));
        let (mut a, mut b, mut jump) = (make(50.0), make(200.0), make(50.0));
        let mut moved = 0;
        for k in 1..=2_000 {
            let t = k as f64 * 0.05;
            let (x, y) = (a.value_at(t) - 1_000_000, b.value_at(t) - 1_000_000);
            assert!((y - 2 * x).abs() <= 1, "t {t}: {x} and {y}");
            moved = moved.max(y.abs());
        }
        assert!(moved > 20);
        assert_eq!(jump.value_at(100.0), a.value_at(100.0));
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
