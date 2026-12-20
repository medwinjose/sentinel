//! Properties of the fill model on generated streams with a fixed, non-reacting set of own
//! orders.

use std::collections::BTreeMap;

use proptest::prelude::*;
use sentinel_backtest::sim::{
    CancelModel, Contract, OrderKind, Report, Side, SimConfig, Simulator,
};
use sentinel_backtest::strategy::{Fixed, Planned};
use sentinel_backtest::tardis::{BookSide, Event, L2Row, TakerSide, TradeRow};
use sentinel_backtest::Driver;

#[derive(Clone, Debug)]
enum Step {
    Level {
        bid: bool,
        price2: i64,
        amount: i64,
    },
    Trade {
        sell: bool,
        price2: i64,
        amount: i64,
    },
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        (any::<bool>(), 194i64..=206, 0i64..60).prop_map(|(bid, price2, amount)| Step::Level {
            bid,
            price2,
            amount
        }),
        (any::<bool>(), 194i64..=206, 1i64..40).prop_map(|(sell, price2, amount)| Step::Trade {
            sell,
            price2,
            amount
        }),
    ]
}

fn own_order() -> impl Strategy<Value = (bool, i64, i64, i64)> {
    // (buy, price2, qty, placed after step)
    (any::<bool>(), 196i64..=204, 1i64..30, 0i64..40)
}

/// Events: an opening snapshot, then one step per 7 µs; trades get their own times so the
/// fills at a trade's time come from that trade only.
fn events(steps: &[Step]) -> Vec<Event> {
    let mut out = Vec::new();
    for (p, a) in [(199, 20), (198, 30), (197, 10)] {
        out.push(level(1, true, BookSide::Bid, p, a));
    }
    for (p, a) in [(201, 20), (202, 30), (203, 10)] {
        out.push(level(1, true, BookSide::Ask, p, a));
    }
    for (i, s) in steps.iter().enumerate() {
        let t = 100 + 7 * i as i64;
        out.push(match *s {
            Step::Level {
                bid,
                price2,
                amount,
            } => {
                let side = if bid { BookSide::Bid } else { BookSide::Ask };
                level(t, false, side, price2, amount)
            }
            Step::Trade {
                sell,
                price2,
                amount,
            } => Event::Trade(TradeRow {
                local_ts: t,
                ts: t,
                id: t,
                side: if sell {
                    TakerSide::Sell
                } else {
                    TakerSide::Buy
                },
                price2: Some(price2),
                price_e2: price2 * 50,
                amount,
            }),
        });
    }
    out
}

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

struct Outcome {
    filled: BTreeMap<u64, i64>,
    fills: Vec<Report>,
    position: i64,
    cash: f64,
    fees: f64,
    trade_qty_at: BTreeMap<i64, i64>,
}

fn run(
    model: CancelModel,
    window_us: i64,
    steps: &[Step],
    orders: &[(bool, i64, i64, i64)],
) -> Outcome {
    let plan: Vec<Planned> = orders
        .iter()
        .map(|&(buy, price2, qty, after)| Planned {
            at: 100 + 7 * after,
            side: if buy { Side::Buy } else { Side::Sell },
            price2,
            qty,
            kind: OrderKind::Limit { post_only: true },
        })
        .collect();
    let cfg = SimConfig {
        window_us,
        cancel_model: model,
        maker_fee_bp: 1.5,
        taker_fee_bp: 4.0,
        contract: Contract::Inverse,
        ..SimConfig::default()
    };
    let sim = Simulator::new(cfg, Box::new(Fixed::new(plan))).keep_fills();
    let mut d = Driver::new(vec![sim]);
    let evs = events(steps);
    let mut trade_qty_at = BTreeMap::new();
    for e in &evs {
        if let Event::Trade(t) = e {
            trade_qty_at.insert(t.local_ts, t.amount);
        }
        d.handle(e);
    }
    d.finish();
    let s = &d.sims[0];
    let fills = s.fills.clone().unwrap_or_default();
    let mut filled = BTreeMap::new();
    for f in &fills {
        if let Report::Fill { id, qty, .. } = f {
            *filled.entry(*id).or_insert(0) += qty;
        }
    }
    Outcome {
        filled,
        fills,
        position: s.account.position,
        cash: s.account.cash,
        fees: s.account.fees,
        trade_qty_at,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    #[test]
    fn fills_are_ordered_by_cancel_model(
        steps in prop::collection::vec(step(), 1..40),
        orders in prop::collection::vec(own_order(), 1..5),
        window in prop_oneof![Just(0i64), Just(10), Just(30)],
    ) {
        let back = run(CancelModel::Back, window, &steps, &orders);
        let prop = run(CancelModel::Proportional, window, &steps, &orders);
        let front = run(CancelModel::Front, window, &steps, &orders);
        for id in 1..=orders.len() as u64 {
            let b = back.filled.get(&id).copied().unwrap_or(0);
            let p = prop.filled.get(&id).copied().unwrap_or(0);
            let f = front.filled.get(&id).copied().unwrap_or(0);
            prop_assert!(f >= p && p >= b, "order {id}: front {f} proportional {p} back {b}");
        }
    }

    #[test]
    fn fills_respect_quantities_and_accounts_add_up(
        steps in prop::collection::vec(step(), 1..40),
        orders in prop::collection::vec(own_order(), 1..5),
        model in prop_oneof![
            Just(CancelModel::Back),
            Just(CancelModel::Proportional),
            Just(CancelModel::Front)
        ],
        window in prop_oneof![Just(0i64), Just(10), Just(30)],
    ) {
        // Ids follow the plan sorted by time (stable), as `Fixed` assigns them.
        let mut orders = orders;
        orders.sort_by_key(|o| o.3);
        let o = run(model, window, &steps, &orders);
        // No order beyond its quantity.
        for (id, q) in &o.filled {
            let qty = orders[(*id - 1) as usize].2;
            prop_assert!(*q <= qty, "order {id} filled {q} of {qty}");
        }
        // Own fills at a trade's time come from that trade only: at most its quantity.
        let mut at_time: BTreeMap<i64, i64> = BTreeMap::new();
        for f in &o.fills {
            if let Report::Fill { local_ts, qty, .. } = f {
                *at_time.entry(*local_ts).or_insert(0) += qty;
            }
        }
        for (t, q) in &at_time {
            if let Some(tq) = o.trade_qty_at.get(t) {
                prop_assert!(q <= tq, "t {t}: own fills {q} from a trade of {tq}");
            }
        }
        // Position, cash and fees are sums over the fills.
        let (mut pos, mut cash, mut fees) = (0i64, 0f64, 0f64);
        for f in &o.fills {
            if let Report::Fill { side, price2, qty, maker, .. } = *f {
                let sign = if side == Side::Buy { 1 } else { -1 };
                pos += sign * qty;
                let btc = qty as f64 / (price2 as f64 / 2.0);
                let fee = btc * ((if maker { 1.5 } else { 4.0 }) / 10_000.0);
                cash += sign as f64 * btc - fee;
                fees += fee;
            }
        }
        prop_assert_eq!(pos, o.position);
        prop_assert_eq!(cash, o.cash);
        prop_assert_eq!(fees, o.fees);
    }

    #[test]
    fn the_same_stream_gives_the_same_fills(
        steps in prop::collection::vec(step(), 1..40),
        orders in prop::collection::vec(own_order(), 1..5),
    ) {
        let a = run(CancelModel::Proportional, 10, &steps, &orders);
        let b = run(CancelModel::Proportional, 10, &steps, &orders);
        prop_assert_eq!(a.fills, b.fills);
    }
}

/// One run with metrics: own orders are post-only limits or immediate-or-cancel orders.
// A test helper: clippy's test exemption covers only `#[test]` functions.
#[allow(clippy::unwrap_used)]
fn run_with_metrics(
    contract: Contract,
    fees_bp: (f64, f64),
    steps: &[Step],
    orders: &[(bool, i64, i64, i64)],
    ioc: &[bool],
) -> (sentinel_metrics::Summary, Option<f64>, Vec<Report>) {
    let plan: Vec<Planned> = orders
        .iter()
        .zip(ioc.iter().cycle())
        .map(|(&(buy, price2, qty, after), &ioc)| Planned {
            at: 100 + 7 * after,
            side: if buy { Side::Buy } else { Side::Sell },
            price2,
            qty,
            kind: if ioc {
                OrderKind::ImmediateOrCancel
            } else {
                OrderKind::Limit { post_only: true }
            },
        })
        .collect();
    let cfg = SimConfig {
        window_us: 10,
        maker_fee_bp: fees_bp.0,
        taker_fee_bp: fees_bp.1,
        contract,
        ..SimConfig::default()
    };
    let sim = Simulator::new(cfg, Box::new(Fixed::new(plan)))
        .keep_fills()
        .with_metrics(&[0, 7, 50, 400], 1)
        .unwrap();
    let mut d = Driver::new(vec![sim]);
    for e in &events(steps) {
        d.handle(e);
    }
    d.finish();
    let (bp, _, ap, _) = d.replay.book.top();
    let mark = (bp > 0 && ap > 0).then_some(bp + ap);
    let s = &mut d.sims[0];
    // The account marked at the final mid, (best bid + best ask) / 4 in price units.
    let equity = mark.map(|m| {
        let p = m as f64 / 4.0;
        match contract {
            Contract::Linear => s.account.cash + s.account.position as f64 * p,
            Contract::Inverse => s.account.cash - s.account.position as f64 / p,
        }
    });
    let fills = s.fills.clone().unwrap_or_default();
    let (summary, _) = s.take_metrics().unwrap();
    (summary, equity, fills)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    /// Linear contract, integer prices, no fees: the attribution total is the account's
    /// equity at the final mid exactly.
    #[test]
    fn attribution_equals_equity_exactly_without_fees(
        steps in prop::collection::vec(step(), 1..40),
        orders in prop::collection::vec(own_order(), 1..6),
        ioc in prop::collection::vec(any::<bool>(), 1..6),
    ) {
        let (m, equity, fills) = run_with_metrics(Contract::Linear, (0.0, 0.0), &steps, &orders, &ioc);
        let a = m.attribution;
        prop_assert_eq!(a.sum(), a.total);
        prop_assert_eq!(m.fills as usize, fills.len());
        if let Some(e) = equity {
            prop_assert_eq!(a.total.to_f64(), e);
        }
        let takers = fills.iter().filter(|f| matches!(f, Report::Fill { maker: false, .. })).count();
        prop_assert_eq!(m.taker_fills as usize, takers);
    }

    /// With fees, and for the inverse contract, the attribution total agrees with the
    /// account's equity within 1e-9 of the gross notional.
    #[test]
    fn attribution_agrees_with_equity_with_fees(
        steps in prop::collection::vec(step(), 1..40),
        orders in prop::collection::vec(own_order(), 1..6),
        ioc in prop::collection::vec(any::<bool>(), 1..6),
        inverse in any::<bool>(),
        maker_bp in -2.0f64..5.0,
        taker_bp in 0.0f64..10.0,
    ) {
        let contract = if inverse { Contract::Inverse } else { Contract::Linear };
        let (m, equity, fills) = run_with_metrics(contract, (maker_bp, taker_bp), &steps, &orders, &ioc);
        let a = m.attribution;
        prop_assert_eq!(a.sum(), a.total);
        let mut gross = 1e-12;
        for f in &fills {
            if let Report::Fill { price2, qty, .. } = *f {
                let p = price2 as f64 / 2.0;
                gross += match contract {
                    Contract::Linear => qty as f64 * p,
                    Contract::Inverse => qty as f64 / p,
                };
            }
        }
        if let Some(e) = equity {
            prop_assert!((a.total.to_f64() - e).abs() <= 1e-9 * gross, "{} vs {}", a.total.to_f64(), e);
        }
    }
}
