//! Risk state through the write-ahead log: with the limits on, a log cut at
//! any crash image recovers the state of the requests it holds (positions,
//! kill flags and rate windows included, by the state encoding), and a
//! recovered gateway goes on as the live one does.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::*;
use sentinel_gateway::risk::RiskConfig;
use sentinel_gateway::snapshot::*;
use sentinel_gateway::storage::MemStorage;
use sentinel_gateway::wal::*;

const CLIENTS: u32 = 4;

fn gateway_config() -> GatewayConfig {
    GatewayConfig {
        risk: RiskConfig {
            max_order_quantity: 8,
            max_order_notional: 780,
            max_position: 15,
            max_open_notional: 1_800,
            collar_bps: Some(500),
            initial_reference: Some(100),
            rate: Some((8, 60)),
            operator: Some(CLIENTS),
        },
        ..GatewayConfig::default()
    }
}

/// Seeded requests: orders around 100 (many beyond a limit), cancels,
/// replaces, kills and resumes.
fn workload(seed: u64, n: usize) -> Vec<(u32, u64, Request)> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut seq = [1u64; CLIENTS as usize + 1];
    let mut ids = [1u64; CLIENTS as usize + 1];
    let mut out = Vec::new();
    for _ in 0..n {
        let c = rng.random_range(1..=CLIENTS);
        let k = c as usize;
        let request = match rng.random_range(0..100) {
            0..=69 => {
                let id = ids[k];
                ids[k] += 1;
                Request::NewOrder {
                    cl_ord_id: id,
                    side: rng.random_range(0..2),
                    price: rng.random_range(90..111),
                    quantity: rng.random_range(1..11),
                }
            }
            70..=84 => Request::Cancel {
                cl_ord_id: rng.random_range(1..ids[k] + 1),
            },
            85..=95 => {
                let id = ids[k];
                ids[k] += 1;
                Request::Replace {
                    cl_ord_id: rng.random_range(1..ids[k]),
                    new_cl_ord_id: id,
                    price: rng.random_range(90..111),
                    quantity: rng.random_range(1..11),
                }
            }
            96 => Request::Kill {
                target: rng.random_range(1..=CLIENTS),
            },
            _ => Request::Resume {
                target: rng.random_range(1..=CLIENTS),
            },
        };
        out.push((c, seq[k], request));
        seq[k] += 1;
    }
    out
}

fn frame(client_seq: u64, request: Request) -> Vec<u8> {
    ClientMsg::App {
        seq: client_seq,
        request,
    }
    .encode()
}

fn connect_all(gw: &mut Gateway) {
    for c in 1..=CLIENTS {
        gw.on_connect(u64::from(c), 0);
        let logon = ClientMsg::Logon {
            client_id: c,
            next_seq: 1,
            last_received: 0,
            heartbeat_ms: 1_000,
        }
        .encode();
        gw.on_data(u64::from(c), &logon, 0);
    }
}

fn deliver(gw: &mut Gateway, msgs: &[(u32, u64, Request)]) {
    for &(c, s, r) in msgs {
        gw.on_data(u64::from(c), &frame(s, r), 0);
    }
}

fn reference(msgs: &[(u32, u64, Request)], m: usize) -> Gateway {
    let mut gw = Gateway::new(gateway_config(), Default::default());
    connect_all(&mut gw);
    deliver(&mut gw, &msgs[..m]);
    gw
}

fn cfg(policy: SyncPolicy, every: u64) -> DurableConfig {
    DurableConfig {
        policy,
        segment_bytes: 8_192,
        snapshot_every: every,
    }
}

fn recover_mem(storage: MemStorage) -> Result<(Gateway, RecoveryReport), WalError> {
    recover(storage, cfg(SyncPolicy::Always, 0), gateway_config()).map(|(gw, _, r)| (gw, r))
}

#[test]
fn a_gateway_rebuilt_from_its_state_continues_identically() {
    let msgs = workload(7, 3_000);
    let mut live = reference(&msgs, 1_500);
    let mut rebuilt = Gateway::decode_state(gateway_config(), &live.encode_state()).unwrap();
    assert_eq!(rebuilt.encode_state(), live.encode_state());
    for &(c, s, r) in &msgs[1_500..] {
        live.apply_logged(c, s, r).unwrap();
        rebuilt.apply_logged(c, s, r).unwrap();
    }
    assert_eq!(rebuilt.encode_state(), live.encode_state());
    // The limits did their work along the way.
    let rejects = (1..=CLIENTS)
        .flat_map(|c| live.journal(c))
        .filter(|r| {
            matches!(
                r,
                Report::Reject {
                    reason: RejectReason::PositionLimit
                        | RejectReason::RateLimit
                        | RejectReason::KillSwitchActive,
                    ..
                }
            )
        })
        .count();
    assert!(rejects > 100, "{rejects}");
}

#[test]
fn seeded_crashes_recover_positions_kills_and_rate_windows() {
    let mut checked = 0;
    for seed in 0..20u64 {
        let msgs = workload(2_000 + seed, 2_000);
        for (p, policy) in [
            SyncPolicy::Always,
            SyncPolicy::EveryN(16),
            SyncPolicy::Never,
        ]
        .into_iter()
        .enumerate()
        {
            let mut rng = StdRng::seed_from_u64(seed * 7 + p as u64);
            let every = rng.random_range(150..400);
            let crash_at = rng.random_range(1..msgs.len());
            let (mut live, mut d, _) =
                recover(MemStorage::new(), cfg(policy, every), gateway_config()).unwrap();
            live.record_applied();
            connect_all(&mut live);
            let mut i = 0;
            while i < crash_at {
                let b = rng.random_range(1..=5).min(crash_at - i);
                deliver(&mut live, &msgs[i..i + b]);
                d.log_applied(&mut live).unwrap();
                i += b;
            }
            let mem = d.into_storage();
            let images = [
                ("process", mem.crash(|_, u| u)),
                ("durable only", mem.crash(|_, _| 0)),
                ("power", mem.crash(|_, u| rng.random_range(0..=u))),
            ];
            for (kind, image) in images {
                let (mut gw, report) = recover_mem(image).unwrap();
                let m = report.last_seq as usize;
                assert_eq!(
                    gw.encode_state(),
                    reference(&msgs, m).encode_state(),
                    "seed {seed} {policy:?} {kind}: recovered {m} of {crash_at}"
                );
                if kind == "process" {
                    for &(c, s, r) in &msgs[crash_at..] {
                        gw.apply_logged(c, s, r).unwrap();
                        live.apply_logged(c, s, r).unwrap();
                    }
                    assert_eq!(gw.encode_state(), live.encode_state(), "seed {seed}");
                    assert_eq!(state_hash(&gw), state_hash(&live));
                }
                checked += 1;
            }
        }
    }
    assert_eq!(checked, 180);
}

/// A node of the replicated exchange, and a gateway that finds a log and no
/// snapshot, begin with an empty machine: it must have the limits as well.
#[test]
fn an_empty_gateway_starts_with_the_limits_it_is_given() {
    let too_large = Request::NewOrder {
        cl_ord_id: 1,
        side: SIDE_BID,
        price: 100,
        quantity: gateway_config().risk.max_order_quantity + 1,
    };
    let mut gw = Gateway::start(gateway_config());
    connect_all(&mut gw);
    deliver(&mut gw, &[(1, 1, too_large)]);
    assert_eq!(gw.exchange().book().best_bid(), None);
    let same = reference(&[(1, 1, too_large)], 1);
    assert_eq!(gw.encode_state(), same.encode_state());
}
