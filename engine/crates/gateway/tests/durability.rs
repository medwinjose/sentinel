//! The write-ahead log, snapshots and recovery: record and snapshot
//! encodings, torn writes cut at every byte offset (in memory and on real
//! files), every single-bit flip, seeded crashes under each sync policy with
//! the recovered state compared to a gateway fed the same requests, and a
//! log failure stopping the server before its outputs are sent.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use proptest::prelude::*;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_gateway::client::Client;
use sentinel_gateway::feed::book_hash;
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::*;
use sentinel_gateway::server::{start, Durability, ServerConfig};
use sentinel_gateway::snapshot::*;
use sentinel_gateway::storage::{DirStorage, MemStorage, Storage};
use sentinel_gateway::wal::*;

const CLIENTS: u32 = 4;

/// Seeded requests of `CLIENTS` clients, each with its own request numbers:
/// new orders (some invalid, some reusing an id), cancels (some of unknown
/// ids) and replaces.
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

fn frame(client_seq: u64, request: Request) -> Vec<u8> {
    ClientMsg::App {
        seq: client_seq,
        request,
    }
    .encode()
}

/// Connects and logs on every client (connection id = client id).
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

/// Delivers requests as received bytes, one read per client run.
fn deliver(gw: &mut Gateway, msgs: &[(u32, u64, Request)]) {
    let mut i = 0;
    while i < msgs.len() {
        let c = msgs[i].0;
        let mut bytes = Vec::new();
        while i < msgs.len() && msgs[i].0 == c {
            bytes.extend(frame(msgs[i].1, msgs[i].2));
            i += 1;
        }
        gw.on_data(u64::from(c), &bytes, 0);
    }
}

/// A gateway fed the first `m` requests one read at a time.
fn reference(msgs: &[(u32, u64, Request)], m: usize) -> Gateway {
    let mut gw = Gateway::new(GatewayConfig::default(), Default::default());
    connect_all(&mut gw);
    for one in &msgs[..m] {
        deliver(&mut gw, std::slice::from_ref(one));
    }
    gw
}

fn cfg(policy: SyncPolicy, segment_bytes: u64, snapshot_every: u64) -> DurableConfig {
    DurableConfig {
        policy,
        segment_bytes,
        snapshot_every,
    }
}

/// Runs `msgs` through a gateway logging to `storage`, in reads of one to
/// five requests; returns the gateway and the log.
fn run_logged<S: Storage>(
    storage: S,
    c: DurableConfig,
    msgs: &[(u32, u64, Request)],
    rng: &mut StdRng,
) -> (Gateway, Durable<S>) {
    let (mut gw, mut d, _) = recover(storage, c, GatewayConfig::default()).unwrap();
    gw.record_applied();
    connect_all(&mut gw);
    let mut i = 0;
    while i < msgs.len() {
        let b = rng.random_range(1..=5).min(msgs.len() - i);
        deliver(&mut gw, &msgs[i..i + b]);
        d.log_applied(&mut gw).unwrap();
        i += b;
    }
    (gw, d)
}

fn recover_mem(storage: MemStorage) -> Result<(Gateway, RecoveryReport), WalError> {
    recover(
        storage,
        cfg(SyncPolicy::Always, 4096, 0),
        GatewayConfig::default(),
    )
    .map(|(gw, _, r)| (gw, r))
}

/// Every record in the log, in order.
fn records<S: Storage>(s: &S) -> Vec<Record> {
    let mut out = Vec::new();
    scan(s, &mut |r| {
        out.push(r);
        Ok(())
    })
    .unwrap();
    out
}

fn segments(s: &MemStorage) -> Vec<String> {
    let mut v: Vec<String> = s
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("wal-"))
        .collect();
    v.sort();
    v
}

// ---------------------------------------------------------------- codec

#[test]
fn crc32_matches_the_standard_check_value() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
}

#[test]
fn a_record_has_the_documented_layout() {
    let request = Request::NewOrder {
        cl_ord_id: 9,
        side: SIDE_ASK,
        price: 101,
        quantity: 4,
    };
    let rec = Record {
        seq: 7,
        term: 6,
        client: 3,
        client_seq: 5,
        request: Some(request),
    };
    let b = encode_record(&rec);
    assert_eq!(b.len(), REC_HEADER + 8 + 4 + 2 + 33);
    assert_eq!(b[..4], 47u32.to_le_bytes());
    assert_eq!(b[4..12], 7u64.to_le_bytes());
    assert_eq!(b[12..16], crc32(&b[..12]).to_le_bytes());
    assert_eq!(b[16..20], crc32(&b[20..]).to_le_bytes());
    assert_eq!(b[20..28], 6u64.to_le_bytes());
    assert_eq!(b[28..32], 3u32.to_le_bytes());
    // The request frame's content: version, type 0x02, the client's number.
    assert_eq!(b[32..34], [VERSION, 0x02]);
    assert_eq!(b[34..42], 5u64.to_le_bytes());
    assert_eq!(&b[32..], content(&frame(5, request)));
    // A no-op: the term, client 0 and no request.
    let noop = encode_record(&Record::noop(8, 6));
    assert_eq!(noop.len(), REC_HEADER + 8 + 4);
    assert_eq!(noop[20..28], 6u64.to_le_bytes());
    assert_eq!(noop[28..32], 0u32.to_le_bytes());
    assert_eq!(decode_record(&noop), Ok((Record::noop(8, 6), noop.len())));
}

fn any_request() -> impl Strategy<Value = Request> {
    prop_oneof![
        (any::<u64>(), any::<u8>(), any::<i64>(), any::<u64>()).prop_map(
            |(cl_ord_id, side, price, quantity)| Request::NewOrder {
                cl_ord_id,
                side,
                price,
                quantity
            }
        ),
        any::<u64>().prop_map(|cl_ord_id| Request::Cancel { cl_ord_id }),
        (any::<u64>(), any::<u64>(), any::<i64>(), any::<u64>()).prop_map(
            |(cl_ord_id, new_cl_ord_id, price, quantity)| Request::Replace {
                cl_ord_id,
                new_cl_ord_id,
                price,
                quantity
            }
        ),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(500))]

    #[test]
    fn records_round_trip(
        reqs in prop::collection::vec((any::<u32>(), any::<u64>(), any_request()), 1..40),
        seg in 64u64..2048,
    ) {
        let empty = LogScan { segments: Vec::new(), next_seq: 1, torn: None };
        let mut wal = Wal::open(MemStorage::new(), &empty, SyncPolicy::Never, seg).unwrap();
        for (c, s, r) in &reqs {
            wal.append(*c, *s, *r).unwrap();
        }
        wal.commit().unwrap();
        let back = records(wal.storage());
        prop_assert_eq!(back.len(), reqs.len());
        for (i, (r, (c, s, q))) in back.iter().zip(&reqs).enumerate() {
            prop_assert_eq!(*r, Record { seq: i as u64 + 1, term: 0, client: *c, client_seq: *s, request: Some(*q) });
        }
    }

    #[test]
    fn random_bytes_never_panic_the_readers(
        bytes in prop::collection::vec(any::<u8>(), 0..400),
        prefix in any::<bool>(),
    ) {
        let mut s = MemStorage::new();
        let mut seg = Vec::new();
        if prefix {
            seg.extend_from_slice(b"SNTLWAL3");
            seg.extend_from_slice(&1u64.to_le_bytes());
        }
        seg.extend_from_slice(&bytes);
        s.put(&segment_name(1), seg);
        let _ = scan(&s, &mut |_| Ok(()));
        let _ = decode_snapshot(0, &bytes);
        let _ = Gateway::decode_state(GatewayConfig::default(), &bytes);
        let mut snap = MemStorage::new();
        snap.put(&snapshot_name(3), encode_snapshot(3, &bytes));
        let _ = recover_mem(snap);
    }
}

#[test]
fn snapshot_state_round_trips() {
    for seed in 0..5 {
        let msgs = workload(seed, 1_500);
        let gw = reference(&msgs, msgs.len());
        let state = gw.encode_state();
        let back = Gateway::decode_state(GatewayConfig::default(), &state).unwrap();
        assert_eq!(back.encode_state(), state, "seed {seed}");
        assert_eq!(
            book_hash(back.exchange().book()),
            book_hash(gw.exchange().book())
        );
        for side in [
            sentinel_core::order::Side::Bid,
            sentinel_core::order::Side::Ask,
        ] {
            assert_eq!(
                back.exchange().book().levels(side),
                gw.exchange().book().levels(side)
            );
        }
        let file = encode_snapshot(42, &state);
        assert_eq!(decode_snapshot(42, &file).unwrap(), state.as_slice());
        assert!(decode_snapshot(43, &file).is_err());
    }
}

// ---------------------------------------------------------------- torn writes

/// The log of `n` workload requests, written with segments of
/// `segment_bytes` and no snapshot.
fn written_log(seed: u64, n: usize, segment_bytes: u64) -> (Vec<(u32, u64, Request)>, MemStorage) {
    let msgs = workload(seed, n);
    let mut rng = StdRng::seed_from_u64(seed);
    let (_, d) = run_logged(
        MemStorage::new(),
        cfg(SyncPolicy::Never, segment_bytes, 0),
        &msgs,
        &mut rng,
    );
    (msgs, d.into_storage())
}

#[test]
fn a_log_cut_at_every_offset_recovers_the_whole_records_before_the_cut() {
    let (msgs, full) = written_log(11, 300, 4_096);
    let names = segments(&full);
    assert!(names.len() >= 3, "{} segments", names.len());
    let all = records(&full);
    assert_eq!(all.len(), msgs.len());
    // The reference state after each number of requests.
    let mut states = Vec::with_capacity(msgs.len() + 1);
    let mut gw = reference(&msgs, 0);
    states.push(gw.encode_state());
    for one in &msgs {
        deliver(&mut gw, std::slice::from_ref(one));
        states.push(gw.encode_state());
    }
    let mut before = 0usize; // records in earlier segments
    let mut cases = 0u64;
    for (i, name) in names.iter().enumerate() {
        let bytes = full.get(name).unwrap().to_vec();
        // End offset of each record of this segment.
        let mut ends = Vec::new();
        let mut at = SEG_HEADER;
        while at < bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            at += REC_HEADER + len;
            ends.push(at);
        }
        for k in 0..=bytes.len() {
            let mut s = MemStorage::new();
            for earlier in &names[..i] {
                s.put(earlier, full.get(earlier).unwrap().to_vec());
            }
            s.put(name, bytes[..k].to_vec());
            let m = before + ends.iter().filter(|&&e| e <= k).count();
            let (gw, d, report) = recover(
                s,
                cfg(SyncPolicy::Always, 4_096, 0),
                GatewayConfig::default(),
            )
            .unwrap_or_else(|e| panic!("{name} cut at {k}: {e}"));
            assert_eq!(report.last_seq, m as u64, "{name} cut at {k}");
            // A cut at a record boundary (or right after the header) leaves
            // a valid log; anywhere else is a torn write.
            let boundary = k == SEG_HEADER || ends.contains(&k);
            assert_eq!(report.torn.is_some(), !boundary, "{name} cut at {k}");
            assert_eq!(gw.encode_state(), states[m], "{name} cut at {k}");
            // The writer continues after the last whole record.
            let mut d = d;
            if m < all.len() {
                let next = all[m];
                d.wal_mut().append_record(&next).unwrap();
                d.wal_mut().commit().unwrap();
                let again = records(d.wal().storage());
                assert_eq!(again.len(), m + 1, "{name} cut at {k}");
                assert_eq!(again[..], all[..m + 1], "{name} cut at {k}");
            }
            cases += 1;
        }
        before += ends.len();
    }
    eprintln!(
        "torn-write cases (memory): {cases} offsets over {} segments, {} records",
        names.len(),
        all.len()
    );
}

/// A fresh directory under the system temp directory, removed with all it
/// holds when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!(
            "sentinel-wal-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_dir(from: &Path, to: &Path) {
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

#[test]
fn real_files_cut_at_every_offset_of_the_last_segment_recover() {
    let msgs = workload(12, 120);
    let dir = TempDir::new("cut");
    let mut rng = StdRng::seed_from_u64(12);
    let (_, d) = run_logged(
        DirStorage::open(dir.path()).unwrap(),
        cfg(SyncPolicy::Always, 2_048, 0),
        &msgs,
        &mut rng,
    );
    drop(d);
    let store = DirStorage::open(dir.path()).unwrap();
    let all = records(&store);
    let mut names: Vec<String> = store
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("wal-"))
        .collect();
    names.sort();
    assert!(names.len() >= 2);
    let last = names.last().unwrap().clone();
    let path = dir.path().join(&last);
    let bytes = fs::read(&path).unwrap();
    let mut ends = Vec::new();
    let mut at = SEG_HEADER;
    while at < bytes.len() {
        at += REC_HEADER + u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
        ends.push(at);
    }
    let whole_before = all.len() - ends.len();
    for k in 0..=bytes.len() {
        fs::write(&path, &bytes[..k]).unwrap();
        let (gw, d, report) = recover(
            DirStorage::open(dir.path()).unwrap(),
            cfg(SyncPolicy::Always, 2_048, 0),
            GatewayConfig::default(),
        )
        .unwrap_or_else(|e| panic!("cut at {k}: {e}"));
        let m = report.last_seq as usize;
        assert_eq!(
            m,
            whole_before + ends.iter().filter(|&&e| e <= k).count(),
            "cut at {k}"
        );
        let boundary = k == SEG_HEADER || ends.contains(&k);
        assert_eq!(report.torn.is_some(), !boundary, "cut at {k}");
        assert_eq!(gw.encode_state(), reference(&msgs, m).encode_state());
        // The torn tail is gone from the file itself.
        drop(d);
        let after = fs::read(&path).unwrap();
        assert!(after.len() <= k.max(SEG_HEADER));
        assert_eq!(records(&DirStorage::open(dir.path()).unwrap()).len(), m);
    }
    fs::write(&path, &bytes).unwrap();
    assert_eq!(records(&DirStorage::open(dir.path()).unwrap()), all);
    eprintln!(
        "torn-write cases (files): {} offsets of {last}",
        bytes.len() + 1
    );
}

#[test]
fn a_zero_filled_tail_is_a_torn_write() {
    let (msgs, full) = written_log(13, 60, 1 << 20);
    let name = segments(&full)[0].clone();
    for zeros in 1..=100 {
        let mut s = full.clone();
        let mut b = s.get(&name).unwrap().to_vec();
        b.extend(std::iter::repeat_n(0u8, zeros));
        s.put(&name, b);
        let (gw, report) = recover_mem(s).unwrap();
        assert_eq!(report.last_seq, 60);
        assert_eq!(report.torn.as_ref().map(|t| t.removed), Some(zeros as u64));
        assert_eq!(gw.encode_state(), reference(&msgs, 60).encode_state());
    }
}

// ---------------------------------------------------------------- corruption

#[test]
fn every_single_bit_flip_is_an_error_naming_the_file() {
    let (_, full) = written_log(14, 150, 2_048);
    let names = segments(&full);
    assert!(names.len() >= 3);
    let mut flips = 0u64;
    for name in &names {
        let bytes = full.get(name).unwrap().to_vec();
        for pos in 0..bytes.len() {
            let mut s = full.clone();
            let mut b = bytes.clone();
            b[pos] ^= 1 << (pos % 8);
            s.put(name, b);
            match recover_mem(s) {
                Err(WalError::Corrupt { file, .. }) => assert_eq!(&file, name, "byte {pos}"),
                Err(e) => panic!("{name} byte {pos}: unexpected {e}"),
                Ok((_, r)) => panic!("{name} byte {pos}: recovered {} records", r.last_seq),
            }
            flips += 1;
        }
    }
    eprintln!(
        "bit flips: {flips} over {} segments, every one an error",
        names.len()
    );
}

#[test]
fn missing_or_misnumbered_records_are_errors() {
    let (_, full) = written_log(15, 150, 2_048);
    let names = segments(&full);
    // A missing middle segment.
    let mut s = full.clone();
    s.remove(&names[1]).unwrap();
    assert!(matches!(recover_mem(s), Err(WalError::Corrupt { .. })));
    // A missing first segment.
    let mut s = full.clone();
    s.remove(&names[0]).unwrap();
    assert!(matches!(recover_mem(s), Err(WalError::Corrupt { .. })));
    // Records numbered 1, 2, 4.
    let all = records(&full);
    let mut seg = Vec::new();
    seg.extend_from_slice(b"SNTLWAL3");
    seg.extend_from_slice(&1u64.to_le_bytes());
    for (seq, r) in [(1, all[0]), (2, all[1]), (4, all[2])] {
        seg.extend(encode_record(&Record { seq, ..r }));
    }
    let mut s = MemStorage::new();
    s.put(&segment_name(1), seg);
    assert!(matches!(
        recover_mem(s),
        Err(WalError::Corrupt { offset, .. }) if offset > SEG_HEADER as u64
    ));
    // A request number that is not its session's next.
    let mut seg = Vec::new();
    seg.extend_from_slice(b"SNTLWAL3");
    seg.extend_from_slice(&1u64.to_le_bytes());
    seg.extend(encode_record(&Record {
        client_seq: all[0].client_seq + 1,
        ..all[0]
    }));
    let mut s = MemStorage::new();
    s.put(&segment_name(1), seg);
    assert!(recover_mem(s).is_err());
}

#[test]
fn snapshots_fall_back_and_a_log_shorter_than_the_snapshot_is_an_error() {
    let msgs = workload(16, 400);
    let mut rng = StdRng::seed_from_u64(16);
    let (live, d) = run_logged(
        MemStorage::new(),
        cfg(SyncPolicy::Always, 2_048, 100),
        &msgs,
        &mut rng,
    );
    let full = d.into_storage();
    let mut snaps: Vec<String> = full
        .list()
        .unwrap()
        .into_iter()
        .filter(|n| n.starts_with("snap-"))
        .collect();
    snaps.sort();
    assert_eq!(snaps.len(), 2, "two snapshots are kept: {snaps:?}");
    let seq_of = |n: &str| n[5..25].parse::<u64>().unwrap();
    let want = live.encode_state();

    let (gw, r) = recover_mem(full.clone()).unwrap();
    assert_eq!(r.snapshot, Some(seq_of(&snaps[1])));
    assert_eq!(r.replayed, 400 - seq_of(&snaps[1]));
    assert_eq!(gw.encode_state(), want);

    let corrupt = |s: &mut MemStorage, n: &str| {
        let mut b = s.get(n).unwrap().to_vec();
        let last = b.len() - 1;
        b[last] ^= 0x10;
        s.put(n, b);
    };
    let mut s = full.clone();
    corrupt(&mut s, &snaps[1]);
    let (gw, r) = recover_mem(s).unwrap();
    assert_eq!(r.snapshot, Some(seq_of(&snaps[0])));
    assert_eq!(r.skipped_snapshots.len(), 1);
    assert_eq!(gw.encode_state(), want);

    let mut s = full.clone();
    corrupt(&mut s, &snaps[0]);
    corrupt(&mut s, &snaps[1]);
    // The log behind the older snapshot is gone: without either there is no
    // state, and an empty exchange is not made up.
    let refused = recover_mem(s).map(drop).unwrap_err().to_string();
    assert!(refused.contains("snapshot covers 0"), "{refused}");

    // The segment after the older snapshot is needed with it, and not
    // without.
    let mut s = full.clone();
    let first = segments(&s)[0].clone();
    s.remove(&first).unwrap();
    assert_eq!(recover_mem(s.clone()).unwrap().0.encode_state(), want);
    corrupt(&mut s, &snaps[1]);
    let refused = recover_mem(s).map(drop).unwrap_err().to_string();
    assert!(
        refused.contains(&seq_of(&snaps[0]).to_string()),
        "{refused}"
    );

    // A log that ends before the snapshot: only the first segment is left.
    let mut s = full.clone();
    let segs = segments(&s);
    for n in &segs[1..] {
        s.remove(n).unwrap();
    }
    assert!(matches!(recover_mem(s), Err(WalError::Corrupt { .. })));

    // Neither records nor a snapshot: the segment's number still says that
    // there were some.
    let mut s = full.clone();
    let last = segs.last().unwrap();
    for n in s.list().unwrap() {
        if n != *last {
            s.remove(&n).unwrap();
        }
    }
    s.truncate(last, 16).unwrap();
    assert!(matches!(recover_mem(s), Err(WalError::Corrupt { .. })));

    // Without snapshots nothing is removed.
    let all = cfg(SyncPolicy::Always, 2_048, 0);
    let (_, d) = run_logged(MemStorage::new(), all, &msgs, &mut rng);
    assert_eq!(records(&d.into_storage()).len(), 400);
}

// ---------------------------------------------------------------- truncation and compaction

/// A log of `n` records in terms 1, 2, 3 (a third each), with no-ops at the
/// term changes, in segments of `segment_bytes`.
fn termed_log(seed: u64, n: usize, segment_bytes: u64) -> (Vec<Record>, Wal<MemStorage>) {
    let msgs = workload(seed, n);
    let empty = LogScan {
        segments: Vec::new(),
        next_seq: 1,
        torn: None,
    };
    let mut wal = Wal::open(MemStorage::new(), &empty, SyncPolicy::Never, segment_bytes).unwrap();
    let mut all = Vec::new();
    for (i, (c, s, q)) in msgs.iter().enumerate() {
        let term = 1 + (3 * i / n) as u64;
        let seq = wal.next_seq();
        let rec = if i > 0 && term != all.last().map_or(0, |r: &Record| r.term) {
            Record::noop(seq, term)
        } else {
            Record {
                seq,
                term,
                client: *c,
                client_seq: *s,
                request: Some(*q),
            }
        };
        wal.append_record(&rec).unwrap();
        all.push(rec);
    }
    wal.commit().unwrap();
    (all, wal)
}

fn records_any<S: Storage>(s: &S) -> Vec<Record> {
    let mut out = Vec::new();
    scan_any(s, &mut |r| {
        out.push(r);
        Ok(())
    })
    .unwrap();
    out
}

#[test]
fn truncating_after_every_record_keeps_exactly_the_records_before_and_is_durable() {
    let (all, wal) = termed_log(30, 120, 1_024);
    let full = wal.into_storage();
    assert!(segments(&full).len() >= 4);
    for k in 0..=all.len() as u64 {
        let found = scan(&full, &mut |_| Ok(())).unwrap();
        let mut wal = Wal::open(full.clone(), &found, SyncPolicy::Never, 1_024).unwrap();
        wal.truncate_after(k).unwrap();
        assert_eq!(wal.next_seq(), k + 1);
        assert_eq!(wal.durable_seq(), k);
        let k = k as usize;
        assert_eq!(records(wal.storage()), all[..k], "truncated after {k}");
        // The cut survives a crash that loses everything not synced.
        let crashed = wal.storage().crash(|_, _| 0);
        assert_eq!(records(&crashed), all[..k], "crash after truncating at {k}");
        // Appending continues with the next number.
        let next = Record::noop(k as u64 + 1, 9);
        wal.append_record(&next).unwrap();
        wal.commit().unwrap();
        let mut want = all[..k].to_vec();
        want.push(next);
        assert_eq!(
            records(wal.storage()),
            want,
            "append after truncating at {k}"
        );
    }
}

#[test]
fn compaction_removes_whole_segments_covered_by_a_snapshot_only() {
    let (all, wal) = termed_log(31, 120, 1_024);
    let full = wal.into_storage();
    let firsts: Vec<u64> = segments(&full)
        .iter()
        .map(|n| n[4..24].parse().unwrap())
        .collect();
    for s in 0..=all.len() as u64 {
        let found = scan(&full, &mut |_| Ok(())).unwrap();
        let mut wal = Wal::open(full.clone(), &found, SyncPolicy::Never, 1_024).unwrap();
        wal.remove_through(s).unwrap();
        let left = records_any(wal.storage());
        let first = left[0].seq;
        // Every record after s is kept, and the first segment kept starts
        // at or before s + 1 (the segment holding it).
        assert!(first <= s + 1, "through {s}: first {first}");
        assert_eq!(left[..], all[first as usize - 1..], "through {s}");
        let want_first = firsts
            .iter()
            .copied()
            .filter(|f| *f <= s + 1)
            .max()
            .unwrap_or(1)
            .min(*firsts.last().unwrap());
        assert_eq!(first, want_first, "through {s}");
        assert_eq!(wal.first_seq(), first);
        if first > 1 {
            assert!(scan(wal.storage(), &mut |_| Ok(())).is_err());
        }
    }
}

#[test]
fn a_reset_log_starts_at_the_number_given() {
    let (_, mut wal) = termed_log(32, 60, 1_024);
    wal.reset(500).unwrap();
    assert!(segments(wal.storage()).is_empty());
    assert_eq!(wal.next_seq(), 500);
    assert_eq!(wal.durable_seq(), 499);
    wal.append_record(&Record::noop(500, 7)).unwrap();
    wal.commit().unwrap();
    assert_eq!(segments(wal.storage()), vec![segment_name(500)]);
    assert_eq!(records_any(wal.storage()), vec![Record::noop(500, 7)]);
    let found = scan_any(wal.storage(), &mut |_| Ok(())).unwrap();
    assert_eq!(found.next_seq, 501);
    assert!(scan(wal.storage(), &mut |_| Ok(())).is_err());
}

#[test]
fn only_files_with_a_whole_segment_name_belong_to_the_log() {
    let (msgs, mut s) = written_log(14, 20, 1 << 20);
    for name in [
        "wal-1.log",
        "wal-21.log",
        "wal-+0000000000000000021.log",
        "wal-.log",
    ] {
        s.put(name, b"not a segment".to_vec());
    }
    let (gw, report) = recover_mem(s).unwrap();
    assert_eq!(report.last_seq, 20);
    assert_eq!(gw.encode_state(), reference(&msgs, 20).encode_state());
}

/// A file that ends right after a record's header was cut there; a header
/// that is whole and wrong was damaged.
#[test]
fn a_damaged_header_at_the_very_end_is_an_error() {
    let (_, full) = written_log(15, 20, 1 << 20);
    let name = segments(&full)[0].clone();
    let whole = full.get(&name).unwrap().to_vec();
    let last = records(&full).len() - 1;
    // Where the last record starts: walk the records.
    let mut at = SEG_HEADER;
    for _ in 0..last {
        at += REC_HEADER + u32::from_le_bytes(whole[at..at + 4].try_into().unwrap()) as usize;
    }
    let mut cut = full.clone();
    cut.put(&name, whole[..at + REC_HEADER].to_vec());
    assert_eq!(recover_mem(cut).unwrap().1.last_seq, last as u64);
    let mut damaged = whole[..at + REC_HEADER].to_vec();
    damaged[at + 4] ^= 1;
    let mut s = full.clone();
    s.put(&name, damaged);
    assert!(matches!(recover_mem(s), Err(WalError::Corrupt { .. })));
}

/// Whatever the policy, a full segment is synced before the next one starts,
/// and the log knows that its records are durable.
#[test]
fn a_full_segment_is_known_to_be_durable() {
    let (_, wal) = termed_log(34, 120, 1_024);
    let names = segments(wal.storage());
    assert!(names.len() >= 3);
    let first: u64 = names.last().unwrap()[4..24].parse().unwrap();
    assert_eq!(wal.durable_seq(), first - 1);
    let crashed = wal.storage().crash(|_, _| 0);
    assert_eq!(records(&crashed).len() as u64, first - 1);
}

/// After a cut the log goes on in the segment that was cut.
#[test]
fn a_cut_segment_is_filled_further() {
    let (_, mut wal) = termed_log(35, 120, 1_024);
    let names = segments(wal.storage());
    let start: u64 = names[1][4..24].parse().unwrap();
    wal.truncate_after(start).unwrap();
    wal.append_record(&Record::noop(start + 1, 9)).unwrap();
    wal.commit().unwrap();
    assert_eq!(segments(wal.storage()), names[..2]);
}

#[test]
fn a_record_with_the_wrong_number_is_not_appended() {
    let (all, mut wal) = termed_log(33, 10, 1_024);
    assert!(wal.append_record(&Record::noop(10, 3)).is_err());
    assert!(wal.append_record(&Record::noop(12, 3)).is_err());
    wal.commit().unwrap();
    assert_eq!(records(wal.storage()), all);
}

// ---------------------------------------------------------------- crashes

/// Applies the rest of the requests to a gateway with `apply_logged`.
fn continue_with(gw: &mut Gateway, msgs: &[(u32, u64, Request)]) {
    for &(c, s, r) in msgs {
        gw.apply_logged(c, s, r).unwrap();
    }
}

#[test]
fn seeded_crashes_recover_the_state_of_the_durable_requests() {
    let policies = [
        SyncPolicy::Always,
        SyncPolicy::EveryN(16),
        SyncPolicy::Never,
    ];
    let mut summary = Vec::new();
    for seed in 0..20u64 {
        let msgs = workload(1_000 + seed, 2_000);
        for (p, &policy) in policies.iter().enumerate() {
            let mut rng = StdRng::seed_from_u64(seed * 31 + p as u64);
            let every = rng.random_range(150..400);
            let crash_at = rng.random_range(1..msgs.len());
            let (mut live, d) = run_logged(
                MemStorage::new(),
                cfg(policy, 8_192, every),
                &msgs[..crash_at],
                &mut rng,
            );
            let mem = d.into_storage();
            let images = [
                ("process", mem.crash(|_, u| u)),
                ("durable only", mem.crash(|_, _| 0)),
                ("power", mem.crash(|_, u| rng.random_range(0..=u))),
            ];
            for (kind, image) in images {
                let (mut gw, report) = recover_mem(image).unwrap();
                let m = report.last_seq as usize;
                assert!(m <= crash_at);
                assert_eq!(
                    gw.encode_state(),
                    reference(&msgs, m).encode_state(),
                    "seed {seed} {policy:?} {kind}: recovered {m} of {crash_at}"
                );
                match (kind, policy) {
                    ("process", _) | (_, SyncPolicy::Always) => {
                        assert_eq!(m, crash_at, "seed {seed} {policy:?} {kind}")
                    }
                    (_, SyncPolicy::EveryN(n)) => {
                        assert!(m + (n as usize - 1) >= crash_at, "seed {seed} {kind}: {m}")
                    }
                    _ => {}
                }
                summary.push((policy, kind, crash_at - m));
                // The recovered gateway behaves as the live one from here.
                if kind == "process" {
                    continue_with(&mut gw, &msgs[crash_at..]);
                    continue_with(&mut live, &msgs[crash_at..]);
                    assert_eq!(gw.encode_state(), live.encode_state(), "seed {seed}");
                    assert_eq!(state_hash(&gw), state_hash(&live));
                }
            }
        }
    }
    for policy in policies {
        for kind in ["process", "durable only", "power"] {
            let lost: Vec<usize> = summary
                .iter()
                .filter(|(p, k, _)| *p == policy && *k == kind)
                .map(|t| t.2)
                .collect();
            eprintln!(
                "{policy:?} {kind}: 20 crashes, acknowledged requests lost: max {} total {}",
                lost.iter().max().unwrap_or(&0),
                lost.iter().sum::<usize>()
            );
        }
    }
}

#[test]
fn a_clean_close_recovers_everything_under_every_policy() {
    for policy in [
        SyncPolicy::Always,
        SyncPolicy::EveryN(16),
        SyncPolicy::Never,
    ] {
        let msgs = workload(77, 2_000);
        let mut rng = StdRng::seed_from_u64(77);
        let (live, mut d) = run_logged(MemStorage::new(), cfg(policy, 8_192, 500), &msgs, &mut rng);
        d.wal_mut().sync().unwrap();
        let image = d.into_storage().crash(|_, _| 0);
        let (gw, r) = recover_mem(image).unwrap();
        assert_eq!(r.last_seq, 2_000);
        assert_eq!(gw.encode_state(), live.encode_state(), "{policy:?}");
    }
}

#[test]
fn always_syncs_every_batch_and_every_n_syncs_by_count() {
    let msgs = workload(5, 200);
    let mut rng = StdRng::seed_from_u64(5);
    let (_, d) = run_logged(
        MemStorage::new(),
        cfg(SyncPolicy::Always, 1 << 20, 0),
        &msgs,
        &mut rng,
    );
    let s = d.wal().storage();
    let name = segments(s)[0].clone();
    assert_eq!(s.durable_len(&name), s.get(&name).unwrap().len());
    let (_, d) = run_logged(
        MemStorage::new(),
        cfg(SyncPolicy::Never, 1 << 20, 0),
        &msgs,
        &mut rng,
    );
    assert_eq!(d.wal().storage().syncs(), 0);
    let empty = LogScan {
        segments: Vec::new(),
        next_seq: 1,
        torn: None,
    };
    let mut wal = Wal::open(MemStorage::new(), &empty, SyncPolicy::EveryN(4), 1 << 20).unwrap();
    let mut synced = Vec::new();
    for i in 1..=10u64 {
        wal.append(1, i, Request::Cancel { cl_ord_id: i }).unwrap();
        synced.push(wal.commit().unwrap());
    }
    assert_eq!(
        synced,
        [false, false, false, true, false, false, false, true, false, false]
    );
    assert_eq!(wal.durable_seq(), 8);
}

// ---------------------------------------------------------------- server

const T: Duration = Duration::from_secs(5);

/// Sends a request and waits for its acknowledgement, rejection or cancel
/// acknowledgement; returns every report received meanwhile.
fn send_and_wait(c: &mut Client, r: Request) -> Vec<Report> {
    let id = match r {
        Request::NewOrder { cl_ord_id, .. } | Request::Cancel { cl_ord_id } => cl_ord_id,
        Request::Replace { new_cl_ord_id, .. } => new_cl_ord_id,
        Request::Kill { .. } | Request::Resume { .. } | Request::Confirm { .. } => {
            unreachable!("not sent here")
        }
    };
    c.send(r).unwrap();
    let mut got = Vec::new();
    loop {
        match c.recv(T).unwrap() {
            Some(ServerMsg::App { report, .. }) => {
                got.push(report);
                let done = match report {
                    Report::Ack { cl_ord_id, .. } | Report::Reject { cl_ord_id, .. } => {
                        cl_ord_id == id
                    }
                    Report::CancelAck { cl_ord_id, .. } => {
                        matches!(r, Request::Cancel { .. }) && cl_ord_id == id
                    }
                    Report::Fill { .. } | Report::KillState { .. } | Report::Confirmed { .. } => {
                        false
                    }
                };
                if done {
                    return got;
                }
            }
            Some(other) => panic!("unexpected {other:?}"),
            None => panic!("no report for {r:?}"),
        }
    }
}

fn durable_server(dir: &Path, every: u64) -> sentinel_gateway::server::Server {
    start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        durability: Some(Durability {
            dir: dir.to_path_buf(),
            cfg: cfg(SyncPolicy::Always, 4_096, every),
        }),
        ..ServerConfig::default()
    })
    .unwrap()
}

#[test]
fn a_restarted_server_recovers_and_replays_missed_reports() {
    let dir = TempDir::new("server");
    let srv = durable_server(dir.path(), 50);
    let addr = srv.local_addr();
    assert_eq!(srv.recovery().map(|r| r.last_seq), Some(0));
    // Client 1 rests bids, then drops its connection.
    let mut c1 = Client::connect(addr, 1, 1_000).unwrap();
    for i in 1..=20u64 {
        send_and_wait(
            &mut c1,
            Request::NewOrder {
                cl_ord_id: i,
                side: SIDE_BID,
                price: 100 - (i % 3) as i64,
                quantity: 5,
            },
        );
    }
    c1.disconnect();
    // Clients 2 and 3 trade against them and among themselves.
    let mut rng = StdRng::seed_from_u64(55);
    let mut sent = 20u64;
    for id in [2u32, 3] {
        let mut c = Client::connect(addr, id, 1_000).unwrap();
        for i in 1..=60u64 {
            let r = if rng.random::<f64>() < 0.15 && i > 1 {
                Request::Cancel {
                    cl_ord_id: rng.random_range(1..i),
                }
            } else {
                Request::NewOrder {
                    cl_ord_id: i,
                    side: rng.random_range(0..2),
                    price: rng.random_range(97..=103),
                    quantity: rng.random_range(1..=4),
                }
            };
            send_and_wait(&mut c, r);
            sent += 1;
        }
        c.logout().unwrap();
    }
    // The files as a crash at this moment would leave them: every
    // acknowledged request is in them (policy Always).
    let image = TempDir::new("image");
    copy_dir(dir.path(), image.path());
    let (crashed, _, report) = recover(
        DirStorage::open(image.path()).unwrap(),
        DurableConfig::default(),
        GatewayConfig::default(),
    )
    .unwrap();
    assert_eq!(report.last_seq, sent);
    assert!(report.snapshot.is_some());
    let exchange = srv.shutdown().unwrap();
    assert_eq!(
        book_hash(crashed.exchange().book()),
        book_hash(exchange.book())
    );
    let missed = crashed.session(1).unwrap().1 - c1.last_received();
    assert!(missed > 0, "client 1 missed no report");

    // A new server on the same directory continues: client 1 gets what it
    // missed and its next request number is accepted.
    let srv2 = durable_server(dir.path(), 50);
    assert_eq!(srv2.recovery().map(|r| r.last_seq), Some(sent));
    c1.reconnect_to(srv2.local_addr()).unwrap();
    let mut replayed = 0u64;
    while c1.last_received() < crashed.session(1).unwrap().1 {
        match c1.recv(T).unwrap() {
            Some(ServerMsg::App { .. }) => replayed += 1,
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(replayed, missed);
    let got = send_and_wait(&mut c1, Request::Cancel { cl_ord_id: 1 });
    // Answered (cancelled, or rejected if it was filled): the request number
    // continued; a wrong one would have ended the session.
    assert!(matches!(
        got.last(),
        Some(Report::CancelAck { cl_ord_id: 1, .. } | Report::Reject { cl_ord_id: 1, .. })
    ));
    let after = srv2.shutdown().unwrap();
    let (gw3, _, r3) = recover(
        DirStorage::open(dir.path()).unwrap(),
        DurableConfig::default(),
        GatewayConfig::default(),
    )
    .unwrap();
    assert_eq!(r3.last_seq, sent + 1);
    assert_eq!(book_hash(gw3.exchange().book()), book_hash(after.book()));
    eprintln!(
        "server: {sent} requests, client 1 missed {missed} reports and received them after the restart"
    );
}

#[test]
fn a_log_failure_stops_the_server_before_the_outputs_are_sent() {
    let dir = TempDir::new("fail");
    // The first snapshot (after record 1) cannot be written: a directory
    // stands where its temporary file goes.
    fs::create_dir_all(dir.path().join(format!("{}.tmp", snapshot_name(1)))).unwrap();
    let srv = durable_server(dir.path(), 1);
    let mut c = Client::connect(srv.local_addr(), 1, 1_000).unwrap();
    c.send(Request::NewOrder {
        cl_ord_id: 1,
        side: SIDE_BID,
        price: 100,
        quantity: 1,
    })
    .unwrap();
    // No acknowledgement arrives; the connection is closed or silent.
    let got = c.recv(Duration::from_millis(500));
    assert!(
        !matches!(got, Ok(Some(ServerMsg::App { .. }))),
        "an output was sent: {got:?}"
    );
    assert!(srv.shutdown().is_err());
}
