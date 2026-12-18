//! Pre-trade risk checks: each check at its limit and one unit beyond, and a
//! reference written apart from the exchange that decides every request of a
//! long random run from the reports alone.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::protocol::{RejectReason, Report, Request, SIDE_ASK, SIDE_BID};
use sentinel_gateway::risk::RiskConfig;

fn new_order(id: u64, side: u8, price: i64, quantity: u64) -> Request {
    Request::NewOrder {
        cl_ord_id: id,
        side,
        price,
        quantity,
    }
}

fn first_report(x: &mut Exchange, client: u32, r: Request) -> Report {
    x.apply(client, r)[0].1
}

fn rejected(x: &mut Exchange, client: u32, r: Request) -> Option<RejectReason> {
    match first_report(x, client, r) {
        Report::Reject { reason, .. } => Some(reason),
        _ => None,
    }
}

#[test]
fn order_quantity_limit() {
    let mut x = Exchange::with_risk(RiskConfig {
        max_order_quantity: 10,
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 10)), None);
    assert_eq!(
        rejected(&mut x, 1, new_order(2, SIDE_BID, 100, 11)),
        Some(RejectReason::OrderTooLarge)
    );
}

#[test]
fn order_notional_limit() {
    let mut x = Exchange::with_risk(RiskConfig {
        max_order_notional: 1_000,
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 10)), None);
    assert_eq!(
        rejected(&mut x, 1, new_order(2, SIDE_BID, 101, 10)),
        Some(RejectReason::NotionalTooLarge)
    );
}

#[test]
fn price_collar_around_the_reference() {
    // 500 bp of 100 is 5.
    let mut x = Exchange::with_risk(RiskConfig {
        collar_bps: Some(500),
        initial_reference: Some(100),
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 95, 1)), None);
    assert_eq!(
        rejected(&mut x, 1, new_order(2, SIDE_BID, 94, 1)),
        Some(RejectReason::PriceCollar)
    );
    assert_eq!(rejected(&mut x, 1, new_order(3, SIDE_ASK, 105, 1)), None);
    assert_eq!(
        rejected(&mut x, 1, new_order(4, SIDE_ASK, 106, 1)),
        Some(RejectReason::PriceCollar)
    );
}

#[test]
fn collar_follows_the_midpoint_then_the_last_trade() {
    let mut x = Exchange::with_risk(RiskConfig {
        collar_bps: Some(1_000),
        ..RiskConfig::default()
    });
    // No reference yet: anything goes.
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 1)), None);
    assert_eq!(rejected(&mut x, 1, new_order(2, SIDE_ASK, 104, 1)), None);
    // Midpoint 102, 10 % is 10.2: 112 passes, 113 does not.
    assert_eq!(rejected(&mut x, 2, new_order(1, SIDE_ASK, 112, 1)), None);
    assert_eq!(
        rejected(&mut x, 2, new_order(2, SIDE_ASK, 113, 1)),
        Some(RejectReason::PriceCollar)
    );
    // A trade at 100 moves the reference to 100: 111 fails, 110 passes.
    assert!(matches!(
        x.apply(2, new_order(3, SIDE_ASK, 100, 1))[1].1,
        Report::Fill { .. }
    ));
    assert_eq!(
        rejected(&mut x, 2, new_order(4, SIDE_ASK, 111, 1)),
        Some(RejectReason::PriceCollar)
    );
    assert_eq!(rejected(&mut x, 2, new_order(5, SIDE_ASK, 110, 1)), None);
}

#[test]
fn position_limit_counts_resting_orders_and_fills() {
    let mut x = Exchange::with_risk(RiskConfig {
        max_position: 10,
        ..RiskConfig::default()
    });
    // 6 resting + 4 more = 10: allowed; one more is not.
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 6)), None);
    assert_eq!(rejected(&mut x, 1, new_order(2, SIDE_BID, 99, 4)), None);
    assert_eq!(
        rejected(&mut x, 1, new_order(3, SIDE_BID, 98, 1)),
        Some(RejectReason::PositionLimit)
    );
    // Selling is not limited by the long side's resting orders.
    assert_eq!(rejected(&mut x, 1, new_order(4, SIDE_ASK, 110, 10)), None);
    // A fill moves resting quantity into position; the total stays 10.
    x.apply(2, new_order(1, SIDE_ASK, 100, 6));
    assert_eq!(x.position(1), 6);
    assert_eq!(x.position(2), -6);
    assert_eq!(x.open_quantity(1), (4, 10));
    assert_eq!(
        rejected(&mut x, 1, new_order(5, SIDE_BID, 97, 1)),
        Some(RejectReason::PositionLimit)
    );
    // A cancel frees room.
    x.apply(1, Request::Cancel { cl_ord_id: 2 });
    assert_eq!(rejected(&mut x, 1, new_order(6, SIDE_BID, 97, 4)), None);
}

#[test]
fn short_side_of_the_position_limit() {
    let mut x = Exchange::with_risk(RiskConfig {
        max_position: 5,
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_ASK, 100, 5)), None);
    assert_eq!(
        rejected(&mut x, 1, new_order(2, SIDE_ASK, 101, 1)),
        Some(RejectReason::PositionLimit)
    );
}

#[test]
fn open_notional_limit() {
    let mut x = Exchange::with_risk(RiskConfig {
        max_open_notional: 1_000,
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 6)), None);
    // 600 + 400 = 1 000 passes, 600 + 401 does not.
    assert_eq!(
        rejected(&mut x, 1, new_order(2, SIDE_BID, 100, 5)),
        Some(RejectReason::OpenNotionalLimit)
    );
    assert_eq!(rejected(&mut x, 1, new_order(3, SIDE_BID, 100, 4)), None);
    // A fill of the resting order frees its notional.
    x.apply(2, new_order(1, SIDE_ASK, 100, 10));
    assert_eq!(rejected(&mut x, 1, new_order(4, SIDE_BID, 100, 10)), None);
}

#[test]
fn replace_does_not_count_the_order_it_replaces() {
    let mut x = Exchange::with_risk(RiskConfig {
        max_position: 10,
        max_open_notional: 1_000,
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 10)), None);
    // Replacing 10 by 10 stays within both limits; entering it fresh would
    // not.
    let r = Request::Replace {
        cl_ord_id: 1,
        new_cl_ord_id: 2,
        price: 100,
        quantity: 10,
    };
    let reports = x.apply(1, r);
    assert!(
        matches!(reports[0].1, Report::CancelAck { .. }),
        "{reports:?}"
    );
    assert!(matches!(reports[1].1, Report::Ack { .. }));
    let r = Request::Replace {
        cl_ord_id: 2,
        new_cl_ord_id: 3,
        price: 100,
        quantity: 11,
    };
    assert_eq!(
        x.apply(1, r)[0].1,
        Report::Reject {
            cl_ord_id: 3,
            reason: RejectReason::PositionLimit
        }
    );
    // The rejected replace left the old order resting.
    assert_eq!(x.open_quantity(1), (10, 0));
}

#[test]
fn rate_limit_counts_exchange_requests() {
    // At most 2 entries within the last 5 requests.
    let mut x = Exchange::with_risk(RiskConfig {
        rate: Some((2, 5)),
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 1)), None); // request 1
    assert_eq!(rejected(&mut x, 1, new_order(2, SIDE_BID, 100, 1)), None); // 2
    assert_eq!(
        rejected(&mut x, 1, new_order(3, SIDE_BID, 100, 1)), // 3
        Some(RejectReason::RateLimit)
    );
    // Another client's requests move the window and are not limited.
    for i in 0..2 {
        assert_eq!(rejected(&mut x, 2, new_order(i + 1, SIDE_BID, 90, 1)), None);
        // 4, 5
    }
    // Request 6: entry at request 1 has left the window (1 + 5 <= 6).
    assert_eq!(rejected(&mut x, 1, new_order(4, SIDE_BID, 100, 1)), None);
    // Request 7: entry 2 has left (2 + 5 <= 7), so this one passes.
    assert_eq!(rejected(&mut x, 1, new_order(5, SIDE_BID, 100, 1)), None);
    // Request 8: entries 6 and 7 are inside the window.
    assert_eq!(
        rejected(&mut x, 1, new_order(6, SIDE_BID, 100, 1)),
        Some(RejectReason::RateLimit)
    );
}

#[test]
fn cancels_are_not_rate_limited() {
    let mut x = Exchange::with_risk(RiskConfig {
        rate: Some((1, 100)),
        ..RiskConfig::default()
    });
    assert_eq!(rejected(&mut x, 1, new_order(1, SIDE_BID, 100, 1)), None);
    assert_eq!(
        first_report(&mut x, 1, Request::Cancel { cl_ord_id: 1 }),
        Report::CancelAck {
            cl_ord_id: 1,
            cancelled: 1
        }
    );
}

#[test]
fn kill_cancels_blocks_and_resume_lifts() {
    let mut x = Exchange::with_risk(RiskConfig {
        operator: Some(9),
        ..RiskConfig::default()
    });
    x.apply(1, new_order(1, SIDE_BID, 100, 5));
    x.apply(1, new_order(2, SIDE_BID, 99, 3));
    x.apply(2, new_order(1, SIDE_BID, 98, 2));
    // Client 2 may not kill client 1; nothing changes.
    assert_eq!(
        x.apply(2, Request::Kill { target: 1 }),
        vec![(
            2,
            Report::Reject {
                cl_ord_id: 1,
                reason: RejectReason::NotPermitted
            }
        )]
    );
    assert_eq!(x.open_quantity(1), (8, 0));
    // The operator kills client 1: cancels lowest exchange id first, to the
    // target, then the answer to the operator.
    let out = x.apply(9, Request::Kill { target: 1 });
    assert_eq!(
        out,
        vec![
            (
                1,
                Report::CancelAck {
                    cl_ord_id: 1,
                    cancelled: 5
                }
            ),
            (
                1,
                Report::CancelAck {
                    cl_ord_id: 2,
                    cancelled: 3
                }
            ),
            (
                9,
                Report::KillState {
                    target: 1,
                    killed: 1,
                    orders: 2,
                    quantity: 8
                }
            ),
        ]
    );
    assert!(x.is_killed(1));
    assert_eq!(x.open_quantity(1), (0, 0));
    assert_eq!(x.book().best_bid(), Some(98));
    assert_eq!(
        rejected(&mut x, 1, new_order(3, SIDE_BID, 100, 1)),
        Some(RejectReason::KillSwitchActive)
    );
    // Others are unaffected; a killed client cannot resume itself.
    assert_eq!(rejected(&mut x, 2, new_order(2, SIDE_BID, 98, 1)), None);
    assert_eq!(
        rejected(&mut x, 1, Request::Resume { target: 1 }),
        Some(RejectReason::NotPermitted)
    );
    assert_eq!(
        x.apply(9, Request::Resume { target: 1 })[0].1,
        Report::KillState {
            target: 1,
            killed: 0,
            orders: 0,
            quantity: 0
        }
    );
    // The id of the order refused while killed is used up.
    assert_eq!(rejected(&mut x, 1, new_order(4, SIDE_BID, 100, 1)), None);
}

#[test]
fn a_kill_reaches_the_market_data_feed() {
    let mut x = Exchange::new();
    x.apply(1, new_order(1, SIDE_BID, 100, 5));
    x.apply(1, new_order(2, SIDE_BID, 99, 3));
    let _ = x.take_market_data();
    x.apply(1, Request::Kill { target: 1 });
    let (trades, levels) = x.take_market_data();
    assert!(trades.is_empty());
    let mut levels = levels;
    levels.sort_unstable();
    assert_eq!(levels, vec![(SIDE_BID, 99), (SIDE_BID, 100)]);
    assert_eq!(x.book().best_bid(), None);
}

#[test]
fn a_client_may_kill_itself_and_kill_is_idempotent() {
    let mut x = Exchange::new();
    x.apply(1, new_order(1, SIDE_ASK, 100, 4));
    let out = x.apply(1, Request::Kill { target: 1 });
    assert_eq!(out.len(), 2);
    let again = x.apply(1, Request::Kill { target: 1 });
    assert_eq!(
        again,
        vec![(
            1,
            Report::KillState {
                target: 1,
                killed: 1,
                orders: 0,
                quantity: 0
            }
        )]
    );
}

#[test]
fn kill_cancels_a_partly_filled_order_for_what_is_left() {
    let mut x = Exchange::new();
    x.apply(1, new_order(1, SIDE_BID, 100, 10));
    x.apply(2, new_order(1, SIDE_ASK, 100, 4));
    let out = x.apply(1, Request::Kill { target: 1 });
    assert_eq!(
        out[0].1,
        Report::CancelAck {
            cl_ord_id: 1,
            cancelled: 6
        }
    );
    assert_eq!(x.position(1), 4);
}

#[test]
fn default_config_changes_nothing() {
    let mut x = Exchange::new();
    assert_eq!(
        rejected(&mut x, 1, new_order(1, SIDE_BID, 1, 4_000_000_000)),
        None
    );
    assert_eq!(x.apply(1, Request::Resume { target: 1 }).len(), 1);
}

// ---- The reference ----------------------------------------------------

const OPERATOR: u32 = 9;

fn config() -> RiskConfig {
    RiskConfig {
        max_order_quantity: 8,
        max_order_notional: 780,
        max_position: 15,
        max_open_notional: 1_800,
        collar_bps: Some(500),
        initial_reference: Some(100),
        rate: Some((8, 60)),
        operator: Some(OPERATOR),
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Clone, Copy)]
struct Open {
    is_bid: bool,
    price: i64,
    left: u64,
}

/// Decides the risk outcome of each request from what the clients were told:
/// positions from fills, resting orders from acknowledgements, fills and
/// cancels, the reference from the last fill. The midpoint fallback of the
/// collar reads the exchange's best prices.
#[derive(Default)]
struct Reference {
    orders: BTreeMap<(u32, u64), Open>,
    position: BTreeMap<u32, i64>,
    killed: BTreeMap<u32, bool>,
    entries: BTreeMap<u32, Vec<u64>>,
    requests: u64,
    last_trade: Option<i64>,
}

impl Reference {
    fn open(&self, client: u32) -> (i128, i128, u128) {
        let (mut bid, mut ask, mut notional) = (0i128, 0i128, 0u128);
        for (&(c, _), o) in &self.orders {
            if c == client {
                if o.is_bid {
                    bid += i128::from(o.left);
                } else {
                    ask += i128::from(o.left);
                }
                notional += o.price as u128 * u128::from(o.left);
            }
        }
        (bid, ask, notional)
    }

    /// The reason the exchange must give for a valid new order or replace
    /// (`replaces` names the order it replaces), if any.
    fn expect(
        &mut self,
        x: &Exchange,
        client: u32,
        is_bid: bool,
        price: i64,
        quantity: u64,
        replaces: Option<(u32, u64)>,
    ) -> Option<RejectReason> {
        let cfg = config();
        if self.killed.get(&client).copied().unwrap_or(false) {
            return Some(RejectReason::KillSwitchActive);
        }
        let entries = self.entries.entry(client).or_default();
        let (max, window) = cfg.rate.expect("rate on");
        let recent = entries
            .iter()
            .filter(|&&at| at + window > self.requests)
            .count();
        if recent >= max as usize {
            return Some(RejectReason::RateLimit);
        }
        if quantity > cfg.max_order_quantity {
            return Some(RejectReason::OrderTooLarge);
        }
        let notional = price as u128 * u128::from(quantity);
        if notional > cfg.max_order_notional {
            return Some(RejectReason::NotionalTooLarge);
        }
        let twice_reference: i128 = match self.last_trade {
            Some(p) => i128::from(p) * 2,
            None => match (x.book().best_bid(), x.book().best_ask()) {
                (Some(b), Some(a)) => i128::from(b + a),
                _ => 200,
            },
        };
        let bps = i128::from(cfg.collar_bps.expect("collar on"));
        if (i128::from(price) * 2 - twice_reference).abs() * 10_000 > bps * twice_reference {
            return Some(RejectReason::PriceCollar);
        }
        let (mut bid, mut ask, mut open) = self.open(client);
        if let Some(key) = replaces {
            if let Some(o) = self.orders.get(&key) {
                if o.is_bid {
                    bid -= i128::from(o.left);
                } else {
                    ask -= i128::from(o.left);
                }
                open -= o.price as u128 * u128::from(o.left);
            }
        }
        let position = i128::from(self.position.get(&client).copied().unwrap_or(0));
        let worst = if is_bid {
            position + bid + i128::from(quantity)
        } else {
            -(position - ask - i128::from(quantity))
        };
        if worst > i128::from(cfg.max_position) {
            return Some(RejectReason::PositionLimit);
        }
        if open + notional > cfg.max_open_notional {
            return Some(RejectReason::OpenNotionalLimit);
        }
        let at = self.requests;
        self.entries.entry(client).or_default().push(at);
        None
    }

    fn learn(&mut self, to: u32, report: &Report) {
        match *report {
            Report::Fill {
                cl_ord_id,
                side,
                price,
                quantity,
                leaves,
                ..
            } => {
                *self.position.entry(to).or_insert(0) += if side == SIDE_BID {
                    quantity as i64
                } else {
                    -(quantity as i64)
                };
                self.last_trade = Some(price);
                if leaves == 0 {
                    self.orders.remove(&(to, cl_ord_id));
                } else if let Some(o) = self.orders.get_mut(&(to, cl_ord_id)) {
                    o.left = leaves;
                }
            }
            Report::CancelAck { cl_ord_id, .. } => {
                self.orders.remove(&(to, cl_ord_id));
            }
            Report::KillState { target, killed, .. } => {
                self.killed.insert(target, killed == 1);
            }
            _ => {}
        }
    }
}

/// One seeded run; returns how often each risk reason was given.
fn reference_run(seed: u64, requests: u64) -> BTreeMap<String, u64> {
    let mut rng = Rng(seed);
    let mut x = Exchange::with_risk(config());
    let mut r = Reference::default();
    let mut next_id = [1u64; 6];
    let mut reasons = BTreeMap::new();
    for _ in 0..requests {
        r.requests += 1;
        let client = 1 + rng.below(5) as u32;
        let k = client as usize;
        let choice = rng.below(100);
        let (request, expectation) = match choice {
            0..=69 => {
                let id = next_id[k];
                next_id[k] += 1;
                let is_bid = rng.below(2) == 0;
                let price = 90 + rng.below(21) as i64;
                let quantity = 1 + rng.below(10);
                let e = r.expect(&x, client, is_bid, price, quantity, None);
                let side = if is_bid { SIDE_BID } else { SIDE_ASK };
                (
                    new_order(id, side, price, quantity),
                    Some((e, id, is_bid, price, quantity)),
                )
            }
            70..=84 => {
                let live: Vec<u64> = r
                    .orders
                    .keys()
                    .filter(|(c, _)| *c == client)
                    .map(|&(_, id)| id)
                    .collect();
                let id = if live.is_empty() {
                    9_999
                } else {
                    live[rng.below(live.len() as u64) as usize]
                };
                (Request::Cancel { cl_ord_id: id }, None)
            }
            85..=95 => {
                let live: Vec<u64> = r
                    .orders
                    .keys()
                    .filter(|(c, _)| *c == client)
                    .map(|&(_, id)| id)
                    .collect();
                if live.is_empty() {
                    (Request::Cancel { cl_ord_id: 9_999 }, None)
                } else {
                    let old = live[rng.below(live.len() as u64) as usize];
                    let is_bid = r.orders[&(client, old)].is_bid;
                    let id = next_id[k];
                    next_id[k] += 1;
                    let price = 90 + rng.below(21) as i64;
                    let quantity = 1 + rng.below(10);
                    let e = r.expect(&x, client, is_bid, price, quantity, Some((client, old)));
                    (
                        Request::Replace {
                            cl_ord_id: old,
                            new_cl_ord_id: id,
                            price,
                            quantity,
                        },
                        Some((e, id, is_bid, price, quantity)),
                    )
                }
            }
            96 => (
                Request::Kill {
                    target: 1 + rng.below(5) as u32,
                },
                None,
            ),
            _ => (
                Request::Resume {
                    target: 1 + rng.below(5) as u32,
                },
                None,
            ),
        };
        // Kills and resumes by the operator half of the time.
        let sender = match request {
            Request::Kill { .. } | Request::Resume { .. } if rng.below(2) == 0 => OPERATOR,
            _ => client,
        };
        let out = x.apply(sender, request);
        if let Some((e, id, is_bid, price, quantity)) = expectation {
            match (e, out[0].1) {
                (None, Report::Ack { .. }) => {
                    // A new order's resting remainder is learned from the
                    // reports that follow (fills reduce it).
                    r.orders.insert(
                        (client, id),
                        Open {
                            is_bid,
                            price,
                            left: quantity,
                        },
                    );
                }
                (None, Report::CancelAck { .. }) => {
                    // A replace: the old order goes (learned below), the new
                    // one rests.
                    r.orders.insert(
                        (client, id),
                        Open {
                            is_bid,
                            price,
                            left: quantity,
                        },
                    );
                }
                (Some(want), Report::Reject { reason, .. }) => {
                    assert_eq!(reason, want, "seed {seed} request {request:?}");
                    *reasons.entry(format!("{want:?}")).or_insert(0u64) += 1;
                }
                (want, got) => panic!("seed {seed}: {request:?}: expected {want:?}, got {got:?}"),
            }
        }
        for (to, report) in &out {
            r.learn(*to, report);
        }
        // Positions and resting quantities agree with the reports.
        for c in 1..=5u32 {
            assert_eq!(
                i128::from(x.position(c)),
                i128::from(r.position.get(&c).copied().unwrap_or(0)),
                "seed {seed} position of {c}"
            );
            let (bid, ask, _) = r.open(c);
            let (xb, xa) = x.open_quantity(c);
            assert_eq!(
                (i128::from(xb), i128::from(xa)),
                (bid, ask),
                "seed {seed} open of {c}"
            );
            assert_eq!(x.is_killed(c), r.killed.get(&c).copied().unwrap_or(false));
        }
    }
    reasons
}

#[test]
fn reference_agrees_over_random_runs() {
    let mut total: BTreeMap<String, u64> = BTreeMap::new();
    for seed in 0..20 {
        for (k, n) in reference_run(1_000 + seed, 5_000) {
            *total.entry(k).or_insert(0) += n;
        }
    }
    eprintln!("refusals over 20 seeds × 5 000 requests: {total:?}");
    for reason in [
        "RateLimit",
        "OrderTooLarge",
        "NotionalTooLarge",
        "PriceCollar",
        "PositionLimit",
        "OpenNotionalLimit",
        "KillSwitchActive",
    ] {
        let n = total.get(reason).copied().unwrap_or(0);
        assert!(n >= 50, "{reason} fired {n} times: {total:?}");
    }
}
