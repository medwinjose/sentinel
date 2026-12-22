//! Frames between the nodes: replication and consensus messages.

use arbitrary::Arbitrary;
use sentinel_gateway::consensus::Msg;
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::replication::{encode_records, FromReplica, Replica, ToReplica};
use sentinel_gateway::snapshot::{encode_snapshot, state_hash};
use sentinel_gateway::wal::{crc32, Record};

use crate::gateway::{Num, Req};

#[derive(Arbitrary, Debug)]
pub enum Frame {
    /// Any body under any kind, with a right length and checksum.
    Any {
        kind: u8,
        body: Vec<u8>,
    },
    Raw(Vec<u8>),
    /// The records the replica needs next.
    Next(Vec<(u8, Req)>),
    Records(Vec<(Num, u8, Num, Req)>),
    Append {
        term: Num,
        prev: Num,
        prev_term: Num,
        commit: Num,
        records: Vec<(Num, Req)>,
    },
    StateRequest,
    /// The replica's own state again, under any number, with changed bytes.
    Install {
        seq: Num,
        changes: Vec<(u16, u8)>,
    },
}

#[derive(Arbitrary, Debug)]
pub struct Input {
    hash_every: u8,
    frames: Vec<Frame>,
}

fn framed(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut checked = vec![kind];
    checked.extend_from_slice(body);
    let mut f = (checked.len() as u32).to_le_bytes().to_vec();
    f.extend_from_slice(&crc32(&checked).to_le_bytes());
    f.extend(checked);
    f
}

fn decoders(f: &[u8]) {
    if let Ok(m) = ToReplica::decode(f) {
        assert!(m.encode() == f, "{m:?}");
    }
    match FromReplica::decode(f) {
        // Its text is made valid UTF-8, which can change the bytes.
        Ok(m @ FromReplica::Failed { .. }) => {
            assert_eq!(FromReplica::decode(&m.encode()), Ok(m));
        }
        Ok(m) => assert!(m.encode() == f, "{m:?}"),
        Err(_) => {}
    }
    if let Ok((from, m)) = Msg::decode(f) {
        assert!(m.encode(from) == f, "{m:?}");
    }
}

pub fn run(input: Input) {
    let mut r = Replica::new(GatewayConfig::default(), u64::from(input.hash_every));
    for f in input.frames.into_iter().take(64) {
        let bytes = match f {
            Frame::Any { kind, body } => framed(kind % 18, &body),
            Frame::Raw(b) => b,
            Frame::Next(reqs) => {
                let mut numbers = [0, 1, 2].map(|c| r.gateway().session(c).map_or(1, |s| s.0));
                let mut seq = r.last_seq();
                let records: Vec<Record> = reqs
                    .into_iter()
                    .map(|(client, req)| {
                        let c = usize::from(client % 3);
                        seq = seq.wrapping_add(1);
                        numbers[c] = numbers[c].wrapping_add(1);
                        Record {
                            seq,
                            term: 0,
                            client: c as u32,
                            client_seq: numbers[c].wrapping_sub(1),
                            request: Some(req.request()),
                        }
                    })
                    .collect();
                ToReplica::Records(encode_records(&records)).encode()
            }
            Frame::Records(rs) => {
                let records: Vec<Record> = rs
                    .into_iter()
                    .map(|(seq, client, client_seq, req)| Record {
                        seq: seq.get(),
                        term: 0,
                        client: u32::from(client),
                        client_seq: client_seq.get(),
                        request: Some(req.request()),
                    })
                    .collect();
                ToReplica::Records(encode_records(&records)).encode()
            }
            Frame::Append {
                term,
                prev,
                prev_term,
                commit,
                records,
            } => {
                let prev_index = prev.get();
                let entries = records
                    .into_iter()
                    .zip(1u64..)
                    .map(|((term, req), i)| Record {
                        seq: prev_index.wrapping_add(i),
                        term: term.get(),
                        client: 1,
                        client_seq: i,
                        request: Some(req.request()),
                    })
                    .collect();
                Msg::Append {
                    term: term.get(),
                    prev_index,
                    prev_term: prev_term.get(),
                    commit: commit.get(),
                    entries,
                }
                .encode(2)
            }
            Frame::StateRequest => ToReplica::StateRequest.encode(),
            Frame::Install { seq, changes } => {
                let mut state = r.gateway().encode_state();
                for (at, value) in changes {
                    let at = usize::from(at) % state.len();
                    state[at] = value;
                }
                ToReplica::Install(encode_snapshot(seq.get(), &state)).encode()
            }
        };
        decoders(&bytes);
        for m in r.on_frame(&bytes) {
            assert_eq!(FromReplica::decode(&m.encode()), Ok(m.clone()));
            if let FromReplica::Installed { hash, .. } | FromReplica::Hash { hash, .. } = m {
                // A checkpoint inside a frame may be followed by more records.
                if matches!(m, FromReplica::Installed { .. }) {
                    assert_eq!(hash, state_hash(r.gateway()));
                }
            }
        }
    }
}
