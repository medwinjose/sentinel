//! The history checker: the sequential model against the exchange, hand-made
//! histories with a known answer, and histories of simulated runs that are
//! changed in one place.

use std::collections::BTreeMap;

use sentinel_gateway::consensus_sim::{run, SimConfig};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::linearizability::{check, History, Model, Operation};
use sentinel_gateway::protocol::{Report, Request, SIDE_ASK, SIDE_BID};

const LIMIT: u64 = 1_000_000;

fn new_order(cl_ord_id: u64, side: u8, price: i64, quantity: u64) -> Request {
    Request::NewOrder {
        cl_ord_id,
        side,
        price,
        quantity,
    }
}

/// SplitMix64, for seeded requests.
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

/// The model gives the exchange's reports on 20,000 seeded requests from
/// four clients: new orders around one price (some invalid, some reusing an
/// id), cancels and replaces of live, filled and unknown ids.
#[test]
fn model_agrees_with_the_exchange() {
    let mut rng = Rng(52);
    let mut exchange = Exchange::new();
    let mut model = Model::new();
    let mut next_id = [1u64; 5];
    let mut compared = 0usize;
    let mut kinds: BTreeMap<String, u64> = BTreeMap::new();
    for step in 0..20_000u64 {
        // Every 2 000 requests both start again, so that a killed client
        // does not stay silent for the rest of the run.
        if step % 2_000 == 0 {
            exchange = Exchange::new();
            model = Model::new();
            next_id = [1u64; 5];
        }
        let client = 1 + rng.below(4) as u32;
        let k = client as usize;
        let request = match rng.below(10) {
            _ if step % 2_000 == 1_000 => Request::Kill { target: client },
            _ if step % 2_000 == 1_001 => Request::Resume { target: client },
            _ if step % 2_000 == 1_002 => Request::Kill {
                target: client % 4 + 1,
            },
            0..=5 => {
                let reuse = rng.below(50) == 0 && next_id[k] > 1;
                let id = if reuse {
                    1 + rng.below(next_id[k] - 1)
                } else {
                    next_id[k] += 1;
                    next_id[k] - 1
                };
                let side = match rng.below(40) {
                    0 => 7,
                    n if n % 2 == 0 => SIDE_BID,
                    _ => SIDE_ASK,
                };
                let price = if rng.below(60) == 0 {
                    0
                } else {
                    95 + rng.below(11) as i64
                };
                let quantity = if rng.below(60) == 0 {
                    0
                } else {
                    1 + rng.below(10)
                };
                new_order(id, side, price, quantity)
            }
            6..=8 => Request::Cancel {
                cl_ord_id: 1 + rng.below(next_id[k] + 2),
            },
            _ => {
                next_id[k] += 1;
                Request::Replace {
                    cl_ord_id: 1 + rng.below(next_id[k]),
                    new_cl_ord_id: next_id[k] - 1,
                    price: 95 + rng.below(11) as i64,
                    quantity: rng.below(10),
                }
            }
        };
        let want = exchange.apply(client, request);
        let got = model.apply(client, request);
        assert_eq!(got, want, "request {compared}: {request:?}");
        compared += want.len();
        for (_, r) in &want {
            let kind = match r {
                Report::Ack { .. } => "ack".to_string(),
                Report::Fill { liquidity, .. } => format!("fill {liquidity}"),
                Report::CancelAck { .. } => "cancel".to_string(),
                Report::Reject { reason, .. } => format!("{reason:?}"),
                Report::KillState { killed, .. } => format!("kill state {killed}"),
                Report::Confirmed { .. } => "confirmed".to_string(),
            };
            *kinds.entry(kind).or_insert(0u64) += 1;
        }
    }
    // Every kind of report and every reject reason was compared.
    assert_eq!(kinds.len(), 12, "{kinds:?}");
    for (kind, &n) in &kinds {
        // The kill requests come ten times each (every 2 000 requests).
        let least = if kind.starts_with("kill state") || kind == "NotPermitted" {
            5
        } else {
            50
        };
        assert!(n >= least, "{kind}: {n} in {kinds:?}");
    }
}

/// The model gives the sessions' reports when clients confirm theirs and
/// use order ids from a wide range around a rising one, so that some are
/// used, some never were, and some are too old to tell.
#[test]
fn model_agrees_on_confirmations_and_old_order_ids() {
    let mut rng = Rng(82);
    let mut gw = Gateway::new(GatewayConfig::default(), Exchange::new());
    let mut model = Model::new();
    let (mut requests, mut reports) = ([0u64; 3], [0u64; 3]);
    let mut kinds: BTreeMap<String, u64> = BTreeMap::new();
    for step in 0..16_000u64 {
        let client = 1 + rng.below(2) as u32;
        let k = client as usize;
        let request = match rng.below(50) {
            0 => Request::Confirm {
                // At times more than there are, at times fewer than before.
                through: rng.below(reports[k] + 100),
            },
            1 => Request::Cancel {
                cl_ord_id: rng.below(step + 1),
            },
            _ => {
                let id = (step / 3 + 100).saturating_sub(rng.below(3_000));
                let side = if rng.below(2) == 0 {
                    SIDE_BID
                } else {
                    SIDE_ASK
                };
                new_order(id, side, 95 + rng.below(11) as i64, 1 + rng.below(5))
            }
        };
        requests[k] += 1;
        gw.apply_logged(client, requests[k], request).unwrap();
        let mut got: [Vec<Report>; 3] = Default::default();
        for (to, r) in model.apply(client, request) {
            got[to as usize].push(r);
        }
        for (c, got) in got.iter().enumerate().skip(1) {
            let want: Vec<(u64, Report)> = gw.reports_after(c as u32, reports[c]).collect();
            let numbered: Vec<(u64, Report)> =
                (reports[c] + 1..).zip(got.iter().copied()).collect();
            assert_eq!(numbered, want, "request {step}: {request:?}");
            reports[c] += want.len() as u64;
            for (_, r) in &want {
                let kind = match r {
                    Report::Reject { reason, .. } => format!("{reason:?}"),
                    Report::Confirmed { .. } => "confirmed".to_string(),
                    _ => continue,
                };
                *kinds.entry(kind).or_default() += 1;
            }
        }
    }
    for kind in ["confirmed", "OrderIdTooOld", "DuplicateClientOrderId"] {
        assert!(kinds.get(kind) >= Some(&50), "{kind}: {kinds:?}");
    }
}

/// Two overlapping orders that cross: the client that sent second must have
/// been placed first, since its order rested and the other took it.
fn crossing_history(second_invoked: u64) -> History {
    let ops = vec![
        Operation {
            client: 1,
            request: new_order(1, SIDE_BID, 100, 5),
            invoked: 1,
            answered: 6,
        },
        Operation {
            client: 2,
            request: new_order(1, SIDE_ASK, 100, 5),
            invoked: second_invoked,
            answered: second_invoked + 3,
        },
    ];
    let mut reports = BTreeMap::new();
    reports.insert(
        1,
        vec![
            Report::Ack {
                cl_ord_id: 1,
                order_id: 2,
            },
            Report::Fill {
                cl_ord_id: 1,
                order_id: 2,
                side: SIDE_BID,
                price: 100,
                quantity: 5,
                leaves: 0,
                liquidity: 1,
                match_id: 1,
            },
        ],
    );
    reports.insert(
        2,
        vec![
            Report::Ack {
                cl_ord_id: 1,
                order_id: 1,
            },
            Report::Fill {
                cl_ord_id: 1,
                order_id: 1,
                side: SIDE_ASK,
                price: 100,
                quantity: 5,
                leaves: 0,
                liquidity: 0,
                match_id: 1,
            },
        ],
    );
    History { ops, reports }
}

#[test]
fn overlapping_operations_may_take_effect_out_of_invocation_order() {
    // The second order is sent while the first is outstanding.
    assert!(check(&crossing_history(2), LIMIT).is_ok());
}

#[test]
fn an_order_that_real_time_forbids_is_rejected() {
    // The second order is sent after the first was answered, so it must
    // come after it, and then it could not have rested first.
    let why = check(&crossing_history(7), LIMIT).unwrap_err();
    assert!(why.contains("not linearizable"), "{why}");
}

#[test]
fn an_unexplained_report_is_rejected() {
    let mut h = crossing_history(2);
    if let Some(r) = h.reports.get_mut(&2) {
        r.push(Report::CancelAck {
            cl_ord_id: 9,
            cancelled: 1,
        });
    }
    let why = check(&h, LIMIT).unwrap_err();
    assert!(why.contains("explained by no operation"), "{why}");
}

#[test]
fn a_report_not_yet_delivered_is_allowed() {
    let mut h = crossing_history(2);
    if let Some(r) = h.reports.get_mut(&2) {
        r.pop();
    }
    assert!(check(&h, LIMIT).is_ok());
}

fn simulated() -> History {
    let mut cfg = SimConfig::new(4242, 3);
    cfg.requests_per_client = 120;
    cfg.clock_skew = 0.05;
    let r = run(cfg);
    assert!(r.passed(), "{:?}", r.violations);
    assert!(r.history.ops.len() == 480);
    r.history
}

/// A simulated run's history passes, and fails once one report is changed:
/// an exchange order id, a fill's quantity, or the order of two reports of
/// one client.
#[test]
fn a_changed_simulated_history_is_rejected() {
    let h = simulated();
    assert!(check(&h, LIMIT).is_ok());
    let mut changed = 0;
    for (client, reports) in &h.reports {
        let ack = reports
            .iter()
            .position(|r| matches!(r, Report::Ack { .. }))
            .unwrap_or(0);
        let fill = reports
            .iter()
            .position(|r| matches!(r, Report::Fill { .. }));
        let mut cases = Vec::new();
        let mut a = h.clone();
        if let Some(Report::Ack { order_id, .. }) =
            a.reports.get_mut(client).and_then(|v| v.get_mut(ack))
        {
            *order_id += 1;
            cases.push(a);
        }
        if let Some(f) = fill {
            let mut b = h.clone();
            if let Some(Report::Fill { quantity, .. }) =
                b.reports.get_mut(client).and_then(|v| v.get_mut(f))
            {
                *quantity += 1;
                cases.push(b);
            }
            if f > 0 {
                let mut c = h.clone();
                if let Some(v) = c.reports.get_mut(client) {
                    v.swap(f - 1, f);
                    cases.push(c);
                }
            }
        }
        for case in cases {
            assert!(
                check(&case, LIMIT).is_err(),
                "client {client}: a change passed"
            );
            changed += 1;
        }
    }
    assert!(changed >= 9, "{changed}");
}

/// A seed with clock skew replays exactly: the same event history and the
/// same client history; another seed gives another history.
#[test]
fn a_seed_with_clock_skew_replays() {
    let go = |seed| {
        let mut cfg = SimConfig::new(seed, 3);
        cfg.requests_per_client = 100;
        cfg.clock_skew = 0.05;
        let r = run(cfg);
        assert!(r.passed(), "{:?}", r.violations);
        (r.history_hash, r.history_digest, r.history)
    };
    let (a, b) = (go(7), go(7));
    assert_eq!((a.0, a.1), (b.0, b.1));
    assert_eq!(a.2, b.2);
    let c = go(8);
    assert_ne!((a.0, a.1), (c.0, c.1));
}
