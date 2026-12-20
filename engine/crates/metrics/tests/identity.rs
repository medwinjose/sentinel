//! The attribution sums to the total exactly, for any sequence of fills and mids.

use proptest::prelude::*;
use sentinel_metrics::{Contract, FeeRate, Fill, Liquidity, Side, Tracker, Value};

#[derive(Clone, Debug)]
enum Op {
    Mid {
        dt: i64,
        mark: i64,
    },
    Fill {
        dt: i64,
        buy: bool,
        mark: i64,
        qty: i64,
        maker: bool,
        fee: i64,
    },
}

fn mark() -> impl Strategy<Value = i64> {
    prop_oneof![1i64..2_000, 399_000i64..401_000, 1i64..2_000_000]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0i64..50, mark()).prop_map(|(dt, mark)| Op::Mid { dt, mark }),
        (
            0i64..50,
            any::<bool>(),
            mark(),
            prop_oneof![1i64..10, 1i64..1_000_000],
            any::<bool>(),
            prop_oneof![Just(0i64), -2_000_000i64..10_000_000],
        )
            .prop_map(|(dt, buy, mark, qty, maker, fee)| Op::Fill {
                dt,
                buy,
                mark,
                qty,
                maker,
                fee
            }),
    ]
}

fn contract() -> impl Strategy<Value = Contract> {
    prop_oneof![
        (0u32..4).prop_map(|e| Contract::Linear {
            marks_per_unit: 1 << e
        }),
        (1u32..3).prop_map(|e| Contract::Inverse {
            marks_per_unit: 1 << e
        }),
    ]
}

/// What the tracker was given, replayed by separate code.
struct Replayed {
    /// (sign, qty, mark, fee rate) of each valid fill.
    fills: Vec<(i64, i64, i64, FeeRate)>,
    final_mark: Option<i64>,
    gross_notional: f64,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn attribution_sums_to_the_total(
        c in contract(),
        ops in prop::collection::vec(op(), 0..120),
        horizons in prop::collection::vec(0i64..400, 1..5),
        primary_seed in 0usize..8,
        tail in 0i64..500,
    ) {
        let primary = primary_seed % horizons.len();
        let mut t = Tracker::new(c, &horizons, primary).unwrap();
        let mut now = 0i64;
        let mut r = Replayed { fills: Vec::new(), final_mark: None, gross_notional: 0.0 };
        let mut last_fill_mark = None;
        for o in &ops {
            match *o {
                Op::Mid { dt, mark } => {
                    now += dt;
                    t.set_mid(now, mark);
                    r.final_mark = Some(mark);
                }
                Op::Fill { dt, buy, mark, qty, maker, fee } => {
                    now += dt;
                    let side = if buy { Side::Buy } else { Side::Sell };
                    let liquidity = if maker { Liquidity::Maker } else { Liquidity::Taker };
                    t.record_fill(Fill { time: now, side, mark, qty, liquidity, fee: FeeRate(fee) });
                    r.fills.push((side.sign(), qty, mark, FeeRate(fee)));
                    last_fill_mark = Some(mark);
                }
            }
        }
        let s = t.finish(now + tail);
        let a = s.attribution;
        // The four parts sum to the total, exactly.
        prop_assert_eq!(a.sum(), a.total);

        // The total equals Σ ε q (v(M) − v(p)) − F computed here from the inputs alone.
        let final_mark = r.final_mark.or(last_fill_mark);
        let v_final = final_mark.and_then(|m| c.value(m)).unwrap_or(Value::ZERO);
        let mut total = Value::ZERO;
        let mut fees = Value::ZERO;
        let mut position = 0i64;
        for &(sign, qty, mark, rate) in &r.fills {
            let v = c.value(mark).unwrap();
            let fee = rate.fee(Value(v.0.abs() * i128::from(qty)));
            total += (v_final - v).times(sign * qty) - fee;
            fees += fee;
            position += sign * qty;
            r.gross_notional += v.to_f64().abs() * qty as f64 + v_final.to_f64().abs() * qty as f64;
        }
        prop_assert_eq!(a.total, total);
        prop_assert_eq!(a.fees, fees);
        prop_assert_eq!(s.position, position);
        prop_assert_eq!(s.fills as usize, r.fills.len());

        // Plain floating-point P&L at the final mid, within 1e-9 of the gross notional.
        if let Some(m) = final_mark {
            let k = match c { Contract::Linear { marks_per_unit } | Contract::Inverse { marks_per_unit } => marks_per_unit as f64 };
            let price_m = m as f64 / k;
            let mut pnl = 0.0;
            for &(sign, qty, mark, rate) in &r.fills {
                let p = mark as f64 / k;
                let q = qty as f64;
                let (gross, notional) = match c {
                    Contract::Linear { .. } => (sign as f64 * q * (price_m - p), q * p),
                    Contract::Inverse { .. } => (sign as f64 * q * (1.0 / p - 1.0 / price_m), q / p),
                };
                pnl += gross - notional * rate.0 as f64 / 1e10;
            }
            let tol = 1e-9 * r.gross_notional + 1e-12;
            prop_assert!((a.total.to_f64() - pnl).abs() <= tol, "{} vs {}", a.total.to_f64(), pnl);
        }

        // Every horizon: matured plus censored is every fill, and RS + AS = ES matured.
        for row in &s.curve {
            let all = row.all();
            prop_assert_eq!(all.fills + row.censored, s.fills);
            prop_assert_eq!(all.realised_spread + all.adverse_selection, all.effective_spread);
        }
        prop_assert_eq!(a.censored, s.curve[primary].censored);
        // Spread capture plus revaluation from each fill's mid is the P&L before fees.
        prop_assert_eq!(a.spread_capture + s.revaluation_from_fill_mid, a.total + a.fees);
    }
}
