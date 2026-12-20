//! Hand-computed markouts and attributions.

use sentinel_metrics::{Contract, FeeRate, Fill, Liquidity, Side, Tracker};

fn fill(time: i64, side: Side, mark: i64, qty: i64, liquidity: Liquidity, fee_bp: f64) -> Fill {
    Fill {
        time,
        side,
        mark,
        qty,
        liquidity,
        fee: FeeRate::from_bp(fee_bp),
    }
}

/// Linear contract in ticks (2 marks per tick), times in tenths of a second, horizon 50:
/// - mid 100 from t = 0; at t = 10 a maker buy of 2 at 99: ES = 2 · (100 − 99) = 2;
/// - mid 102 from t = 15; at t = 20 a taker sell of 1 at 103: ES = −1 · (102 − 103) = 1;
/// - mid 104 from t = 55, 101 from t = 65; the last event is at t = 80.
///
/// Fill 1 is due at 60, where the mid is 104: RS = 2 · (104 − 99) = 10, AS = 2 − 10 = −8.
/// Fill 2 is due at 70, where the mid is 101: RS = −1 · (101 − 103) = 2, AS = 1 − 2 = −1.
/// IR = 2 · (101 − 104) − 1 · (101 − 101) = −6. Total = 3 + 9 − 6 = 6 = cash −95 + 1 · 101.
/// Price markout: (2 · 5 + 1 · 2) / 3 = 4 ticks.
// A test helper: clippy's test exemption covers only `#[test]` functions.
#[allow(clippy::unwrap_used)]
fn example(horizons: &[i64], primary: usize) -> Tracker {
    let mut t = Tracker::new(Contract::linear(2).unwrap(), horizons, primary).unwrap();
    t.set_mid(0, 200);
    t.record_fill(fill(10, Side::Buy, 198, 2, Liquidity::Maker, 0.0));
    t.set_mid(15, 204);
    t.record_fill(fill(20, Side::Sell, 206, 1, Liquidity::Taker, 0.0));
    t.set_mid(55, 208);
    t.set_mid(65, 202);
    t.advance(80);
    t
}

#[test]
fn hand_computed_linear_attribution() {
    let s = example(&[50], 0).finish(80);
    let a = s.attribution;
    assert_eq!(a.spread_capture.to_f64(), 3.0);
    assert_eq!(a.adverse_selection.to_f64(), -9.0);
    assert_eq!(a.inventory_revaluation.to_f64(), -6.0);
    assert_eq!(a.fees.to_f64(), 0.0);
    assert_eq!(a.total.to_f64(), 6.0);
    assert_eq!(a.sum(), a.total);
    assert_eq!(s.cash.to_f64(), -95.0);
    assert_eq!(s.position, 1);
    assert_eq!(s.revaluation_from_fill_mid.to_f64(), 3.0);
    assert_eq!(s.final_mid, Some(202));
    let row = s.curve[0];
    assert_eq!(row.censored, 0);
    let all = row.all();
    assert_eq!((all.fills, all.qty), (2, 3));
    assert_eq!(all.effective_spread.to_f64(), 3.0);
    assert_eq!(all.realised_spread.to_f64(), 12.0);
    assert_eq!(all.adverse_selection.to_f64(), -9.0);
    assert_eq!(all.price_markout(Contract::linear(2).unwrap()), 4.0);
    // Maker: fill 1 only; taker: fill 2 only.
    assert_eq!(row.maker.realised_spread.to_f64(), 10.0);
    assert_eq!(row.maker.adverse_selection.to_f64(), -8.0);
    assert_eq!(row.taker.realised_spread.to_f64(), 2.0);
    assert_eq!(row.taker.adverse_selection.to_f64(), -1.0);
    assert_eq!((s.maker_fills, s.taker_fills, s.fills, s.qty), (1, 1, 2, 3));
}

/// Horizons 0, 50 and 100, attribution at 50. At h = 0 fill 1 (due 10) resolves at the mid
/// in force at 10, 100: RS = 2, AS = 0; fill 2 (due 20) at 102: RS = 1, AS = 0. At h = 100
/// both are due after the last event (80): censored.
#[test]
fn several_horizons() {
    let s = example(&[0, 50, 100], 1).finish(80);
    assert_eq!(s.attribution.horizon, 50);
    assert_eq!(s.attribution.total.to_f64(), 6.0);
    assert_eq!(s.attribution.censored, 0);
    let h0 = s.curve[0].all();
    assert_eq!(h0.realised_spread.to_f64(), 3.0);
    assert_eq!(h0.adverse_selection.to_f64(), 0.0);
    // (2 · (200 − 198) + (−1) · (204 − 206)) marks / 3 lots / 2 = 1 tick.
    assert_eq!(h0.price_markout(Contract::linear(2).unwrap()), 1.0);
    assert_eq!(s.curve[1].all().realised_spread.to_f64(), 12.0);
    let h100 = s.curve[2];
    assert_eq!((h100.censored, h100.all().fills), (2, 0));
    assert_eq!(h100.all().price_markout(Contract::linear(2).unwrap()), 0.0);
}

/// With the attribution at h = 100 both fills are censored, so m_h = M = 101:
/// AS = 2 · (100 − 101) − 1 · (102 − 101) = −3, IR = 0, total still 6.
#[test]
fn censored_fills_use_the_final_mid() {
    let s = example(&[100], 0).finish(80);
    let a = s.attribution;
    assert_eq!(a.censored, 2);
    assert_eq!(a.adverse_selection.to_f64(), -3.0);
    assert_eq!(a.inventory_revaluation.to_f64(), 0.0);
    assert_eq!(a.total.to_f64(), 6.0);
    assert_eq!(a.sum(), a.total);
}

/// A mid set exactly at the horizon counts: fill at 10, horizon 45, due 55, the mid changes
/// to 104 at 55, so RS = 2 · (104 − 99) = 10.
#[test]
fn event_at_the_horizon_counts() {
    let s = example(&[45], 0).finish(80);
    assert_eq!(s.curve[0].maker.realised_spread.to_f64(), 10.0);
}

/// A fill due exactly at the last event is matured; one due after it is censored.
#[test]
fn due_at_the_last_event_matures() {
    let mut t = Tracker::new(Contract::linear(2).unwrap(), &[5], 0).unwrap();
    t.set_mid(0, 200);
    t.record_fill(fill(1, Side::Buy, 200, 1, Liquidity::Maker, 0.0));
    t.record_fill(fill(4, Side::Buy, 200, 1, Liquidity::Maker, 0.0));
    t.set_mid(6, 206);
    let s = t.finish(6);
    assert_eq!((s.curve[0].all().fills, s.curve[0].censored), (1, 1));
    assert_eq!(s.curve[0].all().realised_spread.to_f64(), 3.0);
}

/// Fees: 2.5 bp on the maker buy (notional 198) and 5 bp on the taker sell (103):
/// 0.0495 + 0.0515 = 0.101; total 6 − 0.101.
#[test]
fn linear_fees() {
    let mut t = Tracker::new(Contract::linear(2).unwrap(), &[50], 0).unwrap();
    t.set_mid(0, 200);
    t.record_fill(fill(10, Side::Buy, 198, 2, Liquidity::Maker, 2.5));
    t.set_mid(15, 204);
    t.record_fill(fill(20, Side::Sell, 206, 1, Liquidity::Taker, 5.0));
    t.set_mid(55, 208);
    t.set_mid(65, 202);
    let s = t.finish(80);
    let a = s.attribution;
    assert!((a.fees.to_f64() - 0.101).abs() < 1e-15);
    assert!((a.total.to_f64() - 5.899).abs() < 1e-14);
    assert_eq!(a.sum(), a.total);
    // Fees do not enter the markouts.
    assert_eq!(s.curve[0].all().realised_spread.to_f64(), 12.0);
}

/// A rebate (negative fee) raises the total.
#[test]
fn rebates_are_negative_fees() {
    let mut t = Tracker::new(Contract::linear(1).unwrap(), &[1], 0).unwrap();
    t.set_mid(0, 1_000);
    t.record_fill(fill(0, Side::Buy, 1_000, 10, Liquidity::Maker, -1.0));
    let s = t.finish(5);
    // Notional 10 · 1 000 = 10 000 at −1 bp: −1.
    assert!((s.attribution.fees.to_f64() + 1.0).abs() < 1e-12);
    assert!((s.attribution.total.to_f64() - 1.0).abs() < 1e-12);
}

/// Inverse contract with prices in half-dollars (marks 4 per dollar), P&L in BTC. A maker
/// buy of 1 000 USD at 100 000 with the mid at 100 001; mid 100 010 at the horizon; final
/// 100 020. ES = 1000 (1/100000 − 1/100001), AS = 1000 (1/100010 − 1/100001),
/// IR = 1000 (1/100010 − 1/100020), total = 1000 (1/100000 − 1/100020).
#[test]
fn hand_computed_inverse_attribution() {
    let c = Contract::inverse(4).unwrap();
    let mut t = Tracker::new(c, &[1_000_000], 0).unwrap();
    t.set_mid(0, 400_004);
    t.record_fill(fill(100, Side::Buy, 400_000, 1_000, Liquidity::Maker, 0.0));
    t.set_mid(500_000, 400_040);
    t.set_mid(2_000_000, 400_080);
    let s = t.finish(2_000_000);
    let a = s.attribution;
    let q = 1000.0;
    // Each reciprocal is rounded to the nearest 2⁻⁶⁴ BTC per USD, so 1 000 USD carry at most a
    // few 1e-17 BTC of rounding.
    let close = |x: f64, y: f64| (x - y).abs() < 1e-16;
    assert!(close(
        a.spread_capture.to_f64(),
        q * (1.0 / 100_000.0 - 1.0 / 100_001.0)
    ));
    assert!(close(
        a.adverse_selection.to_f64(),
        q * (1.0 / 100_010.0 - 1.0 / 100_001.0)
    ));
    assert!(close(
        a.inventory_revaluation.to_f64(),
        q * (1.0 / 100_010.0 - 1.0 / 100_020.0)
    ));
    assert!(close(
        a.total.to_f64(),
        q * (1.0 / 100_000.0 - 1.0 / 100_020.0)
    ));
    assert_eq!(a.sum(), a.total);
    // The mid rose after a buy: adverse selection is a gain (negative).
    assert!(a.adverse_selection.0 < 0);
    // Price markout in dollars: (100 010 − 100 000) = 10.
    assert_eq!(s.curve[0].all().price_markout(c), 10.0);
    // A sell of the same at the same marks has every term negated.
    let mut u = Tracker::new(c, &[1_000_000], 0).unwrap();
    u.set_mid(0, 400_004);
    u.record_fill(fill(100, Side::Sell, 400_000, 1_000, Liquidity::Maker, 0.0));
    u.set_mid(500_000, 400_040);
    u.set_mid(2_000_000, 400_080);
    let v = u.finish(2_000_000).attribution;
    assert_eq!(v.spread_capture, -a.spread_capture);
    assert_eq!(v.adverse_selection, -a.adverse_selection);
    assert_eq!(v.total, -a.total);
}

/// Inverse fees are on the notional in the asset: 1 000 USD at 100 000 is 0.01 BTC; 5 bp of
/// it is 5e-6 BTC.
#[test]
fn inverse_fees() {
    let c = Contract::inverse(4).unwrap();
    let mut t = Tracker::new(c, &[1], 0).unwrap();
    t.set_mid(0, 400_000);
    t.record_fill(fill(0, Side::Sell, 400_000, 1_000, Liquidity::Taker, 5.0));
    let a = t.finish(10).attribution;
    assert!((a.fees.to_f64() - 5e-6).abs() < 1e-18);
    assert!((a.total.to_f64() + 5e-6).abs() < 1e-18);
}

#[test]
fn invalid_inputs_are_counted_and_ignored() {
    let c = Contract::inverse(4).unwrap();
    let mut t = Tracker::new(c, &[1], 0).unwrap();
    // A fill before any mid takes its own price as the mid.
    t.record_fill(fill(0, Side::Buy, 400_000, 10, Liquidity::Maker, 0.0));
    t.set_mid(1, 0); // not a valid inverse mark
    t.record_fill(fill(2, Side::Buy, 0, 10, Liquidity::Maker, 0.0));
    t.record_fill(fill(2, Side::Buy, 400_000, 0, Liquidity::Maker, 0.0));
    t.record_fill(fill(1, Side::Sell, 400_000, 10, Liquidity::Maker, 0.0)); // late
    let s = t.finish(3);
    assert_eq!(s.fills_without_mid, 2);
    assert_eq!(s.invalid_mids, 1);
    assert_eq!(s.invalid_fills, 2);
    assert_eq!(s.out_of_order, 1);
    assert_eq!(s.fills, 2);
    assert_eq!(s.final_mid, None);
    // No mid: everything at the fill price, P&L 0.
    assert_eq!(s.attribution.total.0, 0);
    assert_eq!(s.attribution.spread_capture.0, 0);
}

#[test]
fn bad_construction_is_refused() {
    let c = Contract::linear(2).unwrap();
    assert!(Tracker::new(c, &[], 0).is_err());
    assert!(Tracker::new(c, &[5], 1).is_err());
    assert!(Tracker::new(c, &[5, -1], 0).is_err());
    assert!(Tracker::new(Contract::Linear { marks_per_unit: 3 }, &[5], 0).is_err());
}
