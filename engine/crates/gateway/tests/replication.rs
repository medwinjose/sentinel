//! Replication: replicas fed the sequencer's log agree with it at every
//! checkpoint; a replica that applies a request wrongly is flagged at the
//! first checkpoint after the fault and rebuilt; damaged frames are never
//! applied; a crashed replica is rebuilt by state transfer or by replay;
//! the same over threads and loopback TCP.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::Request;
use sentinel_gateway::replica_net::{serve, wait_until, ReplicaServer, TcpLink, ThreadLink};
use sentinel_gateway::replication::*;
use sentinel_gateway::snapshot::{
    decode_snapshot_bytes, encode_snapshot, recover, state_hash, DurableConfig,
};
use sentinel_gateway::storage::{MemStorage, Storage};
use sentinel_gateway::wal::{Record, SyncPolicy};

const CLIENTS: u32 = 4;
/// Records between checkpoints.
const K: u64 = 50;
const N: usize = 5_000;
const T: Duration = Duration::from_secs(20);

/// Seeded requests of `CLIENTS` clients with their own request numbers
/// (the generator of the durability tests): new orders (some invalid, some
/// reusing an id), cancels (some of unknown ids) and replaces.
fn workload(seed: u64, n: usize) -> Vec<(u32, u64, Request)> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut next_cl = [1u64; CLIENTS as usize];
    let mut next_seq = [1u64; CLIENTS as usize];
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let c = rng.random_range(0..CLIENTS) as usize;
        let r: f64 = rng.random();
        let known = rng.random_range(1..next_cl[c].max(2));
        let request = if r < 0.55 {
            let reuse = rng.random::<f64>() < 0.02;
            let cl_ord_id = if reuse { known } else { next_cl[c] };
            if !reuse {
                next_cl[c] += 1;
            }
            Request::NewOrder {
                cl_ord_id,
                side: rng.random_range(0..2),
                price: if rng.random::<f64>() < 0.02 {
                    0
                } else {
                    rng.random_range(95..=105)
                },
                quantity: rng.random_range(1..=20),
            }
        } else if r < 0.8 {
            Request::Cancel { cl_ord_id: known }
        } else {
            next_cl[c] += 1;
            Request::Replace {
                cl_ord_id: known,
                new_cl_ord_id: next_cl[c] - 1,
                price: rng.random_range(95..=105),
                quantity: rng.random_range(1..=20),
            }
        };
        out.push((c as u32 + 1, next_seq[c], request));
        next_seq[c] += 1;
    }
    out
}

fn gw_cfg() -> GatewayConfig {
    GatewayConfig::default()
}

/// A single gateway that applied the requests directly; returns it and its
/// state hash after every checkpoint record and after the last record
/// (indexed by record; other entries 0, never compared).
fn reference(msgs: &[(u32, u64, Request)]) -> (Gateway, Vec<u64>) {
    let mut gw = Gateway::new(gw_cfg(), Default::default());
    let mut hashes = vec![0; msgs.len() + 1];
    for (i, (c, s, r)) in msgs.iter().enumerate() {
        gw.apply_logged(*c, *s, *r).unwrap();
        let _ = gw.exchange_mut().take_market_data();
        let seq = i + 1;
        if (seq as u64).is_multiple_of(K) || seq == msgs.len() {
            hashes[seq] = state_hash(&gw);
        }
    }
    (gw, hashes)
}

fn sequencer<S: Storage>(storage: S) -> Sequencer<S> {
    let cfg = DurableConfig {
        policy: SyncPolicy::Always,
        segment_bytes: 1 << 16,
        snapshot_every: 0,
    };
    let (gw, d, _) = recover(storage, cfg, gw_cfg()).unwrap();
    Sequencer::new(gw, d)
}

fn inline_links(n: u32, faults: &[(u32, Fault)]) -> BTreeMap<u32, Box<dyn ReplicaLink>> {
    (1..=n)
        .map(|id| {
            let mut r = Replica::new(gw_cfg(), K);
            for (f_id, f) in faults {
                if *f_id == id {
                    r = r.with_fault(*f);
                }
            }
            (id, Box::new(InlineLink::new(r)) as Box<dyn ReplicaLink>)
        })
        .collect()
}

/// Submits the requests in batches of one to five, pumping after each.
fn drive<S: Storage>(c: &mut Cluster<S>, msgs: &[(u32, u64, Request)], rng: &mut StdRng) {
    let mut i = 0;
    while i < msgs.len() {
        let b = rng.random_range(1..=5).min(msgs.len() - i);
        c.submit(&msgs[i..i + b]).unwrap();
        c.pump();
        i += b;
    }
    c.pump();
}

/// The state a replica reports when asked (the link is drained of other
/// reports first; call it once the run is over).
fn state_of(link: &mut Box<dyn ReplicaLink>) -> (u64, Gateway) {
    link.send(ToReplica::StateRequest.encode()).unwrap();
    let mut got = None;
    assert!(wait_until(T, || {
        while let Ok(Some(f)) = link.try_recv() {
            if let Ok(FromReplica::State(s)) = FromReplica::decode(&f) {
                let (seq, state) = decode_snapshot_bytes(&s).unwrap();
                got = Some((seq, Gateway::decode_state(gw_cfg(), state).unwrap()));
            }
        }
        got.is_some()
    }));
    got.unwrap()
}

fn agreed(events: &[Event]) -> Vec<(u64, u64, usize)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Agreed { seq, hash, voters } => Some((*seq, *hash, *voters)),
            _ => None,
        })
        .collect()
}

fn flagged(events: &[Event]) -> Vec<(u32, u64)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Flagged { replica, seq, .. } => Some((*replica, *seq)),
            _ => None,
        })
        .collect()
}

fn checkpoints(n: usize) -> Vec<u64> {
    (1..=n as u64 / K).map(|i| i * K).collect()
}

// ------------------------------------------------------------- frames

#[test]
fn frames_round_trip() {
    let recs = vec![
        Record {
            seq: 7,
            term: 4,
            client: 3,
            client_seq: 2,
            request: Some(Request::Cancel { cl_ord_id: 9 }),
        },
        Record::noop(8, 5),
    ];
    for m in [
        ToReplica::Records(encode_records(&recs)),
        ToReplica::Install(vec![1, 2, 3]),
        ToReplica::StateRequest,
    ] {
        assert_eq!(ToReplica::decode(&m.encode()).unwrap(), m);
    }
    for m in [
        FromReplica::Hash { seq: 50, hash: 99 },
        FromReplica::Need { from: 3 },
        FromReplica::State(vec![4, 5]),
        FromReplica::Failed {
            seq: 2,
            what: "x".into(),
        },
        FromReplica::Installed { seq: 8, hash: 1 },
    ] {
        assert_eq!(FromReplica::decode(&m.encode()).unwrap(), m);
    }
}

// ---------------------------------------------------------- agreement

#[test]
fn replicas_agree_with_a_single_gateway_at_every_checkpoint() {
    for seed in 0..20u64 {
        let msgs = workload(seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        for n in [1u32, 3, 5] {
            let mut c = Cluster::new(sequencer(MemStorage::new()), inline_links(n, &[]));
            let mut rng = StdRng::seed_from_u64(seed ^ 0xA5);
            drive(&mut c, &msgs, &mut rng);
            let a = agreed(&c.events);
            let want: Vec<(u64, u64, usize)> = checkpoints(N)
                .into_iter()
                .map(|s| (s, ref_hashes[s as usize], n as usize))
                .collect();
            assert_eq!(a, want, "seed {seed}, {n} replicas");
            assert_eq!(a.len(), c.events.len(), "seed {seed}: {:?}", c.events);
            assert_eq!(c.sequencer.last_seq(), N as u64);
            assert_eq!(
                c.sequencer.gateway().encode_state(),
                ref_gw.encode_state(),
                "seed {seed}: sequencer"
            );
            for id in 1..=n {
                let (seq, gw) = state_of(c.link_mut(id).unwrap());
                assert_eq!(seq, N as u64);
                assert_eq!(
                    gw.encode_state(),
                    ref_gw.encode_state(),
                    "seed {seed}: {id}"
                );
            }
        }
    }
}

#[test]
fn replicas_on_threads_agree() {
    for seed in 0..5u64 {
        let msgs = workload(100 + seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        let links: BTreeMap<u32, Box<dyn ReplicaLink>> = (1..=3)
            .map(|id| {
                let l = ThreadLink::spawn(Replica::new(gw_cfg(), K)).unwrap();
                (id, Box::new(l) as Box<dyn ReplicaLink>)
            })
            .collect();
        let mut c = Cluster::new(sequencer(MemStorage::new()), links);
        let mut rng = StdRng::seed_from_u64(seed);
        drive(&mut c, &msgs, &mut rng);
        let last = *checkpoints(N).last().unwrap();
        assert!(wait_until(T, || {
            c.pump();
            c.monitor.agreed(last).is_some()
        }));
        let want: Vec<(u64, u64, usize)> = checkpoints(N)
            .into_iter()
            .map(|s| (s, ref_hashes[s as usize], 3))
            .collect();
        assert_eq!(agreed(&c.events), want, "seed {seed}");
        for id in 1..=3 {
            let (_, gw) = state_of(c.link_mut(id).unwrap());
            assert_eq!(gw.encode_state(), ref_gw.encode_state());
        }
    }
}

// ------------------------------------------------------ faulty replicas

/// The first checkpoint at which a replica that misapplies record `at`
/// differs from the reference, if any.
fn divergence(msgs: &[(u32, u64, Request)], ref_hashes: &[u64], at: u64) -> Option<u64> {
    let mut r = Replica::new(gw_cfg(), K).with_fault(Fault::Misapply { at });
    let recs: Vec<Record> = msgs
        .iter()
        .enumerate()
        .map(|(i, (c, s, q))| Record {
            seq: i as u64 + 1,
            term: 0,
            client: *c,
            client_seq: *s,
            request: Some(*q),
        })
        .collect();
    for rep in r.on_frame(&ToReplica::Records(encode_records(&recs)).encode()) {
        if let FromReplica::Hash { seq, hash } = rep {
            if hash != ref_hashes[seq as usize] {
                return Some(seq);
            }
        }
    }
    None
}

/// A random record whose misapplication shows at the first checkpoint at
/// or after it (a misapplication that changes nothing cannot be seen).
fn visible_fault(msgs: &[(u32, u64, Request)], ref_hashes: &[u64], rng: &mut StdRng) -> (u64, u64) {
    loop {
        let at = rng.random_range(1..=(N as u64 - 2 * K));
        let first = at.div_ceil(K) * K;
        if divergence(msgs, ref_hashes, at) == Some(first) {
            return (at, first);
        }
    }
}

#[test]
fn a_replica_that_misapplies_a_request_is_flagged_at_the_next_checkpoint() {
    let mut delays = Vec::new();
    for seed in 0..20u64 {
        let msgs = workload(200 + seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        let mut rng = StdRng::seed_from_u64(seed);
        let (at, first) = visible_fault(&msgs, &ref_hashes, &mut rng);
        let bad = rng.random_range(1..=3u32);
        let mut c = Cluster::new(
            sequencer(MemStorage::new()),
            inline_links(3, &[(bad, Fault::Misapply { at })]),
        );
        drive(&mut c, &msgs, &mut rng);
        assert_eq!(flagged(&c.events), vec![(bad, first)], "seed {seed}");
        delays.push(first - at);
        let rebuilt = c
            .events
            .iter()
            .find_map(|e| match e {
                Event::Rebuilt { replica, seq } if *replica == bad => Some(*seq),
                _ => None,
            })
            .expect("rebuilt");
        // Every checkpoint was decided by the right hash; after the
        // rebuild all three vote again.
        for (s, h, v) in agreed(&c.events) {
            assert_eq!(h, ref_hashes[s as usize], "seed {seed} at {s}");
            assert_eq!(v, if s <= first || s <= rebuilt { v } else { 3 });
        }
        assert!(rebuilt < first + 2 * K, "seed {seed}: rebuilt at {rebuilt}");
        for id in 1..=3 {
            let (_, gw) = state_of(c.link_mut(id).unwrap());
            assert_eq!(
                gw.encode_state(),
                ref_gw.encode_state(),
                "seed {seed}: {id}"
            );
        }
        assert!(c.monitor.statuses().values().all(|s| *s == Status::Live));
    }
    assert!(delays.iter().all(|d| *d < K));
    println!("detection delay in records: {delays:?}");
}

#[test]
fn five_replicas_catch_two_faulty_ones() {
    for seed in 0..10u64 {
        let msgs = workload(300 + seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        let mut rng = StdRng::seed_from_u64(seed);
        let (a1, f1) = visible_fault(&msgs, &ref_hashes, &mut rng);
        let (a2, f2) = visible_fault(&msgs, &ref_hashes, &mut rng);
        let mut c = Cluster::new(
            sequencer(MemStorage::new()),
            inline_links(
                5,
                &[
                    (2, Fault::Misapply { at: a1 }),
                    (4, Fault::Misapply { at: a2 }),
                ],
            ),
        );
        drive(&mut c, &msgs, &mut rng);
        let mut got = flagged(&c.events);
        got.sort();
        assert_eq!(got, vec![(2, f1), (4, f2)], "seed {seed}");
        for (s, h, _) in agreed(&c.events) {
            assert_eq!(h, ref_hashes[s as usize]);
        }
        for id in 1..=5 {
            let (_, gw) = state_of(c.link_mut(id).unwrap());
            assert_eq!(
                gw.encode_state(),
                ref_gw.encode_state(),
                "seed {seed}: {id}"
            );
        }
    }
}

#[test]
fn without_a_majority_nothing_is_flagged_or_rebuilt() {
    for seed in 0..10u64 {
        let msgs = workload(400 + seed, N);
        let (_, ref_hashes) = reference(&msgs);
        let mut rng = StdRng::seed_from_u64(seed);
        // Two different faults before the same checkpoint: three hashes.
        let (at, first) = loop {
            let (at, first) = visible_fault(&msgs, &ref_hashes, &mut rng);
            if at < first && divergence(&msgs, &ref_hashes, at + 1) == Some(first) {
                break (at, first);
            }
        };
        let mut c = Cluster::new(
            sequencer(MemStorage::new()),
            inline_links(
                3,
                &[
                    (1, Fault::Misapply { at }),
                    (2, Fault::Misapply { at: at + 1 }),
                ],
            ),
        );
        drive(&mut c, &msgs, &mut rng);
        assert!(flagged(&c.events).is_empty(), "seed {seed}");
        assert!(!c.events.iter().any(|e| matches!(e, Event::Rebuilt { .. })));
        let first_none = c.events.iter().find_map(|e| match e {
            Event::NoMajority { seq, hashes } => Some((*seq, hashes.len())),
            _ => None,
        });
        assert_eq!(first_none, Some((first, 3)), "seed {seed}");
        assert!(agreed(&c.events).iter().all(|(s, _, _)| *s < first));
    }
}

/// The stated limit: with three replicas, two that make the same mistake
/// outvote the honest one, which is flagged and rebuilt from them.
#[test]
fn two_replicas_with_the_same_fault_outvote_the_honest_one() {
    let msgs = workload(500, N);
    let (_, ref_hashes) = reference(&msgs);
    let mut rng = StdRng::seed_from_u64(1);
    let (at, first) = visible_fault(&msgs, &ref_hashes, &mut rng);
    let mut c = Cluster::new(
        sequencer(MemStorage::new()),
        inline_links(
            3,
            &[(1, Fault::Misapply { at }), (2, Fault::Misapply { at })],
        ),
    );
    drive(&mut c, &msgs, &mut rng);
    assert_eq!(flagged(&c.events), vec![(3, first)]);
    assert_ne!(c.monitor.agreed(first), Some(ref_hashes[first as usize]));
}

// ------------------------------------------------------ damaged frames

#[test]
fn every_single_bit_flip_of_a_frame_is_rejected() {
    let msgs = workload(600, 40);
    let (_, ref_hashes) = reference(&msgs);
    let recs: Vec<Record> = msgs
        .iter()
        .enumerate()
        .map(|(i, (c, s, q))| Record {
            seq: i as u64 + 1,
            term: 0,
            client: *c,
            client_seq: *s,
            request: Some(*q),
        })
        .collect();
    let frame = ToReplica::Records(encode_records(&recs)).encode();
    let mut flips = 0;
    for bit in 0..frame.len() * 8 {
        let mut bad = frame.clone();
        bad[bit / 8] ^= 1 << (bit % 8);
        let mut r = Replica::new(gw_cfg(), 10);
        let before = r.state_hash();
        let out = r.on_frame(&bad);
        assert_eq!(out, vec![FromReplica::Need { from: 1 }], "bit {bit}");
        assert_eq!(r.last_seq(), 0);
        assert_eq!(r.state_hash(), before);
        // The resent frame is applied.
        r.on_frame(&frame);
        assert_eq!(r.state_hash(), ref_hashes[40]);
        flips += 1;
    }
    println!("bit flips of one frame: {flips}");
    assert!(flips > 2_000);
}

#[test]
fn a_damaged_resend_is_asked_for_again() {
    let msgs = workload(601, 20);
    let (_, ref_hashes) = reference(&msgs);
    let recs: Vec<Record> = msgs
        .iter()
        .enumerate()
        .map(|(i, (c, s, q))| Record {
            seq: i as u64 + 1,
            term: 0,
            client: *c,
            client_seq: *s,
            request: Some(*q),
        })
        .collect();
    let mut r = Replica::new(gw_cfg(), 10);
    r.on_frame(&ToReplica::Records(encode_records(&recs[..10])).encode());
    // Records 11..20 lost: a later frame shows the gap.
    let later = ToReplica::Records(encode_records(&recs[15..])).encode();
    assert_eq!(r.on_frame(&later), vec![FromReplica::Need { from: 11 }]);
    assert_eq!(r.on_frame(&later), vec![]);
    let mut resend = ToReplica::Records(encode_records(&recs[10..])).encode();
    resend[30] ^= 4;
    assert_eq!(r.on_frame(&resend), vec![FromReplica::Need { from: 11 }]);
    resend[30] ^= 4;
    r.on_frame(&resend);
    assert_eq!(r.state_hash(), ref_hashes[20]);
}

#[test]
fn records_already_applied_are_skipped_in_an_overlapping_frame() {
    let msgs = workload(602, 15);
    let (_, ref_hashes) = reference(&msgs);
    let recs: Vec<Record> = msgs
        .iter()
        .enumerate()
        .map(|(i, (c, s, q))| Record {
            seq: i as u64 + 1,
            term: 0,
            client: *c,
            client_seq: *s,
            request: Some(*q),
        })
        .collect();
    let mut r = Replica::new(gw_cfg(), 100);
    r.on_frame(&ToReplica::Records(encode_records(&recs[..10])).encode());
    // A resend overlapping what was applied: 5..15.
    let out = r.on_frame(&ToReplica::Records(encode_records(&recs[4..])).encode());
    assert_eq!(out, vec![]);
    assert_eq!(r.last_seq(), 15);
    assert_eq!(r.state_hash(), ref_hashes[15]);
}

#[test]
fn random_flips_on_the_links_change_nothing() {
    let flips = std::rc::Rc::new(std::cell::Cell::new(0u64));
    for seed in 0..20u64 {
        let msgs = workload(700 + seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        let links: BTreeMap<u32, Box<dyn ReplicaLink>> = (1..=3u32)
            .map(|id| {
                let mut rng = StdRng::seed_from_u64(seed * 10 + u64::from(id));
                let flips = flips.clone();
                let l = CorruptingLink::new(
                    InlineLink::new(Replica::new(gw_cfg(), K)),
                    move |_, f: &mut Vec<u8>| {
                        if rng.random::<f64>() < 0.01 {
                            let bit = rng.random_range(0..f.len() * 8);
                            f[bit / 8] ^= 1 << (bit % 8);
                            flips.set(flips.get() + 1);
                        }
                    },
                );
                (id, Box::new(l) as Box<dyn ReplicaLink>)
            })
            .collect();
        let mut c = Cluster::new(sequencer(MemStorage::new()), links);
        let mut rng = StdRng::seed_from_u64(seed);
        drive(&mut c, &msgs, &mut rng);
        let want: Vec<(u64, u64, usize)> = checkpoints(N)
            .into_iter()
            .map(|s| (s, ref_hashes[s as usize], 3))
            .collect();
        assert_eq!(agreed(&c.events), want, "seed {seed}");
        assert!(flagged(&c.events).is_empty());
        for id in 1..=3 {
            let (_, gw) = state_of(c.link_mut(id).unwrap());
            assert_eq!(gw.encode_state(), ref_gw.encode_state());
        }
    }
    println!("frames damaged: {}", flips.get());
    assert!(flips.get() >= 100, "{} flips", flips.get());
}

#[test]
fn a_faulty_replica_is_rebuilt_while_frames_are_damaged() {
    let mut flips = 0u64;
    for seed in 0..10u64 {
        let msgs = workload(750 + seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        let mut rng = StdRng::seed_from_u64(seed);
        let (at, first) = visible_fault(&msgs, &ref_hashes, &mut rng);
        let bad = rng.random_range(1..=3u32);
        let counter = std::rc::Rc::new(std::cell::Cell::new(0u64));
        let links: BTreeMap<u32, Box<dyn ReplicaLink>> = (1..=3u32)
            .map(|id| {
                let mut r = Replica::new(gw_cfg(), K);
                if id == bad {
                    r = r.with_fault(Fault::Misapply { at });
                }
                let mut frng = StdRng::seed_from_u64(seed * 10 + u64::from(id));
                let counter = counter.clone();
                // One frame in ten damaged, so install frames are hit too.
                let l = CorruptingLink::new(InlineLink::new(r), move |_, f: &mut Vec<u8>| {
                    if frng.random::<f64>() < 0.1 {
                        let bit = frng.random_range(0..f.len() * 8);
                        f[bit / 8] ^= 1 << (bit % 8);
                        counter.set(counter.get() + 1);
                    }
                });
                (id, Box::new(l) as Box<dyn ReplicaLink>)
            })
            .collect();
        let mut c = Cluster::new(sequencer(MemStorage::new()), links);
        drive(&mut c, &msgs, &mut rng);
        assert_eq!(flagged(&c.events), vec![(bad, first)], "seed {seed}");
        assert!(
            c.monitor.statuses().values().all(|s| *s == Status::Live),
            "seed {seed}"
        );
        for (s, h, _) in agreed(&c.events) {
            assert_eq!(h, ref_hashes[s as usize]);
        }
        for id in 1..=3 {
            let link = c.link_mut(id).unwrap();
            // The state request itself may be damaged: ask until answered.
            let (_, gw) = loop {
                link.send(ToReplica::StateRequest.encode()).unwrap();
                let mut got = None;
                while let Ok(Some(f)) = link.try_recv() {
                    if let Ok(FromReplica::State(s)) = FromReplica::decode(&f) {
                        let (seq, st) = decode_snapshot_bytes(&s).unwrap();
                        got = Some((seq, Gateway::decode_state(gw_cfg(), st).unwrap()));
                    }
                }
                if let Some(g) = got {
                    break g;
                }
            };
            assert_eq!(
                gw.encode_state(),
                ref_gw.encode_state(),
                "seed {seed}: {id}"
            );
        }
        flips += counter.get();
    }
    println!("frames damaged: {flips}");
    assert!(flips >= 500);
}

// ------------------------------------------------------------ monitor

/// A small state file for the monitor tests.
fn state_file(seq: u64) -> Vec<u8> {
    let mut gw = Gateway::new(gw_cfg(), Default::default());
    gw.apply_logged(1, 1, Request::Cancel { cl_ord_id: 5 })
        .unwrap();
    sentinel_gateway::snapshot::encode_snapshot(seq, &gw.encode_state())
}

/// Replicas 1 and 2 agree at checkpoint 50, replica 3 differs.
fn monitor_with_flag() -> Monitor {
    let mut m = Monitor::new([1, 2, 3]);
    m.on_report(1, FromReplica::Hash { seq: 50, hash: 7 });
    m.on_report(2, FromReplica::Hash { seq: 50, hash: 7 });
    let (a, e) = m.on_report(3, FromReplica::Hash { seq: 50, hash: 9 });
    assert_eq!(a, vec![Action::Send(1, ToReplica::StateRequest)]);
    assert!(e.contains(&Event::Flagged {
        replica: 3,
        seq: 50,
        hash: 9,
        majority: 7
    }));
    m
}

#[test]
fn a_rebuild_sends_the_state_then_the_log_after_it() {
    let mut m = monitor_with_flag();
    let st = state_file(63);
    let (a, _) = m.on_report(1, FromReplica::State(st.clone()));
    assert_eq!(
        a,
        vec![
            Action::Send(3, ToReplica::Install(st.clone())),
            Action::SendLog { to: 3, from: 64 }
        ]
    );
    // Asking for records before confirming the install: the state is sent
    // again, then the log after it.
    let (a, _) = m.on_report(3, FromReplica::Need { from: 51 });
    assert_eq!(
        a,
        vec![
            Action::Send(3, ToReplica::Install(st)),
            Action::SendLog { to: 3, from: 64 }
        ]
    );
}

/// Two of five replicas differ, each in its own way: both are rebuilt from
/// a replica that reported the agreed hash, never from the other.
#[test]
fn a_rebuild_takes_the_state_of_a_replica_that_agreed() {
    let mut m = Monitor::new([1, 2, 3, 4, 5]);
    for (r, hash) in [(1, 9), (2, 8), (3, 7), (4, 7)] {
        m.on_report(r, FromReplica::Hash { seq: 50, hash });
    }
    let (a, e) = m.on_report(5, FromReplica::Hash { seq: 50, hash: 7 });
    let flagged: Vec<u32> = e
        .iter()
        .filter_map(|x| match x {
            Event::Flagged { replica, .. } => Some(*replica),
            _ => None,
        })
        .collect();
    assert_eq!(flagged, vec![1, 2]);
    let sources: Vec<u32> = a
        .iter()
        .filter_map(|x| match x {
            Action::Send(s, ToReplica::StateRequest) => Some(*s),
            _ => None,
        })
        .collect();
    assert!(!sources.is_empty());
    assert!(sources.iter().all(|s| [3, 4, 5].contains(s)), "{sources:?}");
}

#[test]
fn a_replica_waiting_for_a_state_is_not_sent_the_log_before_it() {
    let mut m = monitor_with_flag();
    let (a, _) = m.on_report(3, FromReplica::Need { from: 1 });
    assert_eq!(a, vec![]);
    let st = state_file(63);
    m.on_report(1, FromReplica::State(st));
    let (a, _) = m.on_report(3, FromReplica::Need { from: 1 });
    assert_eq!(a.last(), Some(&Action::SendLog { to: 3, from: 64 }));
}

#[test]
fn an_install_with_another_hash_is_not_accepted() {
    let mut m = monitor_with_flag();
    let st = state_file(63);
    let (seq, bytes) = decode_snapshot_bytes(&st).unwrap();
    let good = sentinel_gateway::snapshot::state_bytes_hash(bytes);
    m.on_report(1, FromReplica::State(st.clone()));
    let (a, e) = m.on_report(
        3,
        FromReplica::Installed {
            seq,
            hash: good ^ 1,
        },
    );
    assert_eq!(a, vec![Action::Send(1, ToReplica::StateRequest)]);
    assert!(matches!(e.as_slice(), [Event::Failed { replica: 3, .. }]));
    assert_eq!(m.status(3), Some(Status::Rebuilding));
    m.on_report(1, FromReplica::State(st));
    let (_, e) = m.on_report(3, FromReplica::Installed { seq, hash: good });
    assert_eq!(
        e,
        vec![Event::Rebuilt {
            replica: 3,
            seq: 63
        }]
    );
    assert_eq!(m.status(3), Some(Status::Live));
}

// ------------------------------------------------- crash and restart

#[test]
fn a_crashed_replica_is_rebuilt_by_state_transfer_or_replay() {
    for how in [Rejoin::StateTransfer, Rejoin::Replay] {
        for seed in 0..20u64 {
            let msgs = workload(800 + seed, N);
            let (ref_gw, ref_hashes) = reference(&msgs);
            let mut rng = StdRng::seed_from_u64(seed);
            let down_at = rng.random_range(1..N - 3 * K as usize);
            let up_at = down_at + rng.random_range(1..K as usize);
            let victim = rng.random_range(1..=3u32);
            let mut c = Cluster::new(sequencer(MemStorage::new()), inline_links(3, &[]));
            drive(&mut c, &msgs[..down_at], &mut rng);
            c.crash(victim);
            drive(&mut c, &msgs[down_at..up_at], &mut rng);
            let fresh = InlineLink::new(Replica::new(gw_cfg(), K));
            c.restart(victim, Box::new(fresh), how);
            drive(&mut c, &msgs[up_at..], &mut rng);
            let rebuilt = c.events.iter().find_map(|e| match e {
                Event::Rebuilt { replica, seq } if *replica == victim => Some(*seq),
                _ => None,
            });
            let next = (up_at as u64).div_ceil(K) * K;
            let r = rebuilt.expect("rebuilt");
            assert!(r <= next.max(K) + K, "{how:?} seed {seed}: {r} vs {next}");
            // Not before the newest checkpoint decided at the restart: a
            // replay is checked at every earlier one first.
            assert!(r >= (up_at as u64 / K) * K, "{how:?} seed {seed}: {r}");
            assert!(flagged(&c.events).is_empty());
            for (s, h, _) in agreed(&c.events) {
                assert_eq!(h, ref_hashes[s as usize]);
            }
            for id in 1..=3 {
                let (_, gw) = state_of(c.link_mut(id).unwrap());
                assert_eq!(gw.encode_state(), ref_gw.encode_state(), "{how:?} {seed}");
            }
        }
    }
}

/// Numbered records of a workload.
fn numbered(msgs: &[(u32, u64, Request)]) -> Vec<Record> {
    msgs.iter()
        .enumerate()
        .map(|(i, (c, s, q))| Record {
            seq: i as u64 + 1,
            term: 0,
            client: *c,
            client_seq: *s,
            request: Some(*q),
        })
        .collect()
}

#[test]
fn a_rebuild_whose_source_goes_down_asks_another_replica() {
    let mut m = monitor_with_flag();
    let (a, _) = m.on_down(1);
    assert_eq!(a, vec![Action::Send(2, ToReplica::StateRequest)]);
    assert_eq!(m.status(3), Some(Status::Rebuilding));
}

#[test]
fn a_report_from_before_a_crash_does_not_judge_the_restarted_replica() {
    let mut m = Monitor::new([1, 2, 3]);
    m.on_report(3, FromReplica::Hash { seq: 50, hash: 9 });
    m.on_down(3);
    m.on_up(3, Rejoin::Replay);
    m.on_report(1, FromReplica::Hash { seq: 50, hash: 7 });
    let (_, e) = m.on_report(2, FromReplica::Hash { seq: 50, hash: 7 });
    assert_eq!(
        e,
        vec![Event::Agreed {
            seq: 50,
            hash: 7,
            voters: 2
        }]
    );
    assert_eq!(m.status(3), Some(Status::Rebuilding));
}

#[test]
fn a_replay_ahead_of_the_vote_is_judged_when_the_checkpoint_is_decided() {
    let mut m = Monitor::new([1, 2, 3]);
    m.on_down(3);
    m.on_up(3, Rejoin::Replay);
    m.on_report(3, FromReplica::Hash { seq: 50, hash: 7 });
    m.on_report(1, FromReplica::Hash { seq: 50, hash: 7 });
    let (_, e) = m.on_report(2, FromReplica::Hash { seq: 50, hash: 7 });
    assert!(
        e.contains(&Event::Rebuilt {
            replica: 3,
            seq: 50
        }),
        "{e:?}"
    );
    assert_eq!(m.status(3), Some(Status::Live));
}

#[test]
fn a_replayed_replica_does_not_vote_on_checkpoints_before_it_rejoined() {
    let mut m = Monitor::new([1, 2, 3]);
    m.on_down(3);
    // Replica 2's report of checkpoint 50 was lost: it stays undecided.
    m.on_report(1, FromReplica::Hash { seq: 50, hash: 7 });
    m.on_report(1, FromReplica::Hash { seq: 100, hash: 8 });
    m.on_report(2, FromReplica::Hash { seq: 100, hash: 8 });
    m.on_up(3, Rejoin::Replay);
    m.on_report(3, FromReplica::Hash { seq: 50, hash: 7 });
    m.on_report(3, FromReplica::Hash { seq: 100, hash: 8 });
    assert_eq!(m.status(3), Some(Status::Live));
    let (_, e) = m.on_down(2);
    assert!(
        e.contains(&Event::Agreed {
            seq: 50,
            hash: 7,
            voters: 1
        }),
        "{e:?}"
    );
}

#[test]
fn a_gap_after_an_installed_state_is_asked_for_again() {
    let msgs = workload(603, 20);
    let recs = numbered(&msgs);
    let (at_10, _) = reference(&msgs[..10]);
    let mut r = Replica::new(gw_cfg(), 100);
    r.on_frame(&ToReplica::Records(encode_records(&recs[..10])).encode());
    let later = ToReplica::Records(encode_records(&recs[15..])).encode();
    assert_eq!(r.on_frame(&later), vec![FromReplica::Need { from: 11 }]);
    let state = encode_snapshot(10, &at_10.encode_state());
    let out = r.on_frame(&ToReplica::Install(state).encode());
    assert!(matches!(
        out.as_slice(),
        [FromReplica::Installed { seq: 10, .. }]
    ));
    assert_eq!(r.on_frame(&later), vec![FromReplica::Need { from: 11 }]);
}

#[test]
fn the_log_is_sent_again_in_frames_of_a_bounded_number_of_records() {
    let msgs = workload(604, RESEND_CHUNK + 10);
    let mut s = sequencer(MemStorage::new());
    let records = s.apply_batch(&msgs).unwrap();
    assert_eq!(records.len(), RESEND_CHUNK + 10);
    let frames = s.log_from(1).unwrap();
    assert_eq!(
        frames,
        vec![
            encode_records(&records[..RESEND_CHUNK]),
            encode_records(&records[RESEND_CHUNK..])
        ]
    );
}

/// A link that cannot send and does not notice it when reading.
struct DeafLink;

impl ReplicaLink for DeafLink {
    fn send(&mut self, _: Vec<u8>) -> io::Result<()> {
        Err(io::Error::other("cannot send"))
    }
    fn try_recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

#[test]
fn a_replica_that_cannot_be_sent_to_leaves_the_vote() {
    let msgs = workload(605, K as usize);
    let mut links = inline_links(2, &[]);
    links.insert(3, Box::new(DeafLink));
    let mut c = Cluster::new(sequencer(MemStorage::new()), links);
    c.submit(&msgs).unwrap();
    assert_eq!(c.monitor.status(3), Some(Status::Down));
    c.pump();
    let votes: Vec<_> = agreed(&c.events).iter().map(|(s, _, v)| (*s, *v)).collect();
    assert_eq!(votes, vec![(K, 2)]);
}

#[test]
fn a_crash_is_reported() {
    let mut c = Cluster::new(sequencer(MemStorage::new()), inline_links(3, &[]));
    c.crash(2);
    assert_eq!(c.events, vec![Event::Down { replica: 2 }]);
}

// ------------------------------------------------- write-ahead rule

/// Storage whose syncs fail once `fail` is set.
struct FailingSync {
    inner: MemStorage,
    fail: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Storage for FailingSync {
    fn list(&self) -> io::Result<Vec<String>> {
        self.inner.list()
    }
    fn read(&self, name: &str) -> io::Result<Vec<u8>> {
        self.inner.read(name)
    }
    fn append(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.append(name, bytes)
    }
    fn sync(&mut self, name: &str) -> io::Result<()> {
        if self.fail.get() {
            return Err(io::Error::other("sync failed"));
        }
        self.inner.sync(name)
    }
    fn truncate(&mut self, name: &str, len: u64) -> io::Result<()> {
        self.inner.truncate(name, len)
    }
    fn write_atomic(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        self.inner.write_atomic(name, bytes)
    }
    fn remove(&mut self, name: &str) -> io::Result<()> {
        self.inner.remove(name)
    }
}

#[test]
fn records_reach_replicas_only_after_the_log_commits_them() {
    let msgs = workload(900_001, 20);
    let fail = std::rc::Rc::new(std::cell::Cell::new(false));
    let storage = FailingSync {
        inner: MemStorage::new(),
        fail: fail.clone(),
    };
    let mut c = Cluster::new(sequencer(storage), inline_links(1, &[]));
    c.submit(&msgs[..10]).unwrap();
    fail.set(true);
    assert!(c.submit(&msgs[10..]).is_err());
    c.pump();
    let (seq, _) = state_of(c.link_mut(1).unwrap());
    assert_eq!(seq, 10);
}

// -------------------------------------------------------------- TCP

fn tcp_cluster(faults: &[(u32, Fault)]) -> (Cluster<MemStorage>, BTreeMap<u32, ReplicaServer>) {
    let mut servers = BTreeMap::new();
    let mut links: BTreeMap<u32, Box<dyn ReplicaLink>> = BTreeMap::new();
    for id in 1..=3u32 {
        let mut r = Replica::new(gw_cfg(), K);
        for (f_id, f) in faults {
            if *f_id == id {
                r = r.with_fault(*f);
            }
        }
        let srv = serve("127.0.0.1:0".parse().unwrap(), r).unwrap();
        links.insert(id, Box::new(TcpLink::connect(srv.local_addr()).unwrap()));
        servers.insert(id, srv);
    }
    (Cluster::new(sequencer(MemStorage::new()), links), servers)
}

#[test]
fn replication_over_loopback_tcp() {
    for seed in 0..5u64 {
        // Agreement.
        let msgs = workload(1_000 + seed, N);
        let (ref_gw, ref_hashes) = reference(&msgs);
        let (mut c, servers) = tcp_cluster(&[]);
        let mut rng = StdRng::seed_from_u64(seed);
        drive(&mut c, &msgs, &mut rng);
        let last = N as u64;
        assert!(wait_until(T, || {
            c.pump();
            c.monitor.agreed(last).is_some()
        }));
        let want: Vec<(u64, u64, usize)> = checkpoints(N)
            .into_iter()
            .map(|s| (s, ref_hashes[s as usize], 3))
            .collect();
        assert_eq!(agreed(&c.events), want, "seed {seed}");
        for (_, srv) in servers {
            let r = srv.stop().unwrap();
            assert_eq!(r.gateway().encode_state(), ref_gw.encode_state());
        }

        // A faulty replica.
        let (at, first) = visible_fault(&msgs, &ref_hashes, &mut rng);
        let bad = rng.random_range(1..=3u32);
        let (mut c, servers) = tcp_cluster(&[(bad, Fault::Misapply { at })]);
        drive(&mut c, &msgs, &mut rng);
        assert!(wait_until(T, || {
            c.pump();
            c.monitor.agreed(last).is_some()
                && c.monitor.statuses().values().all(|s| *s == Status::Live)
        }));
        assert_eq!(flagged(&c.events), vec![(bad, first)], "seed {seed}");
        for (_, srv) in servers {
            let r = srv.stop().unwrap();
            assert_eq!(r.gateway().encode_state(), ref_gw.encode_state());
        }
    }
}

#[test]
fn replicas_refuse_non_loopback_addresses() {
    let r = Replica::new(gw_cfg(), K);
    assert!(serve("0.0.0.0:0".parse().unwrap(), r).is_err());
    assert!(TcpLink::connect("10.0.0.1:7100".parse().unwrap()).is_err());
}
