//! Time-weighted inventory, with integer time.

/// Accumulates the position over time, starting flat at `start`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inventory {
    start: i64,
    last_time: i64,
    position: i64,
    /// Σ q · dt and Σ q² · dt, exact.
    weighted_sum: i128,
    weighted_sq_sum: i128,
    max_abs: u64,
}

/// Summary of an [`Inventory`] over [start, end].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InventorySummary {
    /// Time-weighted mean position, in quantity units.
    pub mean: f64,
    /// Time-weighted variance of the position, in quantity units squared.
    pub variance: f64,
    /// Largest |position| reached.
    pub max_abs: u64,
    /// end − start, in time units.
    pub duration: i64,
}

impl Inventory {
    /// Flat from `start` on.
    pub fn new(start: i64) -> Inventory {
        Inventory {
            start,
            last_time: start,
            ..Inventory::default()
        }
    }

    /// The position changes to `position` at `time`. A time before the last one counts as
    /// the last one.
    pub fn update(&mut self, time: i64, position: i64) {
        let t = time.max(self.last_time);
        let dt = i128::from(t - self.last_time);
        let q = i128::from(self.position);
        self.weighted_sum += q * dt;
        self.weighted_sq_sum += q * q * dt;
        self.last_time = t;
        self.position = position;
        self.max_abs = self.max_abs.max(position.unsigned_abs());
    }

    /// Summary over [start, `end`].
    pub fn finish(mut self, end: i64) -> InventorySummary {
        let q = self.position;
        self.update(end, q);
        let duration = self.last_time - self.start;
        if duration <= 0 {
            return InventorySummary {
                max_abs: self.max_abs,
                ..InventorySummary::default()
            };
        }
        let t = i128::from(duration);
        let mean = self.weighted_sum as f64 / t as f64;
        // Variance = (T Σq²dt − (Σq dt)²) / T², formed exactly when it fits in i128.
        let variance = match (
            self.weighted_sq_sum.checked_mul(t),
            self.weighted_sum.checked_mul(self.weighted_sum),
        ) {
            (Some(a), Some(b)) => (a - b) as f64 / (t as f64 * t as f64),
            _ => self.weighted_sq_sum as f64 / t as f64 - mean * mean,
        };
        InventorySummary {
            mean,
            variance: variance.max(0.0),
            max_abs: self.max_abs,
            duration,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Position 0 on [0, 2), 4 on [2, 6), −2 on [6, 10]:
    /// mean = (16 − 8) / 10 = 0.8, E[q²] = (64 + 16) / 10 = 8, variance 7.36.
    #[test]
    fn inventory_is_time_weighted() {
        let mut r = Inventory::new(0);
        r.update(1, 0);
        r.update(2, 4);
        r.update(6, -2);
        let s = r.finish(10);
        assert!((s.mean - 0.8).abs() < 1e-12);
        assert!((s.variance - 7.36).abs() < 1e-12);
        assert_eq!(s.max_abs, 4);
        assert_eq!(s.duration, 10);
    }

    /// A start other than 0 and an update out of order: position 3 on [100, 104), 1 on
    /// [104, 108]; the update at 102 comes after 104 and counts at 104.
    #[test]
    fn start_and_late_updates() {
        let mut r = Inventory::new(100);
        r.update(100, 3);
        r.update(104, 5);
        r.update(102, 1);
        let s = r.finish(108);
        assert!((s.mean - 2.0).abs() < 1e-12);
        assert!((s.variance - 1.0).abs() < 1e-12);
        assert_eq!(s.max_abs, 5);
    }

    #[test]
    fn empty_span_is_zero() {
        let mut r = Inventory::new(5);
        r.update(5, -7);
        let s = r.finish(5);
        assert_eq!(
            (s.mean, s.variance, s.max_abs, s.duration),
            (0.0, 0.0, 7, 0)
        );
    }
}
