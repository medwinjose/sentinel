//! The kill switch over TCP while other clients trade: after a client is
//! killed, its resting orders are gone, its later orders are refused, no
//! order of it fills after its cancel, and clients that were not killed see
//! no refusal.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_core::order::Side;
use sentinel_gateway::client::Client;
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::*;
use sentinel_gateway::risk::RiskConfig;
use sentinel_gateway::server::{start, ServerConfig};

const OPERATOR: u32 = 20;
const TRADERS: u32 = 8;
const KILLED: [u32; 4] = [1, 2, 3, 4];

/// Sends orders for `run` and returns every report received, in order, and
/// the ids of the new orders sent.
fn trade(addr: SocketAddr, id: u32, seed: u64, run: Duration) -> (Vec<Report>, Vec<u64>) {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut c = Client::connect(addr, id, 1_000).unwrap();
    let mut reports = Vec::new();
    let mut sent = Vec::new();
    let end = Instant::now() + run;
    let mut next = 1u64;
    let drain = |c: &mut Client, wait: Duration, reports: &mut Vec<Report>| {
        while let Some(m) = c.recv(wait).unwrap() {
            if let ServerMsg::App { report, .. } = m {
                reports.push(report);
            }
        }
    };
    while Instant::now() < end {
        c.send(Request::NewOrder {
            cl_ord_id: next,
            side: if rng.random_range(0..2) == 0 {
                SIDE_BID
            } else {
                SIDE_ASK
            },
            price: rng.random_range(98..103),
            quantity: rng.random_range(1..4),
        })
        .unwrap();
        sent.push(next);
        next += 1;
        drain(&mut c, Duration::from_millis(0), &mut reports);
        // A client that sent without waiting would queue seconds of work in
        // front of the operator's kill in a debug build.
        thread::sleep(Duration::from_millis(2));
    }
    // Wait until every order sent has been answered.
    let give_up = Instant::now() + Duration::from_secs(10);
    loop {
        drain(&mut c, Duration::from_millis(20), &mut reports);
        let answered: HashSet<u64> = reports
            .iter()
            .filter_map(|r| match r {
                Report::Ack { cl_ord_id, .. } | Report::Reject { cl_ord_id, .. } => {
                    Some(*cl_ord_id)
                }
                _ => None,
            })
            .collect();
        if sent.iter().all(|i| answered.contains(i)) || Instant::now() > give_up {
            break;
        }
    }
    (reports, sent)
}

fn scenario(seed: u64) {
    let server = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        record_requests: true,
        gateway: GatewayConfig {
            risk: RiskConfig {
                operator: Some(OPERATOR),
                ..RiskConfig::default()
            },
            ..GatewayConfig::default()
        },
        ..ServerConfig::default()
    })
    .unwrap();
    let addr = server.local_addr();
    let run = Duration::from_millis(1_500);
    let traders: Vec<_> = (1..=TRADERS)
        .map(|id| thread::spawn(move || (id, trade(addr, id, seed * 100 + u64::from(id), run))))
        .collect();
    let operator = thread::spawn(move || {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut c = Client::connect(addr, OPERATOR, 1_000).unwrap();
        let mut acks = Vec::new();
        for &target in &KILLED {
            thread::sleep(Duration::from_millis(rng.random_range(50..300)));
            c.send(Request::Kill { target }).unwrap();
            loop {
                match c.recv(Duration::from_secs(5)).unwrap() {
                    Some(ServerMsg::App {
                        report: Report::KillState { .. },
                        ..
                    }) => break,
                    Some(_) => {}
                    None => panic!("no answer to the kill of {target}"),
                }
            }
            acks.push(target);
        }
        acks
    });
    let results: HashMap<u32, (Vec<Report>, Vec<u64>)> =
        traders.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(operator.join().unwrap(), KILLED);
    let exchange = server.shutdown().unwrap();

    // Where each kill sits in the order the exchange applied requests.
    let log = exchange.log();
    let kill_at: HashMap<u32, usize> = KILLED
        .iter()
        .map(|&t| {
            let at = log
                .iter()
                .position(|(_, r)| *r == Request::Kill { target: t })
                .expect("kill in the log");
            (t, at)
        })
        .collect();
    for &t in &KILLED {
        assert!(exchange.is_killed(t));
        let resting = exchange
            .book()
            .levels(Side::Bid)
            .into_iter()
            .chain(exchange.book().levels(Side::Ask))
            .flat_map(|(_, orders)| orders)
            .filter(|o| o.agent_id == t)
            .count();
        assert_eq!(resting, 0, "seed {seed}: killed client {t} still rests");
        assert_eq!(exchange.open_quantity(t), (0, 0));
    }
    let mut refusals = 0;
    for (id, (reports, sent)) in &results {
        let refused: HashSet<u64> = reports
            .iter()
            .filter_map(|r| match r {
                Report::Reject {
                    cl_ord_id,
                    reason: RejectReason::KillSwitchActive,
                } => Some(*cl_ord_id),
                _ => None,
            })
            .collect();
        match kill_at.get(id) {
            None => assert!(refused.is_empty(), "seed {seed}: client {id} was refused"),
            Some(&at) => {
                // Orders of this client the exchange applied after its kill.
                let after: HashSet<u64> = log[at..]
                    .iter()
                    .filter_map(|(c, r)| match r {
                        Request::NewOrder { cl_ord_id, .. } if c == id => Some(*cl_ord_id),
                        _ => None,
                    })
                    .collect();
                assert_eq!(refused, after, "seed {seed}: client {id}");
                refusals += refused.len();
                for o in &after {
                    assert!(sent.contains(o));
                    assert!(
                        !reports
                            .iter()
                            .any(|r| matches!(r, Report::Ack { cl_ord_id, .. } if cl_ord_id == o)),
                        "seed {seed}: order {o} of killed client {id} acknowledged"
                    );
                }
                // No fill of an order after its cancel.
                let mut cancelled: HashSet<u64> = HashSet::new();
                for r in reports {
                    match r {
                        Report::CancelAck { cl_ord_id, .. } => {
                            cancelled.insert(*cl_ord_id);
                        }
                        Report::Fill { cl_ord_id, .. } => assert!(
                            !cancelled.contains(cl_ord_id),
                            "seed {seed}: fill of cancelled order {cl_ord_id}"
                        ),
                        _ => {}
                    }
                }
            }
        }
        // Every order was answered.
        assert!(sent.iter().all(|i| reports.iter().any(|r| matches!(
            r,
            Report::Ack { cl_ord_id, .. } | Report::Reject { cl_ord_id, .. } if cl_ord_id == i
        ))));
    }
    // Killed clients kept sending, so there were refusals to check.
    assert!(refusals > 0, "seed {seed}: no order was refused");
}

#[test]
fn kill_switch_under_concurrent_load_a() {
    scenario(1);
}

#[test]
fn kill_switch_under_concurrent_load_b() {
    scenario(2);
}
