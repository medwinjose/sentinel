//! Replication of the matching state: the sequencer's write-ahead log is
//! shipped to replicas, each a single-threaded copy of the gateway state,
//! which apply its records in order and report a hash of their state at
//! fixed checkpoints. A monitor beside the sequencer compares the hashes; a
//! replica whose hash differs from a strict majority's is flagged with the
//! evidence, taken out of the vote and rebuilt from the state of a replica
//! that agreed plus the log after it.
//!
//! The types here do no I/O. [`Replica`] turns received frames into
//! reports; [`Monitor`] turns reports into actions and events; [`Cluster`]
//! drives a sequencer, a monitor and one [`ReplicaLink`] per replica, which
//! may run the replica inline, on a thread behind channels, or behind a
//! loopback TCP connection (`replication_net`).
//!
//! Frames: payload length (u32, little-endian, counting the kind byte and
//! the body), CRC-32 of kind and body (u32), kind (u8), body. A frame that
//! does not check out is never applied: the replica asks for the records
//! again from its next sequence number.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;

use crate::gateway::{Gateway, GatewayConfig};
use crate::protocol::Request;
use crate::snapshot::{
    decode_snapshot_bytes, encode_snapshot, state_bytes_hash, state_hash, Durable,
};
use crate::storage::Storage;
use crate::wal::{corrupt, crc32, decode_record, encode_record, scan_any, Record, WalError};

pub const FRAME_HEADER: usize = 9;
/// Largest frame body accepted (a state transfer carries the whole state).
pub const MAX_BODY: usize = 1 << 30;
/// Records per frame when the log is resent.
pub const RESEND_CHUNK: usize = 4096;

const K_RECORDS: u8 = 1;
const K_INSTALL: u8 = 2;
const K_STATE_REQUEST: u8 = 3;
const K_HASH: u8 = 11;
const K_NEED: u8 = 12;
const K_STATE: u8 = 13;
const K_FAILED: u8 = 14;
const K_INSTALLED: u8 = 15;

/// What the sequencer side sends a replica.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToReplica {
    /// Consecutive log records, each as [`encode_record`] writes it.
    Records(Vec<u8>),
    /// Replace the state with this snapshot ([`encode_snapshot`]).
    Install(Vec<u8>),
    /// Send the state after the last applied record.
    StateRequest,
}

/// What a replica reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FromReplica {
    /// The state hash after record `seq` (a checkpoint).
    Hash { seq: u64, hash: u64 },
    /// Records from `from` on are needed: a gap, or a frame that did not
    /// check out.
    Need { from: u64 },
    /// The state after the last applied record, as a snapshot file.
    State(Vec<u8>),
    /// Record `seq` could not be applied; the replica stops applying.
    Failed { seq: u64, what: String },
    /// A state was installed; it covers the log up to `seq` and hashes to
    /// `hash`. Reports sent before this one describe the replaced state.
    Installed { seq: u64, hash: u64 },
}

pub(crate) fn frame(kind: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER + body.len());
    out.extend_from_slice(&((1 + body.len()) as u32).to_le_bytes());
    let mut crc_in = Vec::with_capacity(1 + body.len());
    crc_in.push(kind);
    crc_in.extend_from_slice(body);
    out.extend_from_slice(&crc32(&crc_in).to_le_bytes());
    out.extend_from_slice(&crc_in);
    out
}

/// Checks a whole frame and returns its kind and body.
pub(crate) fn unframe(bytes: &[u8]) -> Result<(u8, &[u8]), &'static str> {
    if bytes.len() < FRAME_HEADER {
        return Err("frame shorter than its header");
    }
    let len = read_u32(bytes, 0) as usize;
    if len == 0 || len - 1 > MAX_BODY || bytes.len() != 8 + len {
        return Err("frame length mismatch");
    }
    if crc32(&bytes[8..]) != read_u32(bytes, 4) {
        return Err("frame checksum mismatch");
    }
    Ok((bytes[8], &bytes[9..]))
}

/// Length of the whole frame at the start of a byte stream, once its header
/// is there (for stream transports).
pub fn frame_len(stream: &[u8]) -> Option<usize> {
    (stream.len() >= 4).then(|| 8 + read_u32(stream, 0) as usize)
}

fn read_u32(b: &[u8], at: usize) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[at..at + 4]);
    u32::from_le_bytes(a)
}

fn read_u64(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

impl ToReplica {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            ToReplica::Records(r) => frame(K_RECORDS, r),
            ToReplica::Install(s) => frame(K_INSTALL, s),
            ToReplica::StateRequest => frame(K_STATE_REQUEST, &[]),
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        match unframe(bytes)? {
            (K_RECORDS, b) => Ok(ToReplica::Records(b.to_vec())),
            (K_INSTALL, b) => Ok(ToReplica::Install(b.to_vec())),
            (K_STATE_REQUEST, []) => Ok(ToReplica::StateRequest),
            _ => Err("unknown frame kind"),
        }
    }
}

impl FromReplica {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            FromReplica::Hash { seq, hash } => {
                let mut b = seq.to_le_bytes().to_vec();
                b.extend_from_slice(&hash.to_le_bytes());
                frame(K_HASH, &b)
            }
            FromReplica::Need { from } => frame(K_NEED, &from.to_le_bytes()),
            FromReplica::State(s) => frame(K_STATE, s),
            FromReplica::Failed { seq, what } => {
                let mut b = seq.to_le_bytes().to_vec();
                b.extend_from_slice(what.as_bytes());
                frame(K_FAILED, &b)
            }
            FromReplica::Installed { seq, hash } => {
                let mut b = seq.to_le_bytes().to_vec();
                b.extend_from_slice(&hash.to_le_bytes());
                frame(K_INSTALLED, &b)
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, &'static str> {
        match unframe(bytes)? {
            (K_HASH, b) if b.len() == 16 => Ok(FromReplica::Hash {
                seq: read_u64(b, 0),
                hash: read_u64(b, 8),
            }),
            (K_NEED, b) if b.len() == 8 => Ok(FromReplica::Need {
                from: read_u64(b, 0),
            }),
            (K_STATE, b) => Ok(FromReplica::State(b.to_vec())),
            (K_FAILED, b) if b.len() >= 8 => Ok(FromReplica::Failed {
                seq: read_u64(b, 0),
                what: String::from_utf8_lossy(&b[8..]).into_owned(),
            }),
            (K_INSTALLED, b) if b.len() == 16 => Ok(FromReplica::Installed {
                seq: read_u64(b, 0),
                hash: read_u64(b, 8),
            }),
            _ => Err("unknown or malformed frame"),
        }
    }
}

/// Encodes records for a [`ToReplica::Records`] frame.
pub fn encode_records(records: &[Record]) -> Vec<u8> {
    records.iter().flat_map(encode_record).collect()
}

/// A fault a replica can be given, for tests and measurements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// Applies record `at` changed: a new order or replace with one more
    /// lot, a cancel of another order id, a confirmation of one report less.
    Misapply { at: u64 },
}

fn misapplied(request: Request) -> Request {
    match request {
        Request::NewOrder {
            cl_ord_id,
            side,
            price,
            quantity,
        } => Request::NewOrder {
            cl_ord_id,
            side,
            price,
            quantity: quantity.saturating_add(1),
        },
        Request::Cancel { cl_ord_id } => Request::Cancel {
            cl_ord_id: cl_ord_id.wrapping_add(1),
        },
        Request::Replace {
            cl_ord_id,
            new_cl_ord_id,
            price,
            quantity,
        } => Request::Replace {
            cl_ord_id,
            new_cl_ord_id,
            price,
            quantity: quantity.saturating_add(1),
        },
        Request::Confirm { through } => Request::Confirm {
            through: through.saturating_sub(1),
        },
        other @ (Request::Kill { .. } | Request::Resume { .. }) => other,
    }
}

/// One copy of the gateway state, fed by log records.
pub struct Replica {
    gw: Gateway,
    cfg: GatewayConfig,
    /// Sequence number of the last applied record (0: none).
    last: u64,
    hash_every: u64,
    fault: Option<Fault>,
    /// The `from` of the last `Need` sent, so a gap is asked for once until
    /// the replica moves on.
    asked: Option<u64>,
    /// Set after a record could not be applied; nothing more is applied
    /// until a state is installed.
    failed: bool,
}

impl Replica {
    /// An empty replica (no record applied) that reports its state hash
    /// after every record whose sequence number is a multiple of
    /// `hash_every`.
    pub fn new(cfg: GatewayConfig, hash_every: u64) -> Self {
        Self {
            gw: Gateway::new(cfg, Default::default()),
            cfg,
            last: 0,
            hash_every: hash_every.max(1),
            fault: None,
            asked: None,
            failed: false,
        }
    }

    pub fn with_fault(mut self, fault: Fault) -> Self {
        self.fault = Some(fault);
        self
    }

    /// Sequence number of the last applied record.
    pub fn last_seq(&self) -> u64 {
        self.last
    }

    pub fn state_hash(&self) -> u64 {
        state_hash(&self.gw)
    }

    pub fn gateway(&self) -> &Gateway {
        &self.gw
    }

    /// Handles one received frame; returns the reports to send.
    pub fn on_frame(&mut self, bytes: &[u8]) -> Vec<FromReplica> {
        match ToReplica::decode(bytes) {
            Ok(msg) => self.on_message(msg),
            Err(_) => self.need_again(),
        }
    }

    /// Asks for the records after the last applied one even if it asked
    /// before: the damaged frame may have been the answer to that request.
    fn need_again(&mut self) -> Vec<FromReplica> {
        self.asked = None;
        self.need()
    }

    /// Asks for the records after the last applied one, once until the
    /// replica moves on (frames that only show the gap do not ask again).
    fn need(&mut self) -> Vec<FromReplica> {
        let from = self.last + 1;
        if self.failed || self.asked == Some(from) {
            return Vec::new();
        }
        self.asked = Some(from);
        vec![FromReplica::Need { from }]
    }

    pub fn on_message(&mut self, msg: ToReplica) -> Vec<FromReplica> {
        match msg {
            ToReplica::Records(bytes) => self.on_records(&bytes),
            ToReplica::Install(bytes) => {
                let decoded = decode_snapshot_bytes(&bytes)
                    .and_then(|(seq, state)| Ok((seq, Gateway::decode_state(self.cfg, state)?)));
                match decoded {
                    Ok((seq, gw)) => {
                        self.gw = gw;
                        self.last = seq;
                        self.asked = None;
                        self.failed = false;
                        vec![FromReplica::Installed {
                            seq,
                            hash: state_hash(&self.gw),
                        }]
                    }
                    Err(why) => vec![FromReplica::Failed {
                        seq: self.last,
                        what: format!("state not installed: {why}"),
                    }],
                }
            }
            ToReplica::StateRequest => vec![FromReplica::State(encode_snapshot(
                self.last,
                &self.gw.encode_state(),
            ))],
        }
    }

    fn on_records(&mut self, bytes: &[u8]) -> Vec<FromReplica> {
        let mut out = Vec::new();
        if self.failed {
            return out;
        }
        let mut at = 0;
        while at < bytes.len() {
            let Ok((rec, used)) = decode_record(&bytes[at..]) else {
                out.extend(self.need_again());
                return out;
            };
            at += used;
            if rec.seq <= self.last {
                continue;
            }
            if rec.seq != self.last + 1 {
                out.extend(self.need());
                return out;
            }
            let request = match self.fault {
                Some(Fault::Misapply { at }) if at == rec.seq => rec.request.map(misapplied),
                _ => rec.request,
            };
            let applied = match request {
                Some(request) => self.gw.apply_logged(rec.client, rec.client_seq, request),
                None => Ok(()),
            };
            if let Err(why) = applied {
                self.failed = true;
                out.push(FromReplica::Failed {
                    seq: rec.seq,
                    what: why.to_string(),
                });
                return out;
            }
            // Market data is published by the sequencer only.
            let _ = self.gw.exchange_mut().take_market_data();
            self.last = rec.seq;
            self.asked = None;
            if self.last.is_multiple_of(self.hash_every) {
                out.push(FromReplica::Hash {
                    seq: self.last,
                    hash: state_hash(&self.gw),
                });
            }
        }
        out
    }
}

/// A replica's standing in the monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Votes at checkpoints.
    Live,
    /// Flagged or restarted; votes again once its hash matches an agreed one.
    Rebuilding,
    /// Unreachable.
    Down,
}

/// How a restarted (empty) replica is brought up to date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejoin {
    /// The state of a replica that agreed, then the log after it.
    StateTransfer,
    /// The whole log from the first record.
    Replay,
}

/// What the monitor asks the sequencer side to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Send(u32, ToReplica),
    /// Send the log's records from `from` to the end.
    SendLog {
        to: u32,
        from: u64,
    },
}

/// What the monitor found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A strict majority of the voting replicas reported `hash` at `seq`.
    Agreed {
        seq: u64,
        hash: u64,
        voters: usize,
    },
    /// The evidence against a replica: its hash and the majority's.
    Flagged {
        replica: u32,
        seq: u64,
        hash: u64,
        majority: u64,
    },
    /// No hash held a strict majority; nobody is flagged or rebuilt.
    NoMajority {
        seq: u64,
        hashes: Vec<(u32, u64)>,
    },
    Failed {
        replica: u32,
        seq: u64,
        what: String,
    },
    /// A rebuilt replica matched an agreed hash and votes again.
    Rebuilt {
        replica: u32,
        seq: u64,
    },
    Down {
        replica: u32,
    },
    /// No live replica can give its state to `replica`.
    NoSource {
        replica: u32,
    },
}

/// Compares the replicas' hashes at checkpoints.
#[derive(Default)]
pub struct Monitor {
    status: BTreeMap<u32, Status>,
    /// Checkpoint → replica → hash, until the checkpoint is decided.
    reports: BTreeMap<u64, BTreeMap<u32, u64>>,
    /// Decided checkpoints and their agreed hash (none: no majority).
    decided: BTreeMap<u64, Option<u64>>,
    /// Who agreed at the last decided checkpoint with a majority.
    agreed_last: BTreeSet<u32>,
    /// Rebuilds waiting for a source's state: source → targets.
    waiting: BTreeMap<u32, Vec<u32>>,
    /// Rebuilding replicas restarted empty for a replay: their hash reports
    /// describe the replayed state and are judged.
    fresh: BTreeSet<u32>,
    /// State sent to a rebuilding replica and not yet confirmed: its
    /// sequence number, hash and bytes (resent if the replica asks for
    /// records before confirming: the install frame was damaged).
    sent_state: BTreeMap<u32, (u64, u64, Vec<u8>)>,
    /// The last checkpoint each replica reported a hash for.
    last_report: BTreeMap<u32, u64>,
    /// The checkpoint after which a replica votes (0: from the start).
    votes_after: BTreeMap<u32, u64>,
}

impl Monitor {
    pub fn new(replicas: impl IntoIterator<Item = u32>) -> Self {
        let mut m = Self::default();
        for r in replicas {
            m.status.insert(r, Status::Live);
        }
        m
    }

    pub fn status(&self, replica: u32) -> Option<Status> {
        self.status.get(&replica).copied()
    }

    pub fn statuses(&self) -> &BTreeMap<u32, Status> {
        &self.status
    }

    /// The last checkpoint a replica reported a hash for.
    pub fn reported(&self, replica: u32) -> Option<u64> {
        self.last_report.get(&replica).copied()
    }

    /// The agreed hash of a decided checkpoint.
    pub fn agreed(&self, seq: u64) -> Option<u64> {
        self.decided.get(&seq).copied().flatten()
    }

    fn live(&self) -> Vec<u32> {
        self.status
            .iter()
            .filter(|(_, s)| **s == Status::Live)
            .map(|(r, _)| *r)
            .collect()
    }

    /// The live replicas that vote at checkpoint `seq`.
    fn voters(&self, seq: u64) -> Vec<u32> {
        self.live()
            .into_iter()
            .filter(|r| self.votes_after.get(r).copied().unwrap_or(0) < seq)
            .collect()
    }

    pub fn on_report(&mut self, replica: u32, report: FromReplica) -> (Vec<Action>, Vec<Event>) {
        let mut actions = Vec::new();
        let mut events = Vec::new();
        match self.status.get(&replica).copied() {
            None | Some(Status::Down) => return (actions, events),
            _ => {}
        }
        match report {
            FromReplica::Hash { .. }
                if self.status.get(&replica) == Some(&Status::Rebuilding)
                    && !self.fresh.contains(&replica) => {}
            FromReplica::Installed { seq, hash } => {
                if self.status.get(&replica) == Some(&Status::Rebuilding) {
                    let sent = self.sent_state.get(&replica).map(|(s, h, _)| (*s, *h));
                    if sent == Some((seq, hash)) {
                        // As trusted as the replica it was copied from; the
                        // log after it is checked at the next checkpoint.
                        self.sent_state.remove(&replica);
                        self.status.insert(replica, Status::Live);
                        self.votes_after.insert(replica, seq);
                        events.push(Event::Rebuilt { replica, seq });
                    } else {
                        events.push(Event::Failed {
                            replica,
                            seq,
                            what: "installed state differs from the state sent".into(),
                        });
                        self.rebuild(replica, &mut actions, &mut events);
                    }
                }
            }
            FromReplica::Hash { seq, hash } => {
                self.last_report.insert(replica, seq);
                if let Some(decided) = self.decided.get(&seq).copied() {
                    // A late hash (a rebuilt replica catching up).
                    self.judge_late(replica, seq, hash, decided, &mut actions, &mut events);
                } else {
                    self.reports.entry(seq).or_default().insert(replica, hash);
                    self.decide_ready(&mut actions, &mut events);
                }
            }
            // A replica waiting for a state gets the state and the log after
            // it; the records before it are not sent.
            FromReplica::Need { .. }
                if self
                    .waiting
                    .values()
                    .any(|targets| targets.contains(&replica)) => {}
            FromReplica::Need { from } => match self.sent_state.get(&replica) {
                Some((seq, _, bytes)) => {
                    actions.push(Action::Send(replica, ToReplica::Install(bytes.clone())));
                    actions.push(Action::SendLog {
                        to: replica,
                        from: seq + 1,
                    });
                }
                None => actions.push(Action::SendLog { to: replica, from }),
            },
            FromReplica::State(bytes) => {
                let targets = self.waiting.remove(&replica).unwrap_or_default();
                match decode_snapshot_bytes(&bytes) {
                    Ok((seq, state)) => {
                        let hash = state_bytes_hash(state);
                        for target in targets {
                            if self.status.get(&target) == Some(&Status::Rebuilding) {
                                self.sent_state.insert(target, (seq, hash, bytes.clone()));
                                actions
                                    .push(Action::Send(target, ToReplica::Install(bytes.clone())));
                                actions.push(Action::SendLog {
                                    to: target,
                                    from: seq + 1,
                                });
                            }
                        }
                    }
                    Err(_) => {
                        for target in targets {
                            self.rebuild(target, &mut actions, &mut events);
                        }
                    }
                }
            }
            FromReplica::Failed { seq, what } => {
                events.push(Event::Failed { replica, seq, what });
                self.rebuild(replica, &mut actions, &mut events);
            }
        }
        (actions, events)
    }

    /// A replica became unreachable: it leaves the vote, and checkpoints
    /// that waited only for it are decided.
    pub fn on_down(&mut self, replica: u32) -> (Vec<Action>, Vec<Event>) {
        let mut actions = Vec::new();
        let mut events = Vec::new();
        if let Some(status) = self.status.get_mut(&replica) {
            *status = Status::Down;
            for r in self.reports.values_mut() {
                r.remove(&replica);
            }
            for targets in self.waiting.values_mut() {
                targets.retain(|t| *t != replica);
            }
            // Rebuilds that waited for its state need another source.
            let orphans = self.waiting.remove(&replica).unwrap_or_default();
            events.push(Event::Down { replica });
            for t in orphans {
                self.rebuild(t, &mut actions, &mut events);
            }
            self.decide_ready(&mut actions, &mut events);
        }
        (actions, events)
    }

    /// A restarted, empty replica joins again.
    pub fn on_up(&mut self, replica: u32, how: Rejoin) -> (Vec<Action>, Vec<Event>) {
        let mut actions = Vec::new();
        let mut events = Vec::new();
        match how {
            Rejoin::StateTransfer => self.rebuild(replica, &mut actions, &mut events),
            Rejoin::Replay => {
                self.status.insert(replica, Status::Rebuilding);
                self.fresh.insert(replica);
                actions.push(Action::SendLog {
                    to: replica,
                    from: 1,
                });
            }
        }
        (actions, events)
    }

    /// Takes `replica` out of the vote and asks a replica that agreed at the
    /// last decided checkpoint (or, before any, any other live replica) for
    /// its state.
    fn rebuild(&mut self, replica: u32, actions: &mut Vec<Action>, events: &mut Vec<Event>) {
        self.status.insert(replica, Status::Rebuilding);
        self.fresh.remove(&replica);
        self.sent_state.remove(&replica);
        for r in self.reports.values_mut() {
            r.remove(&replica);
        }
        let live = self.live();
        let source = live
            .iter()
            .find(|r| self.agreed_last.contains(r))
            .or_else(|| live.first())
            .copied();
        match source {
            Some(s) => {
                let targets = self.waiting.entry(s).or_default();
                if targets.is_empty() {
                    actions.push(Action::Send(s, ToReplica::StateRequest));
                }
                if !targets.contains(&replica) {
                    targets.push(replica);
                }
            }
            None => events.push(Event::NoSource { replica }),
        }
    }

    fn judge_late(
        &mut self,
        replica: u32,
        seq: u64,
        hash: u64,
        decided: Option<u64>,
        actions: &mut Vec<Action>,
        events: &mut Vec<Event>,
    ) {
        let (Some(agreed), Some(Status::Rebuilding)) =
            (decided, self.status.get(&replica).copied())
        else {
            return;
        };
        let newest = self.decided.keys().next_back().copied().unwrap_or(0);
        if hash == agreed {
            // A replay is checked at every decided checkpoint and votes
            // again once it has reached the newest.
            if seq >= newest {
                self.status.insert(replica, Status::Live);
                self.fresh.remove(&replica);
                self.votes_after.insert(replica, seq);
                events.push(Event::Rebuilt { replica, seq });
            }
        } else {
            events.push(Event::Flagged {
                replica,
                seq,
                hash,
                majority: agreed,
            });
            self.rebuild(replica, actions, events);
        }
    }

    /// Decides, in order, every checkpoint all live replicas have reported.
    fn decide_ready(&mut self, actions: &mut Vec<Action>, events: &mut Vec<Event>) {
        loop {
            let ready = self.reports.iter().find_map(|(seq, r)| {
                let voters = self.voters(*seq);
                (!voters.is_empty() && voters.iter().all(|v| r.contains_key(v)))
                    .then_some((*seq, voters))
            });
            let Some((seq, voters)) = ready else { return };
            let reported = self.reports.remove(&seq).unwrap_or_default();
            self.decide(seq, &voters, &reported, actions, events);
        }
    }

    fn decide(
        &mut self,
        seq: u64,
        live: &[u32],
        reported: &BTreeMap<u32, u64>,
        actions: &mut Vec<Action>,
        events: &mut Vec<Event>,
    ) {
        let mut counts: BTreeMap<u64, usize> = BTreeMap::new();
        for r in live {
            if let Some(h) = reported.get(r) {
                *counts.entry(*h).or_default() += 1;
            }
        }
        let majority = counts
            .iter()
            .find(|(_, n)| 2 * **n > live.len())
            .map(|(h, _)| *h);
        let Some(agreed) = majority else {
            self.decided.insert(seq, None);
            events.push(Event::NoMajority {
                seq,
                hashes: live
                    .iter()
                    .filter_map(|r| reported.get(r).map(|h| (*r, *h)))
                    .collect(),
            });
            return;
        };
        self.decided.insert(seq, Some(agreed));
        self.agreed_last = live
            .iter()
            .filter(|r| reported.get(r) == Some(&agreed))
            .copied()
            .collect();
        events.push(Event::Agreed {
            seq,
            hash: agreed,
            voters: live.len(),
        });
        // Rebuilding replicas that reported this checkpoint are judged too.
        for (r, h) in reported {
            if self.status.get(r) == Some(&Status::Rebuilding) {
                self.judge_late(*r, seq, *h, Some(agreed), actions, events);
            }
        }
        for r in live {
            if let Some(h) = reported.get(r) {
                if *h != agreed {
                    events.push(Event::Flagged {
                        replica: *r,
                        seq,
                        hash: *h,
                        majority: agreed,
                    });
                    self.rebuild(*r, actions, events);
                }
            }
        }
    }
}

/// The sequencer: the gateway with its write-ahead log. Requests are
/// applied in the order given; the records of a batch are handed out only
/// after the log has committed them.
pub struct Sequencer<S: Storage> {
    gw: Gateway,
    durable: Durable<S>,
}

impl<S: Storage> Sequencer<S> {
    pub fn new(mut gw: Gateway, durable: Durable<S>) -> Self {
        gw.record_applied();
        Self { gw, durable }
    }

    /// Applies a batch of requests and logs them; returns the records once
    /// the log has committed them.
    pub fn apply_batch(&mut self, batch: &[(u32, u64, Request)]) -> io::Result<Vec<Record>> {
        for (client, client_seq, request) in batch {
            // A request out of order for its session is a client error: it
            // is not applied and not logged.
            let _ = self.gw.apply_logged(*client, *client_seq, *request);
        }
        let _ = self.gw.exchange_mut().take_market_data();
        self.durable.log_applied(&mut self.gw)
    }

    pub fn gateway(&self) -> &Gateway {
        &self.gw
    }

    /// Sequence number of the last record logged.
    pub fn last_seq(&self) -> u64 {
        self.durable.wal().next_seq() - 1
    }

    /// The log's records from `from` on, in frames of at most
    /// [`RESEND_CHUNK`] records; an error if some of them are no longer in
    /// the log.
    pub fn log_from(&self, from: u64) -> Result<Vec<Vec<u8>>, WalError> {
        let first = self.durable.wal().first_seq();
        if from < first {
            let what = format!("records before {first} are in a snapshot, {from} was asked for");
            return Err(corrupt("log", 0, what));
        }
        let mut frames = Vec::new();
        let mut chunk = Vec::new();
        let mut count = 0;
        scan_any(self.durable.wal().storage(), &mut |rec| {
            if rec.seq >= from {
                chunk.extend(encode_record(&rec));
                count += 1;
                if count == RESEND_CHUNK {
                    frames.push(std::mem::take(&mut chunk));
                    count = 0;
                }
            }
            Ok(())
        })?;
        if !chunk.is_empty() {
            frames.push(chunk);
        }
        Ok(frames)
    }
}

/// The sequencer side's connection to one replica: whole frames out, whole
/// frames in, never blocking on receive.
pub trait ReplicaLink {
    fn send(&mut self, frame: Vec<u8>) -> io::Result<()>;
    fn try_recv(&mut self) -> io::Result<Option<Vec<u8>>>;
}

/// A replica run on the caller's thread: a frame is handled when sent.
pub struct InlineLink {
    pub replica: Replica,
    inbox: VecDeque<Vec<u8>>,
}

impl InlineLink {
    pub fn new(replica: Replica) -> Self {
        Self {
            replica,
            inbox: VecDeque::new(),
        }
    }
}

impl ReplicaLink for InlineLink {
    fn send(&mut self, frame: Vec<u8>) -> io::Result<()> {
        for r in self.replica.on_frame(&frame) {
            self.inbox.push_back(r.encode());
        }
        Ok(())
    }

    fn try_recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.inbox.pop_front())
    }
}

/// Wraps a link and changes outgoing frames, for fault injection: `corrupt`
/// gets the number of the frame (from 0) and its bytes.
pub struct CorruptingLink<L, F> {
    pub inner: L,
    sent: u64,
    corrupt: F,
}

impl<L: ReplicaLink, F: FnMut(u64, &mut Vec<u8>)> CorruptingLink<L, F> {
    pub fn new(inner: L, corrupt: F) -> Self {
        Self {
            inner,
            sent: 0,
            corrupt,
        }
    }
}

impl<L: ReplicaLink, F: FnMut(u64, &mut Vec<u8>)> ReplicaLink for CorruptingLink<L, F> {
    fn send(&mut self, mut frame: Vec<u8>) -> io::Result<()> {
        (self.corrupt)(self.sent, &mut frame);
        self.sent += 1;
        self.inner.send(frame)
    }

    fn try_recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        self.inner.try_recv()
    }
}

/// Where a replica's missing records come from.
pub trait Source {
    /// The records from `from` on, encoded, in frames of a bounded size; an
    /// error if they are not all there.
    fn log_from(&self, from: u64) -> Result<Vec<Vec<u8>>, WalError>;
}

impl<S: Storage> Source for Sequencer<S> {
    fn log_from(&self, from: u64) -> Result<Vec<Vec<u8>>, WalError> {
        Sequencer::log_from(self, from)
    }
}

/// A log followed from elsewhere, kept in memory. Its first record has
/// number 1.
#[derive(Default)]
pub struct Followed(pub Vec<Record>);

impl Source for Followed {
    fn log_from(&self, from: u64) -> Result<Vec<Vec<u8>>, WalError> {
        let skip = self.0.len().min(from.saturating_sub(1) as usize);
        let rest = self.0[skip..].chunks(RESEND_CHUNK);
        Ok(rest.map(encode_records).collect())
    }
}

/// A sequencer, its monitor and the links to its replicas.
pub type Cluster<S> = ReplicaSet<Sequencer<S>>;

/// A source of records, a monitor and the links to the replicas it feeds.
pub struct ReplicaSet<L> {
    pub sequencer: L,
    pub monitor: Monitor,
    links: BTreeMap<u32, Box<dyn ReplicaLink>>,
    /// Everything the monitor reported, in order.
    pub events: Vec<Event>,
    /// Frames from replicas that did not check out (dropped).
    pub bad_reports: u64,
}

impl<S: Storage> ReplicaSet<Sequencer<S>> {
    /// Applies and logs a batch, then ships its records to every replica
    /// that is not down. Returns the records.
    pub fn submit(&mut self, batch: &[(u32, u64, Request)]) -> io::Result<Vec<Record>> {
        let records = self.sequencer.apply_batch(batch)?;
        self.ship(&records);
        Ok(records)
    }
}

impl ReplicaSet<Followed> {
    /// Takes on the next records of the log and ships them.
    pub fn follow(&mut self, records: &[Record]) {
        self.sequencer.0.extend_from_slice(records);
        self.ship(records);
    }
}

impl<L: Source> ReplicaSet<L> {
    pub fn new(sequencer: L, links: BTreeMap<u32, Box<dyn ReplicaLink>>) -> Self {
        Self {
            sequencer,
            monitor: Monitor::new(links.keys().copied()),
            links,
            events: Vec::new(),
            bad_reports: 0,
        }
    }

    /// Sends records to every replica that is not down.
    fn ship(&mut self, records: &[Record]) {
        if records.is_empty() {
            return;
        }
        let frame = ToReplica::Records(encode_records(records)).encode();
        let ids: Vec<u32> = self.links.keys().copied().collect();
        for id in ids {
            if self.monitor.status(id) != Some(Status::Down) {
                self.send_or_down(id, frame.clone());
            }
        }
    }

    fn send_or_down(&mut self, id: u32, frame: Vec<u8>) {
        let failed = self
            .links
            .get_mut(&id)
            .is_some_and(|l| l.send(frame).is_err());
        if failed {
            let (a, e) = self.monitor.on_down(id);
            self.events.extend(e);
            self.run(a);
        }
    }

    fn run(&mut self, actions: Vec<Action>) {
        let mut queue: VecDeque<Action> = actions.into();
        while let Some(a) = queue.pop_front() {
            match a {
                Action::Send(id, msg) => self.send_or_down(id, msg.encode()),
                Action::SendLog { to, from } => match self.sequencer.log_from(from) {
                    Ok(frames) => {
                        for f in frames {
                            self.send_or_down(to, ToReplica::Records(f).encode());
                        }
                    }
                    // Not in the log any more: another replica's state has
                    // them. With no other replica, that is reported.
                    Err(_) => {
                        let (a, e) = self.monitor.on_up(to, Rejoin::StateTransfer);
                        self.events.extend(e);
                        queue.extend(a);
                    }
                },
            }
        }
    }

    /// Handles every report waiting on the links; returns how many.
    pub fn pump(&mut self) -> usize {
        let mut handled = 0;
        let ids: Vec<u32> = self.links.keys().copied().collect();
        for id in ids {
            loop {
                if self.monitor.status(id) == Some(Status::Down) {
                    break;
                }
                let got = match self.links.get_mut(&id) {
                    Some(l) => l.try_recv(),
                    None => break,
                };
                let frame = match got {
                    Ok(Some(f)) => f,
                    Ok(None) => break,
                    Err(_) => {
                        let (a, e) = self.monitor.on_down(id);
                        self.events.extend(e);
                        self.run(a);
                        break;
                    }
                };
                handled += 1;
                match FromReplica::decode(&frame) {
                    Ok(report) => {
                        let (a, e) = self.monitor.on_report(id, report);
                        self.events.extend(e);
                        self.run(a);
                    }
                    Err(_) => self.bad_reports += 1,
                }
            }
        }
        handled
    }

    /// Takes a replica down (a crash): its link is dropped.
    pub fn crash(&mut self, id: u32) {
        self.links.remove(&id);
        let (a, e) = self.monitor.on_down(id);
        self.events.extend(e);
        self.run(a);
    }

    /// Brings a restarted replica back behind a new link.
    pub fn restart(&mut self, id: u32, link: Box<dyn ReplicaLink>, how: Rejoin) {
        self.links.insert(id, link);
        let (a, e) = self.monitor.on_up(id, how);
        self.events.extend(e);
        self.run(a);
    }

    pub fn link_mut(&mut self, id: u32) -> Option<&mut Box<dyn ReplicaLink>> {
        self.links.get_mut(&id)
    }
}
