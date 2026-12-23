//! Input that no well-behaved peer sends: numbers at the end of their range,
//! states and files that check out but make no sense, messages without end.
//! Most of these inputs were found by the fuzz targets in `engine/fuzz`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use sentinel_core::order::Side;
use sentinel_gateway::client::Client;
use sentinel_gateway::consensus::Msg;
use sentinel_gateway::feed::{FeedClient, FeedConfig, FeedMsg, FeedRequest, MAX_ASSEMBLIES};
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::intake::SLOTS;
use sentinel_gateway::protocol::{
    ClientMsg, FrameBuffer, Report, Request, ServerMsg, SIDE_ASK, SIDE_BID,
};
use sentinel_gateway::replication::{encode_records, FromReplica, Replica, ToReplica};
use sentinel_gateway::server::{start, Durability, ServerConfig};
use sentinel_gateway::snapshot::{decode_snapshot_bytes, encode_snapshot, recover, DurableConfig};
use sentinel_gateway::storage::MemStorage;
use sentinel_gateway::wal::{
    encode_record, scan_any, segment_name, Record, SyncPolicy, Wal, MAX_SEQ,
};

// ---------------------------------------------------------------------- feed

fn level(seq: u64) -> FeedMsg {
    FeedMsg::Level {
        seq,
        side: SIDE_BID,
        price: seq as i64,
        quantity: 1,
    }
}

fn part(as_of: u64, index: u32) -> FeedMsg {
    FeedMsg::SnapshotLevel {
        as_of,
        index,
        side: SIDE_ASK,
        price: i64::from(index) + 1,
        quantity: 1,
    }
}

/// A client whose first snapshot, of an empty book after message `as_of`,
/// has arrived.
fn synced(as_of: u64) -> FeedClient {
    let mut c = FeedClient::new(FeedConfig {
        max_buffer: 5,
        max_snapshot_levels: 12,
        ..FeedConfig::default()
    });
    c.start(0);
    c.on_msg(FeedMsg::SnapshotStart { as_of, count: 0 }, 0);
    assert!(c.is_synced());
    c
}

#[test]
fn feed_numbers_at_the_end_of_their_range_change_nothing() {
    let mut c = synced(3);
    for m in [
        level(u64::MAX),
        level(0),
        FeedMsg::Heartbeat { last_seq: u64::MAX },
        FeedMsg::SnapshotStart {
            as_of: u64::MAX,
            count: 0,
        },
        part(u64::MAX, 0),
    ] {
        assert!(c.on_msg(m, 0).is_empty(), "{m:?}");
    }
    assert_eq!(c.stats().invalid, 5);
    assert!(c.is_synced());
    c.on_msg(level(4), 0);
    assert_eq!(c.next_expected(), 5);

    // The largest number a message can have is applied like any other.
    let mut c = synced(u64::MAX - 2);
    c.on_msg(level(u64::MAX - 1), 0);
    assert!(c.is_synced());
    assert_eq!(c.next_expected(), u64::MAX);
}

#[test]
fn a_feed_client_holds_the_newest_messages_up_to_its_limit() {
    let mut c = synced(0);
    // Message 1 never comes.
    let mut asked = Vec::new();
    for seq in 2..500 {
        asked.extend(c.on_msg(level(seq), 0));
        assert!(c.held().0 <= 6, "{} held", c.held().0);
    }
    assert_eq!(asked[0], FeedRequest::Retransmit { from: 1, to: 1 });
    // A snapshot up to the oldest message still held closes the gap.
    c.on_msg(
        FeedMsg::SnapshotStart {
            as_of: 493,
            count: 0,
        },
        1,
    );
    assert!(c.is_synced());
    assert_eq!(c.next_expected(), 500);
}

#[test]
fn a_feed_client_holds_few_unfinished_snapshots() {
    let mut c = synced(0);
    for as_of in 1..100 {
        c.on_msg(part(as_of, 1), 0);
        assert!(c.held().1 <= MAX_ASSEMBLIES);
    }
    // One too old to be kept is not started.
    c.on_msg(part(1, 0), 0);
    assert_eq!(c.held().1, MAX_ASSEMBLIES);
    // and takes no other's place: the oldest kept can still be finished.
    let oldest = 100 - MAX_ASSEMBLIES as u64;
    c.on_msg(
        FeedMsg::SnapshotStart {
            as_of: oldest,
            count: 2,
        },
        0,
    );
    c.on_msg(part(oldest, 0), 0);
    assert_eq!(c.next_expected(), oldest + 1);
    let mut c = synced(0);
    for index in 0..1_000 {
        c.on_msg(part(9, index), 0);
        assert!(c.held().1 <= 12);
    }
}

#[test]
fn a_snapshot_needs_every_index_below_its_count() {
    let mut c = synced(0);
    c.on_msg(FeedMsg::SnapshotStart { as_of: 9, count: 2 }, 0);
    c.on_msg(part(9, 0), 0);
    c.on_msg(part(9, 2), 0);
    assert_eq!(c.next_expected(), 1, "applied without its second level");
}

// ----------------------------------------------------------- log and replicas

fn order(cl_ord_id: u64, price: i64) -> Request {
    Request::NewOrder {
        cl_ord_id,
        side: SIDE_BID,
        price,
        quantity: 1,
    }
}

fn segment(first: u64, records: &[Record]) -> Vec<u8> {
    let mut b = b"SNTLWAL3".to_vec();
    b.extend_from_slice(&first.to_le_bytes());
    for r in records {
        b.extend(encode_record(r));
    }
    b
}

#[test]
fn a_log_cannot_reach_the_last_number() {
    let read = |first: u64, records: &[Record]| {
        let mut s = MemStorage::new();
        s.put(&segment_name(first), segment(first, records));
        scan_any(&s, &mut |_| Ok(())).map(|scan| (s, scan))
    };
    let e = read(u64::MAX, &[Record::noop(u64::MAX, 1)]).unwrap_err();
    assert!(e.to_string().contains("out of range"), "{e}");
    assert!(read(u64::MAX, &[]).is_err());
    let e = read(
        MAX_SEQ,
        &[Record::noop(MAX_SEQ, 1), Record::noop(u64::MAX, 1)],
    )
    .unwrap_err();
    assert!(e.to_string().contains("out of range"), "{e}");

    let (s, scan) = read(MAX_SEQ, &[Record::noop(MAX_SEQ, 1)]).unwrap();
    assert_eq!(scan.next_seq, u64::MAX);
    let mut wal = Wal::open(s, &scan, SyncPolicy::Always, 1 << 20).unwrap();
    assert!(wal.append_record(&Record::noop(u64::MAX, 1)).is_err());
}

#[test]
fn a_replica_refuses_a_state_under_the_last_number() {
    let state = Gateway::new(GatewayConfig::default(), Default::default()).encode_state();
    assert!(decode_snapshot_bytes(&encode_snapshot(u64::MAX, &state)).is_err());
    let mut r = Replica::new(GatewayConfig::default(), 1);
    let install = |seq| ToReplica::Install(encode_snapshot(seq, &state)).encode();
    let out = r.on_frame(&install(u64::MAX));
    assert!(matches!(out[..], [FromReplica::Failed { seq: 0, .. }]));
    // The next largest works, and damaged frames after it are asked again.
    let out = r.on_frame(&install(MAX_SEQ));
    assert!(matches!(
        out[..],
        [FromReplica::Installed { seq: MAX_SEQ, .. }]
    ));
    let after = ToReplica::Records(encode_records(&[Record::noop(u64::MAX, 0)])).encode();
    assert_eq!(r.on_frame(&after), [FromReplica::Need { from: u64::MAX }]);
}

#[test]
fn consensus_messages_with_the_last_number_are_refused() {
    let append = |term, prev_index| {
        Msg::Append {
            term,
            prev_index,
            prev_term: 1,
            commit: 0,
            entries: vec![Record::noop(prev_index.wrapping_add(1), 1)],
        }
        .encode(1)
    };
    assert!(Msg::decode(&append(1, 7)).is_ok());
    assert!(Msg::decode(&append(1, u64::MAX)).is_err());
    assert!(Msg::decode(&append(1, MAX_SEQ)).is_err());
    assert!(Msg::decode(&append(u64::MAX, 7)).is_err());
}

// --------------------------------------------------------------------- state

/// The state after two bids of client 1 at different prices.
fn two_bids() -> Vec<u8> {
    let mut gw = Gateway::new(GatewayConfig::default(), Default::default());
    gw.apply_logged(1, 1, order(1, 100)).unwrap();
    gw.apply_logged(1, 2, order(2, 99)).unwrap();
    gw.encode_state()
}

fn decode(state: &[u8]) -> Result<Vec<u8>, &'static str> {
    Gateway::decode_state(GatewayConfig::default(), state).map(|gw| gw.encode_state())
}

/// Counters: next order id, next match id, clock; then a count and 45 bytes
/// per resting order (id, client, client order id, side, price, quantity,
/// time).
const ORDERS: usize = 32;
const ORDER: usize = 45;

#[test]
fn a_state_has_one_encoding() {
    let state = two_bids();
    assert_eq!(decode(&state).as_ref(), Ok(&state));
    // The same two orders, the worse price first.
    let mut swapped = state.clone();
    let (a, b) = (ORDERS, ORDERS + ORDER);
    swapped[a..b].copy_from_slice(&state[b..b + ORDER]);
    swapped[b..b + ORDER].copy_from_slice(&state[a..b]);
    assert_ne!(swapped, state);
    assert_eq!(decode(&swapped), Err("state not in its canonical form"));
}

#[test]
fn a_state_whose_counters_could_overflow_is_refused() {
    let with = |at: usize, v: u64| {
        let mut s = two_bids();
        s[at..at + 8].copy_from_slice(&v.to_le_bytes());
        decode(&s).map(|_| ())
    };
    for at in [0, 8, 16] {
        assert_eq!(with(at, u64::MAX), Err("counter out of range"), "{at}");
        assert_eq!(with(at, (1 << 62) + 1), Err("counter out of range"), "{at}");
    }
    assert_eq!(with(0, 1 << 62), Ok(()));
    // An order numbered, or timed, after the state's own counters: its number
    // would be given out again.
    assert_eq!(with(0, 1), Err("resting order newer than the state"));
    assert_eq!(with(16, 1), Err("resting order newer than the state"));
    // The request counter of the risk checks follows the used ids (one
    // client: its id, the lowest id allowed, a count and two ids); the
    // position and next request number follow it.
    let used = ORDERS + 2 * ORDER;
    let requests = used + 8 + (4 + 8 + 8 + 2 * 8);
    assert_eq!(with(requests, u64::MAX), Err("counter out of range"));
}

#[test]
fn a_session_number_or_a_position_out_of_range_is_refused() {
    let mut gw = Gateway::new(GatewayConfig::default(), Default::default());
    let sell = Request::NewOrder {
        cl_ord_id: 1,
        side: SIDE_ASK,
        price: 100,
        quantity: 77,
    };
    gw.apply_logged(2, 1, sell).unwrap();
    let buy = Request::NewOrder {
        cl_ord_id: 1,
        side: SIDE_BID,
        price: 100,
        quantity: 77,
    };
    gw.apply_logged(1, 1, buy).unwrap();
    let state = gw.encode_state();
    let refused = |old: u64, new: u64| {
        let mut errors = Vec::new();
        for at in 0..state.len() - 7 {
            if state[at..at + 8] == old.to_le_bytes() {
                let mut s = state.clone();
                s[at..at + 8].copy_from_slice(&new.to_le_bytes());
                errors.extend(decode(&s).err());
            }
        }
        errors
    };
    assert!(refused(77, i64::MAX as u64).contains(&"position out of range"));
    assert!(refused(2, u64::MAX).contains(&"request number out of range"));
}

#[test]
fn a_snapshot_with_a_state_that_makes_no_sense_is_skipped() {
    let mut s = MemStorage::new();
    let mut state = two_bids();
    state[..8].copy_from_slice(&u64::MAX.to_le_bytes());
    let name = sentinel_gateway::snapshot::snapshot_name(2);
    s.put(&name, encode_snapshot(2, &state));
    let records = [(1, order(1, 100)), (2, order(2, 99))].map(|(n, r)| Record {
        seq: n,
        term: 0,
        client: 1,
        client_seq: n,
        request: Some(r),
    });
    s.put(&segment_name(1), segment(1, &records));
    let cfg = DurableConfig::default();
    let (gw, _, report) = recover(s, cfg, GatewayConfig::default()).unwrap();
    assert_eq!(report.skipped_snapshots.len(), 1);
    assert_eq!(gw.encode_state(), two_bids());
}

// ----------------------------------------------------------------- exchange

/// The sum of two prices need not fit in 64 bits: the collar still compares
/// with the midpoint of the book.
#[test]
fn a_midpoint_between_the_highest_prices_is_right() {
    let mut cfg = GatewayConfig::default();
    cfg.risk.collar_bps = Some(1_000);
    let mut gw = Gateway::new(cfg, Default::default());
    let mut reports = 0;
    let mut send = |client: u32, seq: u64, side: u8, price: i64| {
        let request = Request::NewOrder {
            cl_ord_id: seq,
            side,
            price,
            quantity: 1,
        };
        gw.apply_logged(client, seq, request).unwrap();
        let done = gw.exchange().book().levels(Side::Bid).len()
            + gw.exchange().book().levels(Side::Ask).len();
        let rested = done > reports;
        reports = done;
        rested
    };
    const E17: i64 = 100_000_000_000_000_000;
    assert!(send(1, 1, SIDE_BID, 80 * E17));
    assert!(send(1, 2, SIDE_ASK, 90 * E17));
    // The midpoint is 8.5e18 and the collar a tenth of it on each side.
    assert!(send(2, 1, SIDE_BID, 77 * E17));
    assert!(!send(2, 2, SIDE_BID, 76 * E17));
}

// -------------------------------------------------------------------- server

fn scrape_inbound(addr: SocketAddr) -> u64 {
    let mut s = TcpStream::connect(addr).unwrap();
    s.write_all(b"GET /metrics HTTP/1.1\r\n\r\n").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out.lines()
        .find_map(|l| l.strip_prefix("sentinel_gateway_inbound_queue "))
        .unwrap()
        .parse()
        .unwrap()
}

/// A client may stop sending and read on: what it asked for is answered.
#[test]
fn a_client_that_only_stops_sending_gets_all_its_reports() {
    const ORDERS: u64 = 5_000;
    let server = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    })
    .unwrap();
    let mut s = TcpStream::connect(server.local_addr()).unwrap();
    let mut bytes = ClientMsg::Logon {
        client_id: 1,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    }
    .encode();
    for i in 1..=ORDERS {
        let request = order(i, 1 + (i % 50) as i64);
        bytes.extend(ClientMsg::App { seq: i, request }.encode());
    }
    s.write_all(&bytes).unwrap();
    s.shutdown(std::net::Shutdown::Write).unwrap();
    // Time for the reports to wait for this client.
    thread::sleep(Duration::from_millis(200));
    let mut got = Vec::new();
    s.read_to_end(&mut got).unwrap();
    let mut frames = FrameBuffer::default();
    let mut reports = 0;
    for part in got.chunks(4096) {
        frames.push(part);
        while let Some(f) = frames.next_frame().unwrap() {
            reports += u64::from(matches!(ServerMsg::decode(&f), Ok(ServerMsg::App { .. })));
        }
    }
    assert_eq!(reports, ORDERS);
    server.shutdown().unwrap();
}

/// A client that sends faster than its requests can be made durable waits in
/// its own socket: the core's queue stays short, and another client is served.
#[test]
fn a_flooding_client_fills_only_its_own_slots() {
    const ORDERS: u64 = 60_000;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("sentinel-flood-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let local = SocketAddr::from(([127, 0, 0, 1], 0));
    let server = start(ServerConfig {
        bind: local,
        metrics_bind: Some(local),
        durability: Some(Durability {
            dir: dir.clone(),
            cfg: DurableConfig {
                snapshot_every: 0,
                ..DurableConfig::default()
            },
        }),
        ..ServerConfig::default()
    })
    .unwrap();
    let metrics = server.metrics_addr().unwrap();
    // Its requests wait behind the other client's slots, on a slow disk for
    // seconds: a short heartbeat would end the session.
    let mut other = Client::connect(server.local_addr(), 2, 20_000).unwrap();

    let mut flood = TcpStream::connect(server.local_addr()).unwrap();
    let mut bytes = ClientMsg::Logon {
        client_id: 1,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    }
    .encode();
    for i in 1..=ORDERS {
        let request = order(i, 1 + (i % 50) as i64);
        bytes.extend(ClientMsg::App { seq: i, request }.encode());
    }
    let mut reader = flood.try_clone().unwrap();
    let drain = thread::spawn(move || {
        let mut buf = [0u8; 1 << 16];
        let mut n = 0;
        while let Ok(k) = reader.read(&mut buf) {
            if k == 0 {
                break;
            }
            n += k;
        }
        n
    });
    let send = thread::spawn(move || {
        flood.write_all(&bytes).unwrap();
        flood
    });

    let (mut deepest, mut answered) = (0, 0u64);
    let started = Instant::now();
    while !send.is_finished() || answered < 5 {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "{answered} answered"
        );
        answered += 1;
        other.send(order(answered, 200)).unwrap();
        while !matches!(
            other.recv(Duration::from_secs(20)).unwrap(),
            Some(ServerMsg::App { report: Report::Ack { cl_ord_id, .. }, .. }) if cl_ord_id == answered
        ) {}
        deepest = deepest.max(scrape_inbound(metrics));
    }
    // Its slots, the other client's request and connections coming and going.
    assert!(deepest <= SLOTS as u64 + 4, "{deepest} events waiting");
    assert!(deepest >= SLOTS as u64 / 2, "no flood: {deepest} waiting");
    let flood = send.join().unwrap();
    flood.shutdown(std::net::Shutdown::Both).unwrap();
    assert!(drain.join().unwrap() > 0);
    server.shutdown().unwrap();
    let _ = std::fs::remove_dir_all(dir);
}
