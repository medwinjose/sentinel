//! Execution metrics of the market maker, in ticks × lots.
//!
//! For a fill i of a market-maker order, with ε_i = +1 if the market maker
//! bought and −1 if it sold, price p_i, quantity q_i, the mid m_i in force when
//! the fill happened and the mid m_i(h) in force h seconds later:
//!
//! ```text
//! effective spread    ES_i    = ε_i · (m_i − p_i) · q_i
//! realised spread     RS_i(h) = ε_i · (m_i(h) − p_i) · q_i
//! adverse selection   AS_i(h) = ε_i · (m_i − m_i(h)) · q_i = ES_i − RS_i(h)
//! ```
//!
//! ES and RS are gains to the market maker; AS is a loss (the mid moved against
//! the position the fill opened). AS does not contain the fill price, so a wider
//! spread does not lower it by construction. The mid in force at time t is the
//! mid after every event with time ≤ t. RS and AS are summed over the fills
//! whose horizon ends no later than the run's last event; later fills are
//! counted as censored.

use sentinel_core::order::Side;
use sentinel_metrics::{Attribution, Contract, FeeRate, Fill, Inventory, Liquidity, Tracker};

/// Seconds to whole microseconds, the unit of every simulated time.
fn micros(seconds: f64) -> i64 {
    (seconds * 1_000_000.0).round() as i64
}

/// A mid or price in ticks to a mark (twice the ticks); simulated mids are half-ticks.
fn mark(ticks: f64) -> i64 {
    (ticks * 2.0).round() as i64
}

/// Sums of the market maker's execution metrics over a run.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MarkoutSummary {
    /// Horizon h, in seconds.
    pub horizon: f64,
    pub fills: u64,
    /// Fills whose horizon ended within the run.
    pub matured_fills: u64,
    /// Fills whose horizon ended after the run's last event.
    pub censored_fills: u64,
    /// Σ q over the matured fills, in lots.
    pub matured_quantity: f64,
    /// Σ ES over all fills, in ticks × lots.
    pub effective_spread: f64,
    /// Σ ES over the matured fills, in ticks × lots; equals
    /// `realised_spread + adverse_selection`.
    pub effective_spread_matured: f64,
    /// Σ RS(h) over the matured fills, in ticks × lots.
    pub realised_spread: f64,
    /// Σ AS(h) over the matured fills, in ticks × lots; positive is a loss.
    pub adverse_selection: f64,
    /// Σ ε_i · q_i · (m_final − m_i) over all fills: the change in value of the
    /// positions the fills opened, marked at the final mid, in ticks × lots.
    /// P&L = `effective_spread + inventory_revaluation`.
    pub inventory_revaluation: f64,
    /// The P&L split into spread capture, adverse selection at h (censored fills at
    /// the final mid), revaluation after h and fees, in exact ticks × lots; see
    /// `sentinel_metrics::markout`.
    pub attribution: Attribution,
}

impl MarkoutSummary {
    /// Realised spread per matured lot, in ticks: the mean gain at the horizon
    /// per lot traded (the horizon markout); 0 when no fill matured.
    pub fn markout_per_lot(&self) -> f64 {
        if self.matured_quantity > 0.0 {
            self.realised_spread / self.matured_quantity
        } else {
            0.0
        }
    }
}

/// Records one agent's fills and resolves each at its horizon. The simulation
/// keeps one for the market maker and one for every other agent; for an agent
/// other than the market maker, the realised spread is its horizon markout. A
/// thin adapter over `sentinel_metrics::Tracker` (linear, 2 marks per tick,
/// times in whole microseconds).
#[derive(Clone, Debug)]
pub struct MarkoutTracker {
    horizon: f64,
    /// `None` only if construction failed, which a linear contract with 2 marks per
    /// tick and a horizon that is not negative cannot do.
    inner: Option<Tracker>,
    /// Time of the last `advance`, in microseconds: the mid given there held
    /// from that time on.
    last_us: i64,
}

impl MarkoutTracker {
    /// `horizon` h is in seconds.
    pub fn new(horizon: f64) -> Self {
        let inner = Tracker::new(
            Contract::Linear { marks_per_unit: 2 },
            &[micros(horizon).max(0)],
            0,
        );
        Self {
            horizon,
            inner: inner.ok(),
            last_us: 0,
        }
    }

    /// Number of fills recorded so far.
    pub fn fills(&self) -> u64 {
        self.inner.as_ref().map_or(0, Tracker::fills)
    }

    /// Resolves every fill due strictly before `time`, at `mid_in_force`, the
    /// mid that held from the previous event up to `time`. Call it before the
    /// event at `time` is applied.
    pub fn advance(&mut self, time: f64, mid_in_force: f64) {
        let t = micros(time);
        if let Some(inner) = self.inner.as_mut() {
            inner.set_mid(self.last_us, mark(mid_in_force));
            inner.advance(t);
        }
        self.last_us = self.last_us.max(t);
    }

    /// A fill of a market-maker order at `time` (seconds). `side` is the side of
    /// the market maker's order and `mid_at_fill` the mid in force when it filled.
    pub fn record_fill(
        &mut self,
        time: f64,
        side: Side,
        price: i64,
        quantity: u64,
        mid_at_fill: f64,
    ) {
        let t = micros(time);
        let Some(inner) = self.inner.as_mut() else {
            return;
        };
        inner.set_mid(t, mark(mid_at_fill));
        inner.record_fill(Fill {
            time: t,
            side: match side {
                Side::Bid => sentinel_metrics::Side::Buy,
                Side::Ask => sentinel_metrics::Side::Sell,
            },
            mark: price.saturating_mul(2),
            qty: i64::try_from(quantity).unwrap_or(i64::MAX),
            liquidity: Liquidity::Maker,
            fee: FeeRate(0),
        });
    }

    /// Totals at the end of a run whose last event happened at `last_event_time`
    /// and left `final_mid`. Fills due at or before the last event are resolved
    /// at `final_mid`; later ones are censored.
    pub fn finish(mut self, last_event_time: f64, final_mid: f64) -> MarkoutSummary {
        let t = micros(last_event_time);
        let Some(mut inner) = self.inner.take() else {
            return MarkoutSummary {
                horizon: self.horizon,
                ..MarkoutSummary::default()
            };
        };
        inner.set_mid(self.last_us.max(t), mark(final_mid));
        let s = inner.finish(t);
        let row = s.curve.first().map(|r| r.all()).unwrap_or_default();
        let censored = s.curve.first().map_or(0, |r| r.censored);
        MarkoutSummary {
            horizon: self.horizon,
            fills: s.fills,
            matured_fills: row.fills,
            censored_fills: censored,
            matured_quantity: row.qty as f64,
            effective_spread: s.attribution.spread_capture.to_f64(),
            effective_spread_matured: row.effective_spread.to_f64(),
            realised_spread: row.realised_spread.to_f64(),
            adverse_selection: row.adverse_selection.to_f64(),
            inventory_revaluation: s.revaluation_from_fill_mid.to_f64(),
            attribution: s.attribution,
        }
    }
}

/// Time-weighted inventory over a run, starting flat at time 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InventoryRisk {
    inner: Inventory,
}

impl Default for InventoryRisk {
    fn default() -> Self {
        Self {
            inner: Inventory::new(0),
        }
    }
}

/// Summary of [`InventoryRisk`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct InventorySummary {
    /// Time-weighted mean inventory, in lots.
    pub mean: f64,
    /// Time-weighted variance of the inventory, in lots².
    pub variance: f64,
    /// Largest |inventory| reached, in lots.
    pub max_abs: u64,
}

impl InventoryRisk {
    /// The inventory changes to `inventory` at `time` (seconds).
    pub fn update(&mut self, time: f64, inventory: i64) {
        self.inner.update(micros(time), inventory);
    }

    /// Summary over [0, `end_time`].
    pub fn finish(self, end_time: f64) -> InventorySummary {
        let s = self.inner.finish(micros(end_time));
        InventorySummary {
            mean: s.mean,
            variance: s.variance,
            max_abs: s.max_abs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-computed example, horizon 5 s:
    /// - t = 1: bid fills 2 lots at 99 with mid 100. ES = +1·(100 − 99)·2 = 2.
    /// - t = 2: ask fills 1 lot at 103 with mid 102. ES = −1·(102 − 103)·1 = 1.
    /// - mid 104 from t = 5.5 on, 101 from t = 6.5 on; last event t = 8, final mid 101.
    ///
    /// Fill 1 is due at 6: the mid in force then is 104.
    /// RS = (104 − 99)·2 = 10, AS = 2 − 10 = −8 (the mid rose after a buy: a gain).
    /// Fill 2 is due at 7: mid 101. RS = −(101 − 103) = 2, AS = 1 − 2 = −1.
    /// Revaluation at 101: 2·(101 − 100) − 1·(101 − 102) = 3.
    /// P&L: cash = −198 + 103 = −95, inventory 1 at 101, so 6 = ES 3 + revaluation 3.
    #[test]
    fn hand_computed_fills() {
        let mut t = MarkoutTracker::new(5.0);
        t.advance(1.0, 100.0);
        t.record_fill(1.0, Side::Bid, 99, 2, 100.0);
        t.advance(2.0, 100.0);
        t.record_fill(2.0, Side::Ask, 103, 1, 102.0);
        t.advance(5.5, 102.0);
        t.advance(6.5, 104.0); // fill 1 (due 6) resolves at 104
        t.advance(8.0, 101.0); // fill 2 (due 7) resolves at 101
        let s = t.finish(8.0, 101.0);
        assert_eq!(s.fills, 2);
        assert_eq!(s.matured_fills, 2);
        assert_eq!(s.censored_fills, 0);
        assert_eq!(s.effective_spread, 3.0);
        assert_eq!(s.effective_spread_matured, 3.0);
        assert_eq!(s.realised_spread, 12.0);
        assert_eq!(s.adverse_selection, -9.0);
        assert_eq!(s.inventory_revaluation, 3.0);
        assert_eq!(s.effective_spread + s.inventory_revaluation, 6.0);
        // Horizon markout per lot: RS 12 over 3 matured lots.
        assert_eq!(s.matured_quantity, 3.0);
        assert_eq!(s.markout_per_lot(), 4.0);
    }

    /// A sell followed by a rise of the mid is adverse selection (a loss), and
    /// it does not depend on the fill price: AS = −1 · (100 − 104) · 3 = 12.
    #[test]
    fn adverse_move_is_a_positive_cost_independent_of_price() {
        let cost_at = |price: i64| {
            let mut t = MarkoutTracker::new(1.0);
            t.record_fill(0.0, Side::Ask, price, 3, 100.0);
            t.advance(2.0, 104.0);
            t.finish(2.0, 104.0)
        };
        let tight = cost_at(101);
        let wide = cost_at(110);
        assert_eq!(tight.adverse_selection, 12.0);
        assert_eq!(wide.adverse_selection, 12.0);
        assert_eq!(tight.effective_spread, 3.0);
        assert_eq!(wide.effective_spread, 30.0);
        assert_eq!(tight.realised_spread, -9.0);
        assert_eq!(wide.realised_spread, 18.0);
    }

    /// The same move after a buy is a gain: AS = +1 · (100 − 104) · 3 = −12.
    #[test]
    fn favourable_move_is_a_negative_cost() {
        let mut t = MarkoutTracker::new(1.0);
        t.record_fill(0.0, Side::Bid, 99, 3, 100.0);
        t.advance(2.0, 104.0);
        assert_eq!(t.finish(2.0, 104.0).adverse_selection, -12.0);
    }

    /// The mid in force at the horizon includes an event exactly at the horizon.
    #[test]
    fn event_at_the_horizon_counts() {
        let mut t = MarkoutTracker::new(5.0);
        t.record_fill(1.0, Side::Bid, 100, 1, 100.0);
        t.advance(6.0, 100.0); // the event at 6 has not happened yet: not resolved
        t.advance(7.0, 107.0); // mid after the event at 6 is 107
        let s = t.finish(7.0, 50.0);
        assert_eq!(s.realised_spread, 7.0);
    }

    #[test]
    fn fills_beyond_the_last_event_are_censored() {
        let mut t = MarkoutTracker::new(5.0);
        t.record_fill(1.0, Side::Bid, 100, 1, 100.0);
        t.record_fill(4.0, Side::Bid, 100, 1, 100.0);
        // Fill 1 is due at 6, exactly the last event; fill 2 at 9.
        let s = t.finish(6.0, 103.0);
        assert_eq!((s.matured_fills, s.censored_fills), (1, 1));
        assert_eq!(s.realised_spread, 3.0);
        assert_eq!(s.effective_spread_matured, 0.0);
        assert_eq!(s.effective_spread, 0.0);
    }

    /// Inventory 0 on [0, 2), 4 on [2, 6), −2 on [6, 10]:
    /// mean = (16 − 8) / 10 = 0.8, E[q²] = (64 + 16) / 10 = 8, variance 7.36.
    #[test]
    fn inventory_is_time_weighted() {
        let mut r = InventoryRisk::default();
        r.update(1.0, 0);
        r.update(2.0, 4);
        r.update(6.0, -2);
        let s = r.finish(10.0);
        assert!((s.mean - 0.8).abs() < 1e-12);
        assert!((s.variance - 7.36).abs() < 1e-12);
        assert_eq!(s.max_abs, 4);
    }
}
