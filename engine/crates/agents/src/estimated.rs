//! Values of the estimated configuration, taken from data, written by
//! `python -m sentinel_analysis.empirical.agent_calibration` from the first six days of
//! Deribit BTC-PERPETUAL data (`docs/evidence/agent-calibration.json`). One tick is 0.5 USD,
//! one lot 10 USD, time in seconds. Do not edit by hand.

/// Baseline μ of the noise trader's arrivals, per second.
pub const NOISE_MU: f64 = 34.514828363;
/// Jump α of the noise trader's arrival intensity, per second.
pub const NOISE_ALPHA: f64 = 14.153088008;
/// Decay β of the noise trader's arrival intensity, per second.
pub const NOISE_BETA: f64 = 28.275732436;
/// Probability that a noise arrival crosses the spread.
pub const NOISE_P_CROSS: f64 = 0.010076061;
/// θ: imbalance reaction of crossing orders.
pub const NOISE_IMBALANCE_REACTION: f64 = 0.786351729;
/// Mean lifetime of a resting noise order, seconds.
pub const NOISE_MEAN_LIFETIME: f64 = 0.586210218;
/// μ of the placement law P(d) ∝ (d + 1)^−(1+μ).
pub const NOISE_PLACEMENT_EXPONENT: f64 = -0.356908189;
/// ψ: the market maker's imbalance weight, ticks.
pub const MM_IMBALANCE_WEIGHT: f64 = 4.033233898;
/// σ² of the fundamental value and of the market maker, ticks² per second.
pub const SIGMA_SQ: f64 = 204.459379;
/// κ of the market maker, per tick.
pub const MM_KAPPA: f64 = 1.048471585;
/// Quantiles (0, 1, …, 100 %) of passive order sizes, lots.
#[rustfmt::skip]
pub const PASSIVE_SIZES: [u64; 101] = [
    1, 2, 8, 10, 13, 17, 20, 25, 30, 36,
    43, 49, 49, 49, 49, 49, 50, 50, 50, 50,
    53, 66, 82, 100, 113, 130, 154, 179, 200, 210,
    239, 250, 266, 286, 299, 319, 335, 361, 388, 418,
    476, 504, 549, 550, 550, 550, 597, 639, 660, 686,
    747, 806, 824, 824, 824, 825, 907, 923, 924, 968,
    1000, 1000, 1006, 1099, 1099, 1099, 1099, 1099, 1100, 1100,
    1100, 1145, 1254, 1299, 1300, 1406, 1502, 1682, 1848, 1949,
    2000, 2100, 2238, 2461, 2500, 2599, 2600, 2912, 3000, 3060,
    3499, 3696, 4120, 4927, 5000, 5002, 6158, 7497, 7500, 8001,
    350000,
];
/// Quantiles (0, 1, …, 100 %) of crossing order sizes, lots.
#[rustfmt::skip]
pub const CROSSING_SIZES: [u64; 101] = [
    1, 1, 1, 1, 1, 1, 1, 1, 1, 2,
    2, 3, 3, 3, 4, 4, 4, 4, 4, 4,
    5, 5, 6, 6, 6, 7, 8, 10, 10, 10,
    11, 12, 13, 14, 16, 17, 20, 20, 23, 27,
    30, 33, 37, 40, 45, 50, 55, 62, 69, 74,
    82, 90, 100, 101, 111, 123, 138, 153, 168, 180,
    198, 209, 233, 249, 277, 300, 300, 319, 351, 387,
    427, 485, 523, 600, 675, 762, 846, 929, 1000, 1007,
    1082, 1165, 1288, 1425, 1512, 1620, 1785, 1995, 2155, 2383,
    2611, 2849, 3075, 3362, 3847, 4363, 5000, 6265, 8706, 14373,
    3906000,
];
