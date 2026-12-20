//! Fill rules with hand-computed expectations. Prices are half-units (200 = 100.0).

use std::cell::RefCell;
use std::rc::Rc;

use sentinel_backtest::sim::{
    CancelModel, CancelReason, Contract, OrderKind, RejectReason, Report, Side, SimConfig,
    Simulator,
};
use sentinel_backtest::strategy::{Fixed, Planned};
use sentinel_backtest::tardis::{BookSide, Event, L2Row, TakerSide, TradeRow};
use sentinel_backtest::Driver;

pub fn book(ts: i64, snap: bool, side: BookSide, price2: i64, amount: i64) -> Event {
    Event::Book(L2Row {
        local_ts: ts,
        ts,
        is_snapshot: snap,
        side,
        price2: Some(price2),
        amount,
    })
}

pub fn trade(ts: i64, taker: TakerSide, price2: i64, amount: i64) -> Event {
    Event::Trade(TradeRow {
        local_ts: ts,
        ts,
        id: ts,
        side: taker,
        price2: Some(price2),
        price_e2: price2 * 50,
        amount,
    })
}

const BID: BookSide = BookSide::Bid;
const ASK: BookSide = BookSide::Ask;
const SELL: TakerSide = TakerSide::Sell;
const BUY: TakerSide = TakerSide::Buy;
const POST: OrderKind = OrderKind::Limit { post_only: true };

fn limit(at: i64, side: Side, price2: i64, qty: i64) -> Planned {
    Planned {
        at,
        side,
        price2,
        qty,
        kind: POST,
    }
}

struct Run {
    d: Driver,
    log: Rc<RefCell<Vec<Report>>>,
}

impl Run {
    fn new(cfg: SimConfig, plan: Vec<Planned>) -> Run {
        let f = Fixed::new(plan);
        let log = f.log.clone();
        let sim = Simulator::new(cfg, Box::new(f)).keep_fills();
        Run {
            d: Driver::new(vec![sim]),
            log,
        }
    }
    fn feed(&mut self, events: &[Event]) {
        for e in events {
            self.d.handle(e);
        }
    }
    fn ahead(&self, id: u64) -> Option<i64> {
        self.d.sims[0].ahead(id)
    }
    /// (order id, price2, quantity, maker) of every fill so far.
    fn fills(&self) -> Vec<(u64, i64, i64, bool)> {
        self.d.sims[0]
            .fills
            .iter()
            .flatten()
            .filter_map(|r| match *r {
                Report::Fill {
                    id,
                    price2,
                    qty,
                    maker,
                    ..
                } => Some((id, price2, qty, maker)),
                _ => None,
            })
            .collect()
    }
}

fn cfg(window_us: i64, model: CancelModel) -> SimConfig {
    SimConfig {
        window_us,
        cancel_model: model,
        ..SimConfig::default()
    }
}

/// Book: bid 200 × 30, ask 202 × 10, at t = 1.
fn opening() -> Vec<Event> {
    vec![book(1, true, BID, 200, 30), book(1, true, ASK, 202, 10)]
}

#[test]
fn a_resting_order_joins_the_back_and_trades_consume_the_queue_first() {
    let mut r = Run::new(cfg(0, CancelModel::Back), vec![limit(0, Side::Buy, 200, 5)]);
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1)]);
    // Placed at the end of the t = 1 group, active from then on: 30 lots ahead.
    assert_eq!(r.ahead(1), Some(30));
    // A sell of 20 at 200: 10 left ahead, no fill.
    r.feed(&[trade(200, SELL, 200, 20)]);
    assert_eq!(r.ahead(1), Some(10));
    assert!(r.fills().is_empty());
    // A sell of 15: 10 ahead, then our 5.
    r.feed(&[trade(300, SELL, 200, 15)]);
    assert_eq!(r.fills(), vec![(1, 200, 5, true)]);
    assert_eq!(r.ahead(1), None);
}

#[test]
fn several_own_orders_at_one_level_fill_in_queue_order() {
    let plan = vec![limit(0, Side::Buy, 200, 5), limit(0, Side::Buy, 200, 5)];
    let mut r = Run::new(cfg(0, CancelModel::Back), plan);
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1)]);
    assert_eq!((r.ahead(1), r.ahead(2)), (Some(30), Some(30)));
    // 37 sold: 30 market lots, our first 5, then 2 of our second.
    r.feed(&[trade(200, SELL, 200, 37)]);
    assert_eq!(r.fills(), vec![(1, 200, 5, true), (2, 200, 2, true)]);
    assert_eq!(r.ahead(2), Some(0));
}

#[test]
fn a_trade_through_the_price_fills_up_to_its_quantity() {
    let mut r = Run::new(cfg(0, CancelModel::Back), vec![limit(0, Side::Buy, 200, 5)]);
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1)]);
    // Prints below our bid: our order was passed on the way down.
    r.feed(&[trade(200, SELL, 198, 3)]);
    assert_eq!(r.fills(), vec![(1, 200, 3, true)]);
    r.feed(&[trade(300, SELL, 197, 10)]);
    assert_eq!(r.fills(), vec![(1, 200, 3, true), (1, 200, 2, true)]);
}

#[test]
fn displayed_quantity_at_or_through_the_price_fills_once() {
    let mut r = Run::new(cfg(0, CancelModel::Back), vec![limit(0, Side::Buy, 200, 5)]);
    r.feed(&opening());
    // An ask appears at our bid: 3 lots fill at the end of the group.
    r.feed(&[book(100, false, ASK, 200, 3), book(110, false, BID, 199, 1)]);
    assert_eq!(r.fills(), vec![(1, 200, 3, true)]);
    // It grows to 4: one new lot, the 3 taken stay taken.
    r.feed(&[book(120, false, ASK, 200, 4), book(130, false, BID, 199, 2)]);
    assert_eq!(r.fills().last(), Some(&(1, 200, 1, true)));
    // An ask through our price fills the last lot.
    r.feed(&[
        book(140, false, ASK, 199, 10),
        book(150, false, BID, 198, 1),
    ]);
    assert_eq!(r.fills().last(), Some(&(1, 200, 1, true)));
    let total: i64 = r.fills().iter().map(|f| f.2).sum();
    assert_eq!(total, 5);
}

/// Bid 200: 30 lots, our order, then 20 lots joining behind it (level 50).
fn queue_with_volume_behind(model: CancelModel) -> Run {
    let mut r = Run::new(cfg(10, model), vec![limit(0, Side::Buy, 200, 5)]);
    r.feed(&opening());
    r.feed(&[book(50, false, BID, 200, 50)]);
    assert_eq!(r.ahead(1), Some(30));
    r
}

#[test]
fn an_unmatched_decrease_is_a_cancellation_after_the_window() {
    // 10 lots leave at t = 100 and no trade explains them; resolved after t = 110.
    // back: 30; proportional: 30 − ⌊10·30/50⌋ = 24; front: 20.
    for (model, want) in [
        (CancelModel::Back, 30),
        (CancelModel::Proportional, 24),
        (CancelModel::Front, 20),
    ] {
        let mut r = queue_with_volume_behind(model);
        r.feed(&[book(100, false, BID, 200, 40)]);
        r.feed(&[book(110, false, BID, 199, 1)]);
        assert_eq!(r.ahead(1), Some(30), "{model:?} before the window ends");
        r.feed(&[book(111, false, BID, 199, 2)]);
        assert_eq!(r.ahead(1), Some(want), "{model:?}");
    }
}

#[test]
fn a_decrease_matched_by_a_trade_in_either_order_counts_once() {
    for model in [
        CancelModel::Back,
        CancelModel::Proportional,
        CancelModel::Front,
    ] {
        // Book update first, trade 5 µs later.
        let mut r = queue_with_volume_behind(model);
        r.feed(&[book(100, false, BID, 200, 40), trade(105, SELL, 200, 10)]);
        r.feed(&[book(200, false, BID, 199, 1)]);
        assert_eq!(r.ahead(1), Some(20), "{model:?} book first");
        // Trade first.
        let mut r = queue_with_volume_behind(model);
        r.feed(&[trade(100, SELL, 200, 10), book(105, false, BID, 200, 40)]);
        r.feed(&[book(200, false, BID, 199, 1)]);
        assert_eq!(r.ahead(1), Some(20), "{model:?} trade first");
    }
}

#[test]
fn changes_received_before_an_order_arrived_are_not_cancellations_ahead_of_it() {
    // 10 lots leave at t = 100 (pending); our order arrives at t = 150 and counts them
    // ahead (30) because a trade may still explain them.
    let plan = vec![limit(150, Side::Buy, 200, 5)];
    let opening_then = |r: &mut Run| {
        r.feed(&opening());
        r.feed(&[
            book(100, false, BID, 200, 20),
            book(150, false, BID, 199, 1),
        ]);
        r.feed(&[book(160, false, BID, 198, 1)]);
        assert_eq!(r.ahead(1), Some(30));
    };
    // Explained by a later trade: the trade moves the queue by 10.
    let mut r = Run::new(cfg(1_000, CancelModel::Back), plan.clone());
    opening_then(&mut r);
    r.feed(&[trade(300, SELL, 200, 10), book(400, false, BID, 198, 2)]);
    assert_eq!(r.ahead(1), Some(20));
    r.feed(&[book(2_000, false, BID, 198, 3)]);
    assert_eq!(r.ahead(1), Some(20));
    // Never explained: a cancellation from before the order arrived leaves its count.
    let mut r = Run::new(cfg(1_000, CancelModel::Back), plan);
    opening_then(&mut r);
    r.feed(&[book(2_000, false, BID, 198, 3)]);
    assert_eq!(r.ahead(1), Some(20));
}

#[test]
fn a_cancellation_from_before_arrival_is_removed_even_with_volume_behind() {
    // As above, but 30 lots join behind the order (level 50), so the level does not cap
    // the count: the 10 cancelled before arrival come off it under every model.
    for model in [
        CancelModel::Back,
        CancelModel::Proportional,
        CancelModel::Front,
    ] {
        let mut r = Run::new(cfg(1_000, model), vec![limit(150, Side::Buy, 200, 5)]);
        r.feed(&opening());
        r.feed(&[
            book(100, false, BID, 200, 20),
            book(150, false, BID, 199, 1),
        ]);
        r.feed(&[book(160, false, BID, 200, 50)]);
        assert_eq!(r.ahead(1), Some(30), "{model:?}");
        r.feed(&[book(2_000, false, BID, 198, 3)]);
        assert_eq!(r.ahead(1), Some(20), "{model:?}");
    }
}

#[test]
fn a_later_own_order_never_stands_ahead_of_an_earlier_one() {
    // A rests with 30 ahead. 10 lots leave (not explained by any trade); B arrives while
    // they are unresolved and counts them (30 ahead). Volume joins behind both (level 50).
    // When the window ends, A keeps 30 under the back model and B loses the 10 counted
    // before it arrived: 20, but it cannot stand ahead of A, so 30.
    let plan = vec![limit(0, Side::Buy, 200, 5), limit(150, Side::Buy, 200, 5)];
    let mut r = Run::new(cfg(1_000, CancelModel::Back), plan);
    r.feed(&opening());
    r.feed(&[
        book(100, false, BID, 200, 20),
        book(150, false, BID, 199, 1),
    ]);
    r.feed(&[book(160, false, BID, 200, 50)]);
    assert_eq!((r.ahead(1), r.ahead(2)), (Some(30), Some(30)));
    r.feed(&[book(2_000, false, BID, 198, 3)]);
    assert_eq!((r.ahead(1), r.ahead(2)), (Some(30), Some(30)));
}

#[test]
fn a_trade_received_before_an_order_arrived_is_taken_off_the_queue() {
    let plan = vec![limit(150, Side::Buy, 200, 5)];
    let start = |r: &mut Run| {
        r.feed(&opening());
        // 10 sold at t = 100, the book not updated yet.
        r.feed(&[trade(100, SELL, 200, 10), book(150, false, BID, 199, 1)]);
        r.feed(&[book(160, false, BID, 198, 1)]);
        assert_eq!(r.ahead(1), Some(20));
    };
    // The decrease arrives: it was the trade's, nothing more moves.
    let mut r = Run::new(cfg(1_000, CancelModel::Front), plan.clone());
    start(&mut r);
    r.feed(&[
        book(300, false, BID, 200, 20),
        book(2_000, false, BID, 198, 2),
    ]);
    assert_eq!(r.ahead(1), Some(20));
    // The level never falls (the print was not displayed volume): the 10 come back.
    let mut r = Run::new(cfg(1_000, CancelModel::Front), plan);
    start(&mut r);
    r.feed(&[book(2_000, false, BID, 198, 2)]);
    assert_eq!(r.ahead(1), Some(30));
}

#[test]
fn a_snapshot_cancels_every_own_order() {
    let mut r = Run::new(cfg(0, CancelModel::Back), vec![limit(0, Side::Buy, 200, 5)]);
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1)]);
    assert_eq!(r.ahead(1), Some(30));
    r.feed(&[book(200, true, BID, 200, 30), book(200, true, ASK, 202, 10)]);
    r.feed(&[book(300, false, BID, 199, 1)]);
    assert_eq!(r.ahead(1), None);
    assert!(r.log.borrow().contains(&Report::Cancelled {
        id: 1,
        reason: CancelReason::Resync,
        qty_left: 5
    }));
}

#[test]
fn marketable_orders_take_displayed_depth_once() {
    let plan = vec![
        Planned {
            at: 0,
            side: Side::Buy,
            price2: 204,
            qty: 8,
            kind: OrderKind::ImmediateOrCancel,
        },
        Planned {
            at: 0,
            side: Side::Buy,
            price2: 204,
            qty: 10,
            kind: OrderKind::ImmediateOrCancel,
        },
        limit(0, Side::Buy, 204, 1),
        limit(0, Side::Buy, 201, 1),
    ];
    let mut r = Run::new(cfg(0, CancelModel::Back), plan);
    r.feed(&[
        book(1, true, BID, 200, 30),
        book(1, true, ASK, 202, 5),
        book(1, true, ASK, 204, 10),
        book(100, false, BID, 199, 1),
    ]);
    // First: 5 at 202, 3 at 204. Second: the 7 left at 204, 3 cancelled.
    assert_eq!(
        r.fills(),
        vec![(1, 202, 5, false), (1, 204, 3, false), (2, 204, 7, false)]
    );
    let log = r.log.borrow();
    assert!(log.contains(&Report::Cancelled {
        id: 2,
        reason: CancelReason::ImmediateOrCancel,
        qty_left: 3
    }));
    // Post-only at 204 would cross (nothing is left there, but 202 and 204 are displayed:
    // all taken, so it does not cross).
    assert!(log.contains(&Report::Accepted { id: 3, ahead: 0 }));
    assert!(log.contains(&Report::Accepted { id: 4, ahead: 0 }));
}

#[test]
fn a_post_only_order_that_would_take_is_rejected() {
    let mut r = Run::new(cfg(0, CancelModel::Back), vec![limit(0, Side::Buy, 202, 1)]);
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1)]);
    assert!(r.log.borrow().contains(&Report::Rejected {
        id: 1,
        reason: RejectReason::WouldCross
    }));
}

#[test]
fn an_order_takes_effect_after_the_latency() {
    let c = SimConfig {
        latency_us: 50,
        ..cfg(0, CancelModel::Back)
    };
    let mut r = Run::new(c, vec![limit(0, Side::Buy, 200, 5)]);
    r.feed(&opening());
    // Decided at t = 1, live at t = 51. A sale at t = 30 happens before it exists.
    r.feed(&[trade(30, SELL, 200, 100)]);
    assert!(r.fills().is_empty());
    assert_eq!(r.ahead(1), None);
    // Data received at t = 51 is applied first: the level is 40 when it arrives.
    r.feed(&[book(51, false, BID, 200, 40)]);
    assert_eq!(r.ahead(1), None);
    r.feed(&[book(52, false, BID, 199, 1)]);
    assert_eq!(r.ahead(1), Some(40));
}

#[test]
fn fees_and_cash_for_linear_and_inverse_contracts() {
    // Linear: buy 10 at 100.0 as maker with a 1 bp rebate: cash −1000 + 0.1.
    let c = SimConfig {
        maker_fee_bp: -1.0,
        contract: Contract::Linear,
        ..cfg(0, CancelModel::Back)
    };
    let mut r = Run::new(c, vec![limit(0, Side::Buy, 200, 10)]);
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1), trade(200, SELL, 199, 10)]);
    let a = &r.d.sims[0].account;
    assert_eq!(a.position, 10);
    assert!((a.cash - (-1000.0 + 0.1)).abs() < 1e-9, "{}", a.cash);
    assert!((a.fees - (-0.1)).abs() < 1e-12);
    // Marked at 110.0: −999.9 + 1100.
    assert!((a.equity(Contract::Linear, Some(220)).unwrap_or(0.0) - 100.1).abs() < 1e-9);

    // Inverse: buy 1000 USD at 100.0 as taker, 5 bp: +10 BTC − 0.005 BTC.
    let c = SimConfig {
        taker_fee_bp: 5.0,
        contract: Contract::Inverse,
        ..cfg(0, CancelModel::Back)
    };
    let plan = vec![Planned {
        at: 0,
        side: Side::Buy,
        price2: 200,
        qty: 1000,
        kind: OrderKind::ImmediateOrCancel,
    }];
    let mut r = Run::new(c, plan);
    r.feed(&[
        book(1, true, BID, 198, 30),
        book(1, true, ASK, 200, 5000),
        book(100, false, BID, 197, 1),
    ]);
    let a = &r.d.sims[0].account;
    assert_eq!(a.position, 1000);
    assert!((a.cash - 9.995).abs() < 1e-12, "{}", a.cash);
    // Marked at 110.0: 9.995 − 1000/110.
    let eq = a.equity(Contract::Inverse, Some(220)).unwrap_or(0.0);
    assert!((eq - (9.995 - 1000.0 / 110.0)).abs() < 1e-12);
}

#[test]
fn a_buy_aggressor_fills_own_asks_symmetrically() {
    let mut r = Run::new(
        cfg(0, CancelModel::Back),
        vec![limit(0, Side::Sell, 202, 4)],
    );
    r.feed(&opening());
    r.feed(&[book(100, false, BID, 199, 1)]);
    assert_eq!(r.ahead(1), Some(10));
    r.feed(&[trade(200, BUY, 202, 12)]);
    assert_eq!(r.fills(), vec![(1, 202, 2, true)]);
    r.feed(&[trade(300, BUY, 203, 5)]);
    assert_eq!(r.fills().last(), Some(&(1, 202, 2, true)));
    assert_eq!(r.d.sims[0].account.position, -4);
}

/// Markouts on the replayed mid, linear contract in USD. A maker buy of 5 at 100.0 fills at
/// t = 200 with the mid at 100.5 (bid 200, ask 202 half-units): ES = 5 · 0.5 = 2.5. At
/// t = 300 the ask moves to 204: mid 101. At the 1 000 µs horizon (t = 1 200) the mid is 101:
/// RS = 5 · (101 − 100) = 5, AS = 2.5 − 5 = −2.5; the final mid is 101, so IR = 0 and the
/// total is 5, the account's equity. The 0 µs horizon resolves at the mid in force at
/// t = 200, 100.5: RS = 2.5, AS = 0. The 5 000 µs horizon ends after the last event: censored.
#[test]
fn markouts_and_attribution_on_the_replayed_mid() {
    let f = Fixed::new(vec![limit(0, Side::Buy, 200, 5)]);
    let sim = Simulator::new(
        SimConfig {
            contract: Contract::Linear,
            ..cfg(0, CancelModel::Back)
        },
        Box::new(f),
    )
    .with_metrics(&[0, 1_000, 5_000], 1)
    .unwrap();
    let mut d = Driver::new(vec![sim]);
    let mut evs = opening();
    evs.extend([
        book(100, false, BID, 199, 1),
        trade(200, SELL, 200, 40),
        book(300, false, ASK, 202, 0),
        book(300, false, ASK, 204, 5),
        book(2_000, false, BID, 198, 1),
    ]);
    for e in &evs {
        d.handle(e);
    }
    d.finish();
    let s = &mut d.sims[0];
    assert_eq!(s.account.position, 5);
    let (m, inv) = s.take_metrics().unwrap();
    let a = m.attribution;
    assert_eq!(a.spread_capture.to_f64(), 2.5);
    assert_eq!(a.adverse_selection.to_f64(), -2.5);
    assert_eq!(a.inventory_revaluation.to_f64(), 0.0);
    assert_eq!(a.total.to_f64(), 5.0);
    assert_eq!(s.account.equity(Contract::Linear, Some(202)), Some(5.0));
    assert_eq!(m.final_mid, Some(404));
    assert_eq!((m.maker_fills, m.taker_fills), (1, 0));
    let h0 = m.curve[0].maker;
    assert_eq!(h0.realised_spread.to_f64(), 2.5);
    assert_eq!(h0.adverse_selection.to_f64(), 0.0);
    assert_eq!(m.curve[1].maker.realised_spread.to_f64(), 5.0);
    assert_eq!(
        m.curve[1].maker.price_markout(Contract::Linear.metrics()),
        1.0
    );
    assert_eq!(m.curve[2].censored, 1);
    // Position 0 from t = 1 to 200, 5 from 200 to 2 000: mean 5 · 1 800 / 1 999.
    assert!((inv.mean - 5.0 * 1_800.0 / 1_999.0).abs() < 1e-12);
    assert_eq!(inv.max_abs, 5);
}

/// A crossing fill (rule 4) at the end of a group uses the mid before that group. Own ask
/// 5 at 101.5 (203 half-units) rests from t = 1, mid 100.5. The group at t = 300 removes the
/// ask at 202, adds an ask at 204 and a bid at 203, which crosses the own ask: a maker sell of
/// 5 at 101.5 against the mid of 100.5, ES = −5 · (100.5 − 101.5) = 5. The group's own mid,
/// 101.75, would give −1.25.
#[test]
fn a_crossing_fill_uses_the_mid_before_its_group() {
    let f = Fixed::new(vec![limit(0, Side::Sell, 203, 5)]);
    let sim = Simulator::new(
        SimConfig {
            contract: Contract::Linear,
            ..cfg(0, CancelModel::Back)
        },
        Box::new(f),
    )
    .with_metrics(&[1_000], 0)
    .unwrap();
    let mut d = Driver::new(vec![sim]);
    let mut evs = opening();
    evs.extend([
        book(100, false, BID, 199, 1),
        book(300, false, ASK, 202, 0),
        book(300, false, ASK, 204, 10),
        book(300, false, BID, 203, 5),
        book(2_000, false, BID, 198, 1),
    ]);
    for e in &evs {
        d.handle(e);
    }
    d.finish();
    let s = &mut d.sims[0];
    assert_eq!(s.account.position, -5);
    let (m, _) = s.take_metrics().unwrap();
    assert_eq!(m.maker_fills, 1);
    assert_eq!(m.attribution.spread_capture.to_f64(), 5.0);
}
