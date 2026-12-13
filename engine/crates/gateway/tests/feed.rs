//! The market-data feed without I/O: the codec, the client's gap and
//! snapshot rules on hand-made messages, the publisher's answers, and a
//! seeded fault campaign in which subscribers rebuild the book through
//! channels that drop, duplicate and reorder messages.

use std::collections::{BTreeMap, VecDeque};

use proptest::prelude::*;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::feed::*;
use sentinel_gateway::protocol::{content, FrameBuffer, Request, SIDE_ASK, SIDE_BID, VERSION};

// ---------------------------------------------------------------------------
// Codec
// ---------------------------------------------------------------------------

fn feed_msg() -> impl Strategy<Value = FeedMsg> {
    prop_oneof![
        (
            any::<u64>(),
            any::<i64>(),
            any::<u64>(),
            any::<u8>(),
            any::<u64>()
        )
            .prop_map(
                |(seq, price, quantity, aggressor, match_id)| FeedMsg::Trade {
                    seq,
                    price,
                    quantity,
                    aggressor,
                    match_id
                }
            ),
        (any::<u64>(), any::<u8>(), any::<i64>(), any::<u64>()).prop_map(
            |(seq, side, price, quantity)| FeedMsg::Level {
                seq,
                side,
                price,
                quantity
            }
        ),
        any::<u64>().prop_map(|last_seq| FeedMsg::Heartbeat { last_seq }),
        (any::<u64>(), any::<u32>())
            .prop_map(|(as_of, count)| FeedMsg::SnapshotStart { as_of, count }),
        (
            any::<u64>(),
            any::<u32>(),
            any::<u8>(),
            any::<i64>(),
            any::<u64>()
        )
            .prop_map(
                |(as_of, index, side, price, quantity)| FeedMsg::SnapshotLevel {
                    as_of,
                    index,
                    side,
                    price,
                    quantity
                }
            ),
    ]
}

fn feed_request() -> impl Strategy<Value = FeedRequest> {
    prop_oneof![
        Just(FeedRequest::Snapshot),
        (any::<u64>(), any::<u64>()).prop_map(|(from, to)| FeedRequest::Retransmit { from, to }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn feed_messages_round_trip(m in feed_msg()) {
        prop_assert_eq!(FeedMsg::decode(content(&m.encode())), Ok(m));
    }

    #[test]
    fn feed_requests_round_trip(r in feed_request()) {
        prop_assert_eq!(FeedRequest::decode(content(&r.encode())), Ok(r));
    }

    #[test]
    fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = FeedMsg::decode(&bytes);
        let _ = FeedRequest::decode(&bytes);
        let mut fb = FrameBuffer::default();
        fb.push(&bytes);
        while let Ok(Some(c)) = fb.next_frame() {
            let _ = FeedMsg::decode(&c);
        }
    }

    #[test]
    fn a_feed_stream_cut_anywhere_decodes_the_same(
        msgs in proptest::collection::vec(feed_msg(), 1..20),
        cuts in proptest::collection::vec(1usize..40, 1..50),
    ) {
        let stream: Vec<u8> = msgs.iter().flat_map(|m| m.encode()).collect();
        let mut fb = FrameBuffer::default();
        let mut got = Vec::new();
        let (mut pos, mut i) = (0, 0);
        while pos < stream.len() {
            let n = cuts[i % cuts.len()].min(stream.len() - pos);
            fb.push(&stream[pos..pos + n]);
            pos += n;
            i += 1;
            while let Some(c) = fb.next_frame().map_err(|e| TestCaseError::fail(e.to_string()))? {
                got.push(FeedMsg::decode(&c).map_err(|e| TestCaseError::fail(e.to_string()))?);
            }
        }
        prop_assert_eq!(got, msgs);
    }
}

#[test]
fn feed_layouts_are_fixed() {
    let level = FeedMsg::Level {
        seq: 7,
        side: SIDE_ASK,
        price: 101,
        quantity: 5,
    }
    .encode();
    assert_eq!(level.len(), 2 + 2 + 25);
    assert_eq!(&level[..4], &[27, 0, VERSION, 0xA2]);
    assert_eq!(&level[4..12], &7u64.to_le_bytes());
    assert_eq!(level[12], SIDE_ASK);
    let sizes = [
        (
            FeedMsg::Trade {
                seq: 1,
                price: 1,
                quantity: 1,
                aggressor: 0,
                match_id: 1,
            },
            37,
        ),
        (FeedMsg::Heartbeat { last_seq: 1 }, 12),
        (FeedMsg::SnapshotStart { as_of: 1, count: 1 }, 16),
        (
            FeedMsg::SnapshotLevel {
                as_of: 1,
                index: 0,
                side: 0,
                price: 1,
                quantity: 1,
            },
            33,
        ),
    ];
    for (m, n) in sizes {
        assert_eq!(m.encode().len(), n, "{m:?}");
    }
    assert_eq!(FeedRequest::Snapshot.encode(), vec![2, 0, VERSION, 0x21]);
    assert_eq!(
        FeedRequest::Retransmit { from: 1, to: 2 }.encode().len(),
        4 + 16
    );
}

// ---------------------------------------------------------------------------
// Client rules on hand-made messages
// ---------------------------------------------------------------------------

fn level(seq: u64, price: i64, quantity: u64) -> FeedMsg {
    FeedMsg::Level {
        seq,
        side: SIDE_BID,
        price,
        quantity,
    }
}

fn snap(as_of: u64, levels: &[(u8, i64, u64)]) -> Vec<FeedMsg> {
    let mut out = vec![FeedMsg::SnapshotStart {
        as_of,
        count: levels.len() as u32,
    }];
    for (i, &(side, price, quantity)) in levels.iter().enumerate() {
        out.push(FeedMsg::SnapshotLevel {
            as_of,
            index: i as u32,
            side,
            price,
            quantity,
        });
    }
    out
}

fn synced_client() -> FeedClient {
    let mut c = FeedClient::new(FeedConfig::default());
    assert_eq!(c.start(0), vec![FeedRequest::Snapshot]);
    for m in snap(2, &[(SIDE_BID, 100, 5)]) {
        assert!(c.on_msg(m, 1).is_empty());
    }
    assert_eq!(c.next_expected(), 3);
    assert!(c.is_synced());
    c
}

#[test]
fn applies_in_order_and_ignores_duplicates() {
    let mut c = synced_client();
    assert!(c.on_msg(level(3, 101, 4), 2).is_empty());
    assert!(c.on_msg(level(3, 101, 9), 3).is_empty());
    assert_eq!(c.stats().duplicates, 1);
    assert_eq!(c.levels(Side::Bid), &BTreeMap::from([(100, 5), (101, 4)]));
    assert!(c.on_msg(level(4, 100, 0), 4).is_empty());
    assert_eq!(c.levels(Side::Bid), &BTreeMap::from([(101, 4)]));
    assert!(c.is_synced());
}

#[test]
fn a_gap_is_asked_for_once_and_closed_by_the_retransmission() {
    let mut c = synced_client();
    assert_eq!(
        c.on_msg(level(5, 101, 1), 10),
        vec![FeedRequest::Retransmit { from: 3, to: 4 }]
    );
    assert!(c.on_msg(level(6, 102, 1), 11).is_empty());
    assert_eq!(c.stats().gaps, 1);
    assert!(!c.is_synced());
    assert!(c.on_msg(level(4, 103, 1), 12).is_empty());
    assert!(c.on_msg(level(3, 104, 1), 15).is_empty());
    assert_eq!(c.next_expected(), 7);
    assert!(c.is_synced());
    assert_eq!(c.stats().recoveries_ms, vec![5]);
    assert_eq!(c.levels(Side::Bid).len(), 5);
}

#[test]
fn a_tail_gap_is_found_by_the_heartbeat() {
    let mut c = synced_client();
    assert_eq!(
        c.on_msg(FeedMsg::Heartbeat { last_seq: 4 }, 5),
        vec![FeedRequest::Retransmit { from: 3, to: 4 }]
    );
    assert!(c.on_msg(FeedMsg::Heartbeat { last_seq: 2 }, 5).is_empty());
}

#[test]
fn unanswered_requests_are_repeated_then_a_snapshot_is_asked() {
    let mut c = synced_client();
    assert_eq!(c.on_msg(level(4, 101, 1), 0).len(), 1);
    assert!(c.on_tick(49).is_empty());
    let retry = vec![FeedRequest::Retransmit { from: 3, to: 3 }];
    assert_eq!(c.on_tick(50), retry);
    assert_eq!(c.on_tick(100), retry);
    assert_eq!(c.on_tick(150), vec![FeedRequest::Snapshot]);
    assert_eq!(c.on_tick(200), vec![FeedRequest::Snapshot]);
    // The snapshot after message 5 drops the buffered message 4.
    for m in snap(5, &[(SIDE_ASK, 110, 2)]) {
        c.on_msg(m, 210);
    }
    assert_eq!(c.next_expected(), 6);
    assert!(c.levels(Side::Bid).is_empty());
    assert_eq!(c.levels(Side::Ask), &BTreeMap::from([(110, 2)]));
    assert!(c.is_synced());
    assert_eq!(c.stats().snapshots_applied, 2);
}

#[test]
fn a_snapshot_is_assembled_in_any_order_and_a_stale_one_ignored() {
    let mut c = FeedClient::new(FeedConfig::default());
    c.start(0);
    // Live messages before the snapshot are held.
    c.on_msg(level(4, 120, 3), 1);
    c.on_msg(level(3, 121, 3), 1);
    let mut s = snap(
        3,
        &[(SIDE_BID, 100, 1), (SIDE_BID, 99, 2), (SIDE_ASK, 101, 3)],
    );
    s.reverse();
    for m in s {
        c.on_msg(m, 2);
    }
    // Message 3 is in the snapshot and dropped; 4 is applied after it.
    assert_eq!(c.next_expected(), 5);
    assert_eq!(
        c.levels(Side::Bid),
        &BTreeMap::from([(99, 2), (100, 1), (120, 3)])
    );
    assert!(c.is_synced());
    for m in snap(2, &[(SIDE_BID, 50, 1)]) {
        c.on_msg(m, 3);
    }
    assert_eq!(c.next_expected(), 5);
    assert_eq!(c.levels(Side::Bid).len(), 3);
}

#[test]
fn an_incomplete_snapshot_is_not_applied() {
    let mut c = FeedClient::new(FeedConfig::default());
    c.start(0);
    let s = snap(3, &[(SIDE_BID, 100, 1), (SIDE_BID, 99, 2)]);
    c.on_msg(s[0], 1);
    c.on_msg(s[2], 1);
    assert_eq!(c.next_expected(), 0);
    assert_eq!(c.on_tick(60), vec![FeedRequest::Snapshot]);
}

// ---------------------------------------------------------------------------
// Publisher
// ---------------------------------------------------------------------------

fn order(id: u64, side: Side, price: i64, quantity: u64) -> Order {
    Order {
        id,
        agent_id: 1,
        side,
        price,
        quantity,
        timestamp: id,
    }
}

#[test]
fn the_publisher_reads_levels_from_the_book_and_keeps_recent_messages() {
    let mut x = Exchange::new();
    let mut p = Publisher::new(3);
    x.apply(
        1,
        Request::NewOrder {
            cl_ord_id: 1,
            side: SIDE_BID,
            price: 100,
            quantity: 5,
        },
    );
    let (t, l) = x.take_market_data();
    assert_eq!(
        p.publish(x.book(), &t, &l),
        vec![FeedMsg::Level {
            seq: 1,
            side: SIDE_BID,
            price: 100,
            quantity: 5
        }]
    );
    x.apply(
        2,
        Request::NewOrder {
            cl_ord_id: 1,
            side: SIDE_ASK,
            price: 100,
            quantity: 7,
        },
    );
    let (t, l) = x.take_market_data();
    assert_eq!(
        p.publish(x.book(), &t, &l),
        vec![
            FeedMsg::Trade {
                seq: 2,
                price: 100,
                quantity: 5,
                aggressor: SIDE_ASK,
                match_id: 1
            },
            FeedMsg::Level {
                seq: 3,
                side: SIDE_BID,
                price: 100,
                quantity: 0
            },
            FeedMsg::Level {
                seq: 4,
                side: SIDE_ASK,
                price: 100,
                quantity: 2
            },
        ]
    );
    // A request that changes no level publishes nothing.
    x.apply(1, Request::Cancel { cl_ord_id: 9 });
    let (t, l) = x.take_market_data();
    assert!(p.publish(x.book(), &t, &l).is_empty());
    assert_eq!(p.last_seq(), 4);
    assert_eq!(p.heartbeat(), FeedMsg::Heartbeat { last_seq: 4 });
    // The ring holds 2..=4.
    let r = p.on_request(FeedRequest::Retransmit { from: 3, to: 9 }, x.book());
    assert_eq!(
        r.iter().map(|m| m.seq()).collect::<Vec<_>>(),
        vec![Some(3), Some(4)]
    );
    let old = p.on_request(FeedRequest::Retransmit { from: 1, to: 4 }, x.book());
    assert_eq!(old, snap(4, &[(SIDE_ASK, 100, 2)]));
    assert!(p
        .on_request(FeedRequest::Retransmit { from: 5, to: 9 }, x.book())
        .is_empty());
    assert_eq!(book_hash(x.book()), {
        let mut c = FeedClient::new(FeedConfig::default());
        c.start(0);
        for m in old {
            c.on_msg(m, 0);
        }
        c.state_hash()
    });
}

#[test]
fn the_hash_sees_every_level_field() {
    let mut a = OrderBook::new();
    let _ = a.add_limit_order(order(1, Side::Bid, 100, 5));
    let base = book_hash(&a);
    for (side, price, qty) in [
        (Side::Ask, 100, 5),
        (Side::Bid, 101, 5),
        (Side::Bid, 100, 6),
    ] {
        let mut b = OrderBook::new();
        let _ = b.add_limit_order(order(1, side, price, qty));
        assert_ne!(book_hash(&b), base);
    }
    assert_ne!(book_hash(&OrderBook::new()), base);
}

// ---------------------------------------------------------------------------
// Fault campaign
// ---------------------------------------------------------------------------

/// A channel that drops, duplicates and delays messages (so they can
/// overtake each other), driven by its own seeded generator.
struct Lossy<T> {
    rng: StdRng,
    drop: f64,
    dup: f64,
    delay: f64,
    queue: VecDeque<(u64, T)>,
}

impl<T: Copy> Lossy<T> {
    fn new(seed: u64, drop: f64) -> Self {
        Self {
            rng: StdRng::seed_from_u64(seed),
            drop,
            dup: 0.05,
            delay: 0.1,
            queue: VecDeque::new(),
        }
    }

    fn send(&mut self, now: u64, msg: T) {
        if self.rng.random::<f64>() < self.drop {
            return;
        }
        let copies = if self.rng.random::<f64>() < self.dup {
            2
        } else {
            1
        };
        for _ in 0..copies {
            let at = if self.rng.random::<f64>() < self.delay {
                now + self.rng.random_range(1..30)
            } else {
                now + 1
            };
            self.queue.push_back((at, msg));
        }
    }

    fn due(&mut self, now: u64) -> Vec<T> {
        let mut out = Vec::new();
        let mut keep = VecDeque::new();
        while let Some((at, m)) = self.queue.pop_front() {
            if at <= now {
                out.push(m);
            } else {
                keep.push_back((at, m));
            }
        }
        self.queue = keep;
        out
    }
}

struct Subscriber {
    client: FeedClient,
    down: Lossy<FeedMsg>,
    up: Lossy<FeedRequest>,
}

fn random_request(rng: &mut StdRng, next_id: &mut [u64; 4], client: usize) -> Request {
    let r: f64 = rng.random();
    let known = rng.random_range(1..next_id[client].max(2));
    if r < 0.6 {
        next_id[client] += 1;
        Request::NewOrder {
            cl_ord_id: next_id[client] - 1,
            side: rng.random_range(0..2),
            price: rng.random_range(95..=105),
            quantity: rng.random_range(1..=20),
        }
    } else if r < 0.85 {
        Request::Cancel { cl_ord_id: known }
    } else {
        next_id[client] += 1;
        Request::Replace {
            cl_ord_id: known,
            new_cl_ord_id: next_id[client] - 1,
            price: rng.random_range(95..=105),
            quantity: rng.random_range(1..=20),
        }
    }
}

struct CampaignResult {
    steps: u64,
    published: u64,
    gaps: u64,
    snapshots: u64,
    retransmits: u64,
    duplicates: u64,
    recoveries: Vec<u64>,
}

fn campaign(seed: u64, requests: usize, ring: usize) -> CampaignResult {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut x = Exchange::new();
    let mut p = Publisher::new(ring);
    let mut subs: Vec<Subscriber> = (0..8u64)
        .map(|i| {
            let drop = 0.05 + 0.15 * i as f64 / 7.0;
            Subscriber {
                client: FeedClient::new(FeedConfig::default()),
                down: Lossy::new(seed * 100 + 2 * i, drop),
                up: Lossy::new(seed * 100 + 2 * i + 1, drop),
            }
        })
        .collect();
    for s in subs.iter_mut() {
        for r in s.client.start(0) {
            s.up.send(0, r);
        }
    }
    let mut next_id = [1u64; 4];
    let mut sent = 0;
    let mut now = 0u64;
    loop {
        now += 1;
        if sent < requests {
            let c = sent % 4;
            let req = random_request(&mut rng, &mut next_id, c);
            x.apply(c as u32 + 1, req);
            sent += 1;
            let (t, l) = x.take_market_data();
            for m in p.publish(x.book(), &t, &l) {
                for s in subs.iter_mut() {
                    s.down.send(now, m);
                }
            }
        }
        if now.is_multiple_of(10) {
            let hb = p.heartbeat();
            for s in subs.iter_mut() {
                s.down.send(now, hb);
            }
        }
        for s in subs.iter_mut() {
            for req in s.up.due(now) {
                for m in p.on_request(req, x.book()) {
                    s.down.send(now, m);
                }
            }
            let mut asks = Vec::new();
            for m in s.down.due(now) {
                asks.extend(s.client.on_msg(m, now));
            }
            asks.extend(s.client.on_tick(now));
            for r in asks {
                s.up.send(now, r);
            }
        }
        let settled = subs
            .iter()
            .all(|s| s.client.is_synced() && s.client.next_expected() == p.last_seq() + 1);
        if sent == requests && settled {
            break;
        }
        assert!(now < 1_000_000, "seed {seed}: subscribers did not settle");
    }
    let want = book_hash(x.book());
    let bids = book_levels(x.book(), Side::Bid);
    let asks = book_levels(x.book(), Side::Ask);
    let mut res = CampaignResult {
        steps: now,
        published: p.last_seq(),
        gaps: 0,
        snapshots: 0,
        retransmits: 0,
        duplicates: 0,
        recoveries: Vec::new(),
    };
    for (i, s) in subs.iter().enumerate() {
        assert_eq!(s.client.state_hash(), want, "seed {seed}, subscriber {i}");
        assert_eq!(
            s.client.levels(Side::Bid),
            &bids,
            "seed {seed}, subscriber {i}"
        );
        assert_eq!(
            s.client.levels(Side::Ask),
            &asks,
            "seed {seed}, subscriber {i}"
        );
        let st = s.client.stats();
        res.gaps += st.gaps;
        res.snapshots += st.snapshots_applied;
        res.retransmits += st.retransmit_requests;
        res.duplicates += st.duplicates;
        res.recoveries.extend(&st.recoveries_ms);
    }
    res
}

fn percentile(sorted: &[u64], q: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let i = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[i]
}

#[test]
fn subscribers_rebuild_the_book_through_lossy_channels() {
    let mut all = Vec::new();
    let (mut gaps, mut snaps, mut retr, mut dups, mut published) = (0, 0, 0, 0, 0);
    for seed in 1..=20 {
        let r = campaign(seed, 3_000, 64);
        assert!(
            r.gaps > 0 && r.snapshots > 8,
            "seed {seed}: recovery not exercised"
        );
        gaps += r.gaps;
        snaps += r.snapshots;
        retr += r.retransmits;
        dups += r.duplicates;
        published += r.published;
        all.extend(r.recoveries);
        eprintln!(
            "seed {seed}: steps {}, published {}, gaps {}, snapshots applied {}, retransmit requests {}",
            r.steps, r.published, r.gaps, r.snapshots, r.retransmits
        );
    }
    all.sort_unstable();
    eprintln!(
        "20 seeds x 8 subscribers: published {published}, gaps {gaps}, snapshots applied {snaps} \
         (8 per seed are the initial ones), retransmit requests {retr}, duplicates {dups}; \
         recovery steps (1 step = 1 ms) n {} median {} p90 {} p99 {} max {}",
        all.len(),
        percentile(&all, 0.5),
        percentile(&all, 0.9),
        percentile(&all, 0.99),
        all.last().copied().unwrap_or(0)
    );
}
