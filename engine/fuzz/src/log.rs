//! Recovery from arbitrary log segments and snapshots.

use arbitrary::Arbitrary;
use sentinel_gateway::gateway::{Gateway, GatewayConfig};
use sentinel_gateway::protocol::{Request, SIDE_BID};
use sentinel_gateway::snapshot::{encode_snapshot, recover, snapshot_name, DurableConfig};
use sentinel_gateway::storage::MemStorage;
use sentinel_gateway::wal::{
    crc32, encode_record, scan_any, segment_name, Record, MAX_SEQ, SEG_HEADER,
};

use crate::gateway::{Num, Req};

#[derive(Arbitrary, Debug)]
pub enum Entry {
    /// The record a log would hold next.
    Next {
        client: u8,
        req: Req,
    },
    Noop {
        term: Num,
    },
    /// A record with any numbers and right checksums.
    Any {
        seq: Num,
        term: Num,
        client: u8,
        client_seq: Num,
        req: Req,
    },
    Bytes(Vec<u8>),
}

#[derive(Arbitrary, Debug)]
pub enum Snap {
    /// The state after the records so far, under its own number.
    True,
    /// The same state under another number.
    Numbered(Num),
    /// Any state bytes with a right checksum.
    State(Num, Vec<u8>),
    Bytes(Num, Vec<u8>),
}

#[derive(Arbitrary, Debug)]
pub enum Item {
    Entry(Entry),
    /// A new segment, named as the log would name it.
    Segment,
    SegmentAt {
        first: Num,
        header_ok: bool,
    },
    Snapshot(Snap),
}

#[derive(Arbitrary, Debug)]
pub struct Input {
    /// The number the log starts at, if not 1.
    first: Option<Num>,
    items: Vec<Item>,
    /// Bytes changed afterwards: file, place, value.
    changes: Vec<(u8, u16, u8)>,
    /// Bytes cut off the last file.
    cut: u8,
}

fn header(first: u64) -> Vec<u8> {
    let mut h = b"SNTLWAL3".to_vec();
    h.extend_from_slice(&first.to_le_bytes());
    assert_eq!(h.len(), SEG_HEADER);
    h
}

pub fn run(input: Input) {
    let cfg = GatewayConfig::default();
    let first = input.first.map_or(1, Num::get);
    let mut files: Vec<(String, Vec<u8>)> = vec![(segment_name(first), header(first))];
    let mut next = first;
    // The gateway an honest log of these records describes.
    let mut gw = Gateway::new(cfg, Default::default());
    for item in input.items.into_iter().take(64) {
        match item {
            Item::Entry(e) => {
                let bytes = match e {
                    Entry::Next { client, req } => {
                        let client = u32::from(client % 3);
                        let client_seq = gw.session(client).map_or(1, |s| s.0);
                        let request = req.request();
                        let _ = gw.apply_logged(client, client_seq, request);
                        let rec = Record {
                            seq: next,
                            term: 0,
                            client,
                            client_seq,
                            request: Some(request),
                        };
                        next = next.wrapping_add(1);
                        encode_record(&rec)
                    }
                    Entry::Noop { term } => {
                        next = next.wrapping_add(1);
                        encode_record(&Record::noop(next.wrapping_sub(1), term.get()))
                    }
                    Entry::Any {
                        seq,
                        term,
                        client,
                        client_seq,
                        req,
                    } => encode_record(&Record {
                        seq: seq.get(),
                        term: term.get(),
                        client: u32::from(client),
                        client_seq: client_seq.get(),
                        request: Some(req.request()),
                    }),
                    Entry::Bytes(b) => b,
                };
                if let Some((_, f)) = files.iter_mut().rev().find(|(n, _)| n.starts_with("wal-")) {
                    f.extend(bytes);
                }
            }
            Item::Segment => files.push((segment_name(next), header(next))),
            Item::SegmentAt { first, header_ok } => {
                let n = first.get();
                files.push((segment_name(n), header(if header_ok { n } else { n ^ 1 })));
            }
            Item::Snapshot(s) => {
                let last = next.wrapping_sub(1);
                files.push(match s {
                    Snap::True => (
                        snapshot_name(last),
                        encode_snapshot(last, &gw.encode_state()),
                    ),
                    Snap::Numbered(n) => (
                        snapshot_name(n.get()),
                        encode_snapshot(n.get(), &gw.encode_state()),
                    ),
                    Snap::State(n, b) => (snapshot_name(n.get()), encode_snapshot(n.get(), &b)),
                    Snap::Bytes(n, b) => (snapshot_name(n.get()), b),
                });
            }
        }
    }
    let count = files.len();
    for (file, at, value) in input.changes.into_iter().take(8) {
        let f = &mut files[usize::from(file) % count].1;
        if !f.is_empty() {
            let at = usize::from(at) % f.len();
            f[at] = value;
        }
    }
    if let Some((_, f)) = files.last_mut() {
        f.truncate(f.len().saturating_sub(usize::from(input.cut)));
    }
    let mut storage = MemStorage::new();
    for (name, bytes) in files {
        storage.put(&name, bytes);
    }

    let _ = crc32(&[]);
    let mut seen = Vec::new();
    if let Ok(scan) = scan_any(&storage, &mut |r| {
        seen.push(r.seq);
        Ok(())
    }) {
        assert!(
            seen.windows(2).all(|w| w[0].checked_add(1) == Some(w[1])),
            "a gap accepted"
        );
        assert!(seen
            .last()
            .is_none_or(|l| l.checked_add(1) == Some(scan.next_seq)));
    }

    let durable = DurableConfig {
        snapshot_every: 0,
        segment_bytes: 512,
        ..DurableConfig::default()
    };
    let Ok((mut gw, mut log, report)) = recover(storage, durable, cfg) else {
        return;
    };
    // What was recovered takes a new request, and a second recovery finds it.
    gw.record_applied();
    let client_seq = gw.session(1).map_or(1, |s| s.0);
    if report.last_seq == MAX_SEQ || client_seq == u64::MAX {
        return;
    }
    let request = Request::NewOrder {
        cl_ord_id: 1 << 50,
        side: SIDE_BID,
        price: 3,
        quantity: 2,
    };
    gw.apply_logged(1, client_seq, request)
        .expect("the number its session expects");
    let records = log.log_applied(&mut gw).expect("storage in memory");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].seq, report.last_seq + 1);
    let state = gw.encode_state();
    let (again, _, second) = recover(log.into_storage(), durable, cfg).expect("its own files");
    assert_eq!(second.last_seq, report.last_seq + 1);
    assert!(second.torn.is_none(), "a torn tail left behind");
    assert!(
        again.encode_state() == state,
        "another state after a restart"
    );
}
