//! Execution of parent orders: hand-computed fills and costs, invariants on generated
//! streams, and agreement with the linear-impact cost model on a book of constant depth.
//! Prices are half-units (200 = 100.0), costs are quantity × 4 × price.

#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::rc::Rc;

use proptest::prelude::*;
use sentinel_backtest::exec::{Child, DepthProbe, Executor, Outcome, Parent};
use sentinel_backtest::sim::{CancelModel, Side, SimConfig, Simulator};
use sentinel_backtest::tardis::{BookSide, Event, L2Row, TakerSide, TradeRow};
use sentinel_backtest::Driver;

const BID: BookSide = BookSide::Bid;
const ASK: BookSide = BookSide::Ask;

fn level(t: i64, snap: bool, side: BookSide, price2: i64, amount: i64) -> Event {
    Event::Book(L2Row {
        local_ts: t,
        ts: t,
        is_snapshot: snap,
        side,
        price2: Some(price2),
        amount,
    })
}

fn trade(t: i64, side: TakerSide, price2: i64, amount: i64) -> Event {
    Event::Trade(TradeRow {
        local_ts: t,
        ts: t,
        id: t,
        side,
        price2: Some(price2),
        price_e2: price2 * 50,
        amount,
    })
}

/// Bids 199 × 20, 198 × 30; asks 201 × 20, 202 × 30: mid 100.0, 400 in marks.
fn opening() -> Vec<Event> {
    vec![
        level(1, true, BID, 199, 20),
        level(1, true, BID, 198, 30),
        level(1, true, ASK, 201, 20),
        level(1, true, ASK, 202, 30),
    ]
}

fn parent(side: Side, slots: &[i64]) -> Parent {
    Parent {
        side,
        start: 100,
        slot_us: 100,
        slots: slots.to_vec(),
    }
}

struct Run {
    d: Driver,
    out: Rc<RefCell<Vec<Outcome>>>,
}

impl Run {
    fn new(p: Vec<Parent>, child: Child, latency_us: i64) -> Run {
        let e = Executor::new(p, child, 10).unwrap();
        let out = e.outcomes.clone();
        let cfg = SimConfig {
            latency_us,
            cancel_model: CancelModel::Back,
            ..SimConfig::default()
        };
        Run {
            d: Driver::new(vec![Simulator::new(cfg, Box::new(e))]),
            out,
        }
    }
    fn feed(&mut self, events: &[Event]) {
        for e in events {
            self.d.handle(e);
        }
    }
    /// A message that changes nothing the orders depend on: it only moves the clock.
    fn tick(&mut self, times: &[i64]) {
        for t in times {
            self.d.handle(&level(*t, false, BID, 100, *t));
        }
    }
    fn only(&self) -> Outcome {
        assert_eq!(self.out.borrow().len(), 1, "one finished order");
        self.out.borrow()[0].clone()
    }
}

#[test]
fn crossing_children_pay_the_visible_depth() {
    let mut r = Run::new(vec![parent(Side::Buy, &[30, 10])], Child::Cross, 0);
    r.feed(&opening());
    r.tick(&[100, 150]);
    // 20 at 201 and 10 at 202 against a mid of 200.
    r.feed(&[
        level(200, false, ASK, 201, 0),
        level(200, false, BID, 200, 5),
    ]);
    // The mid is now 201; 10 more at 202.
    r.tick(&[210, 220]);
    let o = r.only();
    assert_eq!((o.maker_qty, o.taker_qty, o.open), (0, 40, 0));
    assert_eq!(o.arrival, 400);
    assert_eq!(o.timing, 10 * 2);
    assert_eq!(o.taker_spread, 20 * 2 + 10 * 4 + 10 * 2);
    assert_eq!(o.shortfall(), 120);
    let q: Vec<(i64, i64)> = o.fills.iter().map(|f| (f.price2, f.qty)).collect();
    assert_eq!(q, [(201, 20), (202, 10), (202, 10)]);
}

#[test]
fn a_sell_mirrors_a_buy() {
    let mut r = Run::new(vec![parent(Side::Sell, &[30])], Child::Cross, 0);
    r.feed(&opening());
    r.tick(&[100, 150, 160]);
    let o = r.only();
    assert_eq!(o.taker_spread, 20 * 2 + 10 * 4);
    assert_eq!((o.timing, o.maker_spread, o.open_spread), (0, 0, 0));
}

#[test]
fn posted_children_wait_in_the_queue_and_cross_the_rest_before_the_slot_ends() {
    let mut r = Run::new(vec![parent(Side::Buy, &[10, 0])], Child::Post, 0);
    r.feed(&opening());
    // One market order before the start, then two after it; a sweep prints twice.
    r.feed(&[trade(50, TakerSide::Buy, 201, 1)]);
    r.tick(&[100, 120]);
    r.feed(&[
        trade(125, TakerSide::Buy, 201, 1),
        trade(125, TakerSide::Buy, 202, 1),
        trade(127, TakerSide::Buy, 201, 1),
    ]);
    // 20 lots are ahead: a sale of 25 reaches 5 of ours.
    r.feed(&[trade(130, TakerSide::Sell, 199, 25)]);
    r.tick(&[140, 189]);
    assert_eq!(r.d.sims[0].qty_left(1), Some(5), "still posted");
    r.tick(&[190, 191, 192, 193]);
    let o = r.only();
    assert_eq!((o.maker_qty, o.taker_qty), (5, 5));
    assert_eq!(o.maker_spread, 5 * (2 * 199 - 400));
    assert_eq!(o.taker_spread, 5 * (2 * 201 - 400));
    assert_eq!(o.shortfall(), 0);
    let kinds: Vec<(i64, bool)> = o.fills.iter().map(|f| (f.market_orders, f.maker)).collect();
    assert_eq!(kinds, [(2, true), (3, false)]);
}

#[test]
fn a_posted_child_follows_the_touch() {
    let mut r = Run::new(vec![parent(Side::Buy, &[10])], Child::Post, 0);
    r.feed(&opening());
    r.tick(&[100, 110]);
    r.feed(&[level(120, false, BID, 200, 7)]);
    r.tick(&[121, 122, 123]);
    assert_eq!(r.d.sims[0].live_orders(), 1);
    assert_eq!(r.d.sims[0].ahead(2), Some(7), "second order, at 200");
    // The touch falls back to 199.
    r.feed(&[level(130, false, BID, 200, 0)]);
    r.tick(&[131, 132, 133]);
    assert_eq!(r.d.sims[0].ahead(3), Some(20));
}

#[test]
fn a_leaning_book_makes_the_child_cross_at_once() {
    for (side, theta, crossed) in [
        (Side::Buy, 0.5, true),
        (Side::Buy, 0.7, false),
        (Side::Sell, 0.5, false),
    ] {
        let mut r = Run::new(vec![parent(side, &[10])], Child::Lean(theta), 0);
        r.feed(&opening());
        // Sizes 80 and 20: the weighted mid lies 0.6 of the half-spread above the mid.
        r.feed(&[level(100, false, BID, 199, 80)]);
        r.tick(&[110, 120, 130]);
        assert_eq!(r.out.borrow().len() == 1, crossed, "{side:?} {theta}");
        assert_eq!(r.d.sims[0].account.taker_qty, if crossed { 10 } else { 0 });
    }
}

#[test]
fn a_lean_concerns_only_its_slot() {
    let mut r = Run::new(vec![parent(Side::Buy, &[10, 10])], Child::Lean(0.5), 0);
    r.feed(&opening());
    r.feed(&[level(100, false, BID, 199, 80)]);
    r.tick(&[110, 120]);
    assert_eq!(r.d.sims[0].account.taker_qty, 10);
    r.feed(&[level(130, false, BID, 199, 20)]);
    r.tick(&[200, 210, 220]);
    assert_eq!(r.d.sims[0].account.taker_qty, 10);
    assert_eq!(r.d.sims[0].live_orders(), 1, "posted in the second slot");
}

#[test]
fn what_the_book_cannot_fill_is_left_open_and_valued_at_the_touch() {
    let mut r = Run::new(vec![parent(Side::Buy, &[60])], Child::Cross, 0);
    r.feed(&opening());
    r.tick(&[100, 150]);
    // The book held 50 for the order; one more try at the end of the last slot, at any price.
    // Lots already taken stay taken until their level shrinks, so the level empties first.
    r.feed(&[
        level(160, false, ASK, 201, 0),
        level(161, false, ASK, 201, 4),
        level(162, false, BID, 200, 1),
    ]);
    r.tick(&[200, 201, 202]);
    let o = r.only();
    assert_eq!((o.taker_qty, o.open), (54, 6));
    // The mid has moved from 400 to 401 for the last four and for what stays open.
    assert_eq!(o.taker_spread, 20 * 2 + 30 * 4 + 4);
    assert_eq!((o.timing, o.open_spread), (4 + 6, 6));
}

#[test]
fn quantity_left_by_a_slot_is_added_to_the_next() {
    let mut r = Run::new(vec![parent(Side::Buy, &[55, 5])], Child::Cross, 0);
    r.feed(&opening());
    r.tick(&[100, 150]);
    assert_eq!(r.d.sims[0].account.taker_qty, 50);
    r.feed(&[level(160, false, ASK, 203, 40)]);
    r.tick(&[170, 199]);
    assert_eq!(r.d.sims[0].account.taker_qty, 50, "one crossing per slot");
    r.tick(&[200, 201, 202]);
    assert_eq!((r.only().taker_qty, r.only().open), (60, 0));
}

#[test]
fn the_arrival_price_is_the_mid_before_the_start() {
    let mut r = Run::new(vec![parent(Side::Buy, &[10])], Child::Cross, 0);
    r.feed(&opening());
    // The first message after the start moves the ask up by one: mid 401.
    r.feed(&[level(105, false, ASK, 201, 0)]);
    r.tick(&[110, 111]);
    let o = r.only();
    assert_eq!((o.arrival, o.timing, o.taker_spread), (400, 10, 10 * 3));
}

#[test]
fn plans_that_overlap_or_ask_for_nothing_are_refused() {
    let p = parent(Side::Buy, &[10, 10]);
    let late = |start| Parent { start, ..p.clone() };
    let new = |ps, lead| Executor::new(ps, Child::Post, lead).is_ok();
    assert!(new(vec![p.clone(), late(300)], 10));
    assert!(!new(vec![p.clone(), late(299)], 10));
    assert!(!new(vec![p.clone()], 100));
    assert!(!new(vec![parent(Side::Buy, &[0, 0])], 10));
    assert!(!new(vec![parent(Side::Buy, &[5, -1])], 10));
    assert!(!new(vec![parent(Side::Buy, &[])], 10));
}

#[test]
fn the_probe_averages_the_cost_of_crossing_both_sides() {
    let probe = DepthProbe::new(100, &[10, 40, 51]);
    let rows = probe.rows.clone();
    let mut d = Driver::new(vec![Simulator::new(SimConfig::default(), Box::new(probe))]);
    for e in opening() {
        d.handle(&e);
    }
    for t in [90, 100, 150, 199, 230, 240] {
        d.handle(&level(t, false, BID, 100, t));
    }
    let rows = rows.borrow();
    // Two probe times, two sides; the bids also hold the clock level at 100.
    assert_eq!((rows[0].samples, rows[0].short), (4, 0));
    assert!((rows[0].cost - 4.0 * 0.5).abs() < 1e-9);
    let forty = (20.0 * 0.5 + 20.0 * 1.0) / 40.0;
    assert!((rows[1].cost - 4.0 * forty).abs() < 1e-9);
    assert_eq!((rows[2].samples, rows[2].short), (2, 2));
}

/// SplitMix64.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// One lot per half-unit of price, so n lots cost n² + n marks against the mid; the mid
/// moves by the sum of four fair steps of one half-unit between slots.
fn model_run(slots: &[i64], rng: &mut Rng) -> Outcome {
    let p = Parent {
        side: Side::Buy,
        start: 100,
        slot_us: 100,
        slots: slots.to_vec(),
    };
    let mut r = Run::new(vec![p], Child::Cross, 0);
    let mut mid = 10_000;
    for k in -1..=slots.len() as i64 {
        if k >= 1 {
            let bits = rng.next();
            mid += (0..4)
                .map(|b| ((bits >> b) & 1) as i64 * 2 - 1)
                .sum::<i64>();
        }
        let t = 100 + 100 * k;
        for i in 1..=60 {
            r.d.handle(&level(t, true, BID, mid - i, 1));
            r.d.handle(&level(t, true, ASK, mid + i, 1));
        }
        r.tick(&[t + 50]);
    }
    r.only()
}

#[test]
fn costs_match_the_linear_impact_model() {
    const RUNS: usize = 1_000;
    let twap = vec![10; 30];
    // x_j = X sinh(κ(T − t_j)) / sinh(κT) with κT = 3, rounded.
    let left =
        |j: usize| (300.0 * (3.0 * (30 - j) as f64 / 30.0).sinh() / 3f64.sinh()).round() as i64;
    let front: Vec<i64> = (0..30).map(|j| left(j) - left(j + 1)).collect();
    let mut rng = Rng(61);
    for slots in [twap, front] {
        let qty: i64 = slots.iter().sum();
        assert_eq!(qty, 300);
        let cost: i64 = slots.iter().map(|n| n * n + n).sum();
        let mut open = qty;
        let mut variance = 0.0;
        for n in &slots[..29] {
            open -= n;
            variance += 16.0 * (open * open) as f64;
        }
        let timing: Vec<f64> = (0..RUNS)
            .map(|_| {
                let o = model_run(&slots, &mut rng);
                assert_eq!(o.taker_spread, cost);
                assert_eq!(o.shortfall(), cost + o.timing);
                o.timing as f64
            })
            .collect();
        let n = RUNS as f64;
        let mean = timing.iter().sum::<f64>() / n;
        let var = timing.iter().map(|t| (t - mean).powi(2)).sum::<f64>() / (n - 1.0);
        assert!(mean.abs() < 3.0 * (variance / n).sqrt(), "mean {mean}");
        assert!(
            (var / variance - 1.0).abs() < 3.0 * (2.0 / n).sqrt(),
            "variance {var} against {variance}"
        );
    }
}

fn step() -> impl Strategy<Value = (bool, bool, i64, i64)> {
    (any::<bool>(), any::<bool>(), 194i64..=206, 0i64..40)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// Whatever the market does: nothing is bought or sold twice, everything is accounted
    /// for, the parts of the cost sum to the cost computed from the fills alone, and no
    /// order is left behind.
    #[test]
    fn no_order_is_overfilled_and_the_cost_adds_up(
        steps in prop::collection::vec(step(), 80..200),
        buy in any::<bool>(),
        slots in prop::collection::vec(0i64..40, 1..6),
        child in prop_oneof![Just(Child::Post), Just(Child::Cross), Just(Child::Lean(0.3))],
        latency in prop_oneof![Just(0i64), Just(3), Just(10), Just(40)],
    ) {
        prop_assume!(slots.iter().sum::<i64>() > 0);
        let side = if buy { Side::Buy } else { Side::Sell };
        let first = parent(side, &slots);
        let second = Parent { start: 100 + 100 * slots.len() as i64, ..first.clone() };
        let mut r = Run::new(vec![first, second], child, latency);
        r.feed(&opening());
        for (i, (is_trade, bid, p, a)) in steps.iter().enumerate() {
            let t = 100 + 7 * i as i64;
            r.feed(&[if *is_trade && *a > 0 {
                let taker = if *bid { TakerSide::Sell } else { TakerSide::Buy };
                trade(t, taker, *p, *a)
            } else {
                level(t, false, if *bid { BID } else { ASK }, *p, *a)
            }]);
        }
        // A sound book again, so that both orders end.
        let end = 100 + 7 * steps.len() as i64;
        r.feed(&[level(end, true, BID, 199, 20), level(end, true, ASK, 201, 20)]);
        r.tick(&(1..400).map(|k| end + 7 * k).collect::<Vec<_>>());
        let out = r.out.borrow();
        prop_assert_eq!(out.len(), 2);
        let qty: i64 = slots.iter().sum();
        let mut filled = 0;
        for o in out.iter() {
            prop_assert_eq!(o.maker_qty + o.taker_qty + o.open, qty);
            prop_assert!(o.open >= 0);
            let done: i64 = o.fills.iter().map(|f| f.qty).sum();
            prop_assert_eq!(done, o.maker_qty + o.taker_qty);
            filled += done;
            if o.open == 0 {
                let paid: i64 = o.fills.iter().map(|f| f.qty * 2 * f.price2).sum();
                let sign = if buy { 1 } else { -1 };
                prop_assert_eq!(o.shortfall(), sign * (paid - qty * o.arrival));
            }
        }
        let acc = &r.d.sims[0].account;
        prop_assert_eq!(acc.position.abs(), filled);
        prop_assert_eq!(acc.bought_qty + acc.sold_qty, filled);
        prop_assert_eq!(r.d.sims[0].live_orders(), 0);
    }
}
