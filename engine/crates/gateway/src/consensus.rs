//! A replicated sequencer: the gateway and its write-ahead log on each node
//! of a fixed cluster, kept in agreement by a protocol in the style of Raft
//! (Ongaro and Ousterhout, "In Search of an Understandable Consensus
//! Algorithm", 2014): terms, randomised election timeouts, votes for a
//! candidate whose log is at least as up to date, a log-consistency check on
//! every append, and a record committed once a majority holds it durably
//! and it belongs to the leader's term.
//!
//! The leader applies each client request at once, as a single gateway
//! does, and logs it with its term; every output to a client (reports,
//! logon acknowledgements, heartbeats, logouts) is held until the state it
//! shows is committed. Followers apply only committed records. A leader that
//! loses its leadership drops the outputs it held, closes its clients'
//! connections with a "not the leader" logout, and rebuilds its state from
//! its newest snapshot and the committed records, so nothing of a request
//! that is not committed ever leaves a node.
//!
//! Persistent state: the term, the vote and the log's base (the record just
//! before the first one the log segments hold) in one file written
//! atomically, the write-ahead log (records with their terms), and
//! snapshots of the committed state that also carry the term of the record
//! they cover. Votes and terms are written before any message that depends
//! on them is sent; a node acknowledges only records that are durable.
//!
//! The node does no I/O and reads no clock: the caller delivers messages,
//! client bytes and the time in milliseconds, and carries out the actions
//! returned, so a simulation can drive a whole cluster from one thread.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, ErrorKind};
use std::sync::Arc;

use crate::exchange::Exchange;
use crate::gateway::{ConnId, GatewayConfig, Output, Sessions};
use crate::machine::{Machine, Wire};
use crate::protocol::{LogoutReason, Request, ServerMsg};
use crate::replication::{frame, unframe};
use crate::snapshot::{
    decode_snapshot, encode_snapshot, parse_snapshot_name, snapshot_name, SNAPSHOTS_KEPT,
};
use crate::storage::Storage;
use crate::wal::{
    corrupt, crc32, decode_log_record, encode_record, scan_log, LogRecord, SyncJob, SyncPolicy,
    Wal, WalError,
};

/// The file that holds the term, the vote and the log's base.
pub const STATE_FILE: &str = "raft-state.bin";
/// A later base, if there is one: written, without the term and the vote, by
/// whoever carries out a [`CompactJob`].
pub const BASE_FILE: &str = "raft-base.bin";
const BASE_MAGIC: [u8; 8] = *b"SNTLBAS1";
const STATE_MAGIC: [u8; 8] = *b"SNTLRFT1";
const STATE_LEN: usize = 8 + 8 + 4 + 8 + 8 + 4;
const NO_VOTE: u32 = u32::MAX;

/// Settings of one node.
#[derive(Clone, Debug)]
pub struct NodeConfig {
    pub id: u32,
    /// Every node of the cluster, this one included.
    pub nodes: Vec<u32>,
    /// A follower that hears from no leader for a time drawn uniformly
    /// from this range starts an election.
    pub election_min_ms: u64,
    pub election_max_ms: u64,
    /// A leader sends to each follower at least this often.
    pub heartbeat_ms: u64,
    /// Records per append message.
    pub max_entries: usize,
    /// Records a leader sends to one follower beyond what it acknowledged.
    pub max_in_flight: u64,
    pub policy: SyncPolicy,
    /// Under a policy that does not sync every record, records left
    /// unsynced are synced by the timer at most this often. Syncing on
    /// every timer event would sync far more often than the policy says
    /// when the timer is fast.
    pub sync_interval_ms: u64,
    /// Leave the log's syncs and the snapshot files to the caller
    /// ([`Step::Sync`] and [`Replicated::on_synced`], [`Step::Snapshot`] and
    /// [`Replicated::on_snapshot_written`]), so that a slow disk does not stop the
    /// node from handling messages. Off: the node does both inside its
    /// calls.
    pub deferred_sync: bool,
    pub segment_bytes: u64,
    /// Committed records between snapshots; 0: none.
    pub snapshot_every: u64,
    /// Each node's order port, named in a "not the leader" logout.
    pub order_ports: BTreeMap<u32, u16>,
    /// Seed of the election timeouts.
    pub seed: u64,
    /// Keep each record as it is committed, for
    /// [`Replicated::take_committed`].
    pub keep_committed: bool,
}

impl NodeConfig {
    pub fn new(id: u32, nodes: Vec<u32>) -> Self {
        Self {
            id,
            nodes,
            election_min_ms: 150,
            election_max_ms: 300,
            heartbeat_ms: 50,
            max_entries: 256,
            max_in_flight: 4096,
            policy: SyncPolicy::Always,
            sync_interval_ms: 10,
            deferred_sync: false,
            segment_bytes: crate::wal::DEFAULT_SEGMENT_BYTES,
            snapshot_every: 10_000,
            order_ports: BTreeMap::new(),
            seed: 0,
            keep_committed: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Follower,
    Candidate,
    Leader,
}

/// Messages between the nodes of the replicated exchange.
pub type Msg = PeerMsg<Request>;

/// Messages between nodes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerMsg<Q> {
    /// A candidate asks for a vote.
    Vote {
        term: u64,
        last_index: u64,
        last_term: u64,
    },
    VoteReply {
        term: u64,
        granted: bool,
    },
    /// Records after `prev_index`, which the leader holds in `prev_term`;
    /// none for a heartbeat.
    Append {
        term: u64,
        prev_index: u64,
        prev_term: u64,
        commit: u64,
        entries: Vec<LogRecord<Q>>,
    },
    /// `ok`: the follower holds the leader's records up to `index`
    /// durably. Otherwise `index` is where the leader should resume (0: the
    /// message's term was old).
    AppendReply {
        term: u64,
        ok: bool,
        index: u64,
    },
    /// The committed state after record `index` (of term `index_term`), for
    /// a follower that needs records the leader no longer holds.
    Install {
        term: u64,
        index: u64,
        index_term: u64,
        state: Arc<Vec<u8>>,
    },
    InstallReply {
        term: u64,
        index: u64,
    },
}

const K_VOTE: u8 = 1;
const K_VOTE_REPLY: u8 = 2;
const K_APPEND: u8 = 3;
const K_APPEND_REPLY: u8 = 4;
const K_INSTALL: u8 = 5;
const K_INSTALL_REPLY: u8 = 6;

fn put64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}

fn get64(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at + 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    // Terms and indexes count up by one: the largest value has no next.
    Some(u64::from_le_bytes(a)).filter(|v| *v < u64::MAX)
}

fn get32(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at + 4)?;
    let mut a = [0u8; 4];
    a.copy_from_slice(s);
    Some(u32::from_le_bytes(a))
}

impl<Q: Wire> PeerMsg<Q> {
    pub fn term(&self) -> u64 {
        match self {
            PeerMsg::Vote { term, .. }
            | PeerMsg::VoteReply { term, .. }
            | PeerMsg::Append { term, .. }
            | PeerMsg::AppendReply { term, .. }
            | PeerMsg::Install { term, .. }
            | PeerMsg::InstallReply { term, .. } => *term,
        }
    }

    /// One checksummed frame (the replication framing) holding the sender
    /// and the message.
    pub fn encode(&self, from: u32) -> Vec<u8> {
        let mut b = from.to_le_bytes().to_vec();
        let kind = match self {
            PeerMsg::Vote {
                term,
                last_index,
                last_term,
            } => {
                put64(&mut b, *term);
                put64(&mut b, *last_index);
                put64(&mut b, *last_term);
                K_VOTE
            }
            PeerMsg::VoteReply { term, granted } => {
                put64(&mut b, *term);
                b.push(u8::from(*granted));
                K_VOTE_REPLY
            }
            PeerMsg::Append {
                term,
                prev_index,
                prev_term,
                commit,
                entries,
            } => {
                put64(&mut b, *term);
                put64(&mut b, *prev_index);
                put64(&mut b, *prev_term);
                put64(&mut b, *commit);
                for e in entries {
                    b.extend(encode_record(e));
                }
                K_APPEND
            }
            PeerMsg::AppendReply { term, ok, index } => {
                put64(&mut b, *term);
                b.push(u8::from(*ok));
                put64(&mut b, *index);
                K_APPEND_REPLY
            }
            PeerMsg::Install {
                term,
                index,
                index_term,
                state,
            } => {
                put64(&mut b, *term);
                put64(&mut b, *index);
                put64(&mut b, *index_term);
                b.extend_from_slice(state);
                K_INSTALL
            }
            PeerMsg::InstallReply { term, index } => {
                put64(&mut b, *term);
                put64(&mut b, *index);
                K_INSTALL_REPLY
            }
        };
        frame(kind, &b)
    }

    /// The sender and the message of a whole frame; an error if the frame
    /// or its body does not check out.
    pub fn decode(bytes: &[u8]) -> Result<(u32, Self), &'static str> {
        const BAD: &str = "malformed consensus message";
        let (kind, b) = unframe(bytes)?;
        let from = get32(b, 0).ok_or(BAD)?;
        let body = &b[4..];
        let flag = |at: usize| match body.get(at) {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(BAD),
        };
        let msg = match (kind, body.len()) {
            (K_VOTE, 24) => PeerMsg::Vote {
                term: get64(body, 0).ok_or(BAD)?,
                last_index: get64(body, 8).ok_or(BAD)?,
                last_term: get64(body, 16).ok_or(BAD)?,
            },
            (K_VOTE_REPLY, 9) => PeerMsg::VoteReply {
                term: get64(body, 0).ok_or(BAD)?,
                granted: flag(8)?,
            },
            (K_APPEND, n) if n >= 32 => {
                let prev_index = get64(body, 8).ok_or(BAD)?;
                let mut entries = Vec::new();
                let mut at = 32;
                while at < n {
                    let (rec, used) = decode_log_record(&body[at..])?;
                    if rec.seq != prev_index + 1 + entries.len() as u64 {
                        return Err(BAD);
                    }
                    entries.push(rec);
                    at += used;
                }
                PeerMsg::Append {
                    term: get64(body, 0).ok_or(BAD)?,
                    prev_index,
                    prev_term: get64(body, 16).ok_or(BAD)?,
                    commit: get64(body, 24).ok_or(BAD)?,
                    entries,
                }
            }
            (K_APPEND_REPLY, 17) => PeerMsg::AppendReply {
                term: get64(body, 0).ok_or(BAD)?,
                ok: flag(8)?,
                index: get64(body, 9).ok_or(BAD)?,
            },
            (K_INSTALL, n) if n >= 24 => PeerMsg::Install {
                term: get64(body, 0).ok_or(BAD)?,
                index: get64(body, 8).ok_or(BAD)?,
                index_term: get64(body, 16).ok_or(BAD)?,
                state: Arc::new(body[24..].to_vec()),
            },
            (K_INSTALL_REPLY, 16) => PeerMsg::InstallReply {
                term: get64(body, 0).ok_or(BAD)?,
                index: get64(body, 8).ok_or(BAD)?,
            },
            _ => return Err(BAD),
        };
        Ok((from, msg))
    }
}

/// What the caller of the replicated exchange must do.
pub type Action = Step<Request>;

/// What the caller must do after a call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step<Q> {
    /// Send a message to another node.
    Send(u32, PeerMsg<Q>),
    /// Write to, or close, a client connection. `index` is the log index of
    /// the state the output shows; the node returns an output only once that
    /// index is committed (0: the output shows no state).
    Client { index: u64, output: Output },
    /// Write and sync the log as the job says, then call
    /// [`Replicated::on_synced`]. The
    /// node has at most one job out; records written meanwhile go into the
    /// next one.
    Sync(SyncJob),
    /// Build the snapshot and write its file with a [`SnapshotWriter`],
    /// then call [`Replicated::on_snapshot_written`]. At most one is out.
    Snapshot(SnapshotJob<Q>),
    /// Remove log files a snapshot covers, after every job given before
    /// it; a failure goes to [`Replicated::on_compact_failed`].
    Compact(CompactJob),
}

/// Log files to be removed by the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactJob {
    base: u64,
    base_term: u64,
    files: Vec<String>,
}

impl CompactJob {
    /// Writes the log's new base, then removes the files before it. After a
    /// crash at any point the node recovers.
    pub fn run<S: Storage>(&self, storage: &mut S) -> io::Result<()> {
        storage.write_atomic(BASE_FILE, &encode_base(self.base, self.base_term))?;
        for f in &self.files {
            storage.remove(f)?;
        }
        Ok(())
    }
}

fn encode_base(base: u64, term: u64) -> Vec<u8> {
    let mut b = BASE_MAGIC.to_vec();
    put64(&mut b, base);
    put64(&mut b, term);
    let crc = crc32(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

fn decode_base(b: &[u8]) -> Result<(u64, u64), &'static str> {
    if b.len() != 28 || b[..8] != BASE_MAGIC {
        return Err("bad log base header");
    }
    if get32(b, 24) != Some(crc32(&b[..24])) {
        return Err("log base checksum mismatch");
    }
    get64(b, 8).zip(get64(b, 16)).ok_or("log base out of range")
}

/// The most records one snapshot job carries, so that handing it over takes
/// the node a bounded time.
const MAX_JOB_RECORDS: u64 = 250_000;
/// For how many snapshots' worth of records a leader's log waits for a
/// follower that is behind.
const KEPT_SNAPSHOTS: u64 = 20;

/// A snapshot to be built and written by the caller: the snapshot before it
/// and the committed records since. The node copies the records, never its
/// state, so the job takes it the same time however large the state is.
#[derive(Clone, PartialEq, Eq)]
pub struct SnapshotJob<Q>(Arc<Job<Q>>);

#[derive(PartialEq, Eq)]
struct Job<Q> {
    index: u64,
    term: u64,
    /// The node's newest snapshot; none: the empty state before record 1.
    prev: Option<Arc<Snap>>,
    /// Every record after it, up to `index`.
    records: Vec<LogRecord<Q>>,
}

impl<Q> SnapshotJob<Q> {
    /// The record the snapshot covers.
    pub fn index(&self) -> u64 {
        self.0.index
    }
}

impl<Q> std::fmt::Debug for SnapshotJob<Q> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SnapshotJob({})", self.0.index)
    }
}

/// A snapshot whose file is durable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Written(Arc<Snap>);

impl Written {
    /// The encoded state the file holds.
    pub fn state(&self) -> &[u8] {
        &self.0.state
    }
}

/// Builds a node's snapshots away from the thread that runs the protocol.
/// It keeps a copy of the committed state and applies each job's records to
/// it; a job that does not continue from there (the first one, or one after
/// a snapshot from the leader) starts from the snapshot it names.
pub struct SnapshotWriter<M: Machine> {
    gw_cfg: GatewayConfig,
    /// The record the copy covers and its term; none after a failure.
    at: Option<(u64, u64)>,
    copy: Sessions<M>,
    decoded: u64,
}

impl<M: Machine> SnapshotWriter<M> {
    /// For a node with the same gateway settings.
    pub fn new(gw_cfg: GatewayConfig) -> Self {
        Self {
            gw_cfg,
            at: Some((0, 0)),
            copy: Sessions::start(gw_cfg),
            decoded: 0,
        }
    }

    /// How often it had to start from a job's own snapshot: each time costs
    /// as much as reading the whole state.
    pub fn restarts(&self) -> u64 {
        self.decoded
    }

    /// Builds the state and writes the file as a whole; when this returns
    /// without an error, the file is durable.
    pub fn write<S: Storage>(
        &mut self,
        job: &SnapshotJob<M::Request>,
        storage: &mut S,
    ) -> Result<Written, String> {
        let job = &*job.0;
        let from = job.prev.as_ref().map_or((0, 0), |s| (s.index, s.term));
        if self.at.take() != Some(from) {
            self.decoded += 1;
            self.copy = match &job.prev {
                Some(s) => Sessions::decode_state(self.gw_cfg, &s.state)?,
                None => Sessions::start(self.gw_cfg),
            };
        }
        let mut index = from.0;
        for r in &job.records {
            index += 1;
            if r.seq != index {
                return Err(format!("record {} where {index} is next", r.seq));
            }
            if let Some(request) = r.request {
                self.copy
                    .apply_logged(r.client, r.client_seq, request)
                    .map_err(|why| format!("record {index}: {why}"))?;
            }
        }
        if index != job.index {
            return Err(format!("records end at {index}, not {}", job.index));
        }
        self.copy.machine_mut().discard_side_outputs();
        let snap = Snap {
            index,
            term: job.term,
            state: Arc::new(self.copy.encode_state()),
        };
        storage
            .write_atomic(&snapshot_name(index), &snap_file(&snap))
            .and_then(|()| prune_snapshots(storage))
            .map_err(|e| e.to_string())?;
        self.at = Some((index, job.term));
        Ok(Written(Arc::new(snap)))
    }
}

/// The term, the vote and the log's base, as kept on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Persistent {
    term: u64,
    voted_for: Option<u32>,
    /// The record just before the first one the log holds, and its term.
    base: u64,
    base_term: u64,
}

fn encode_persistent(p: &Persistent) -> Vec<u8> {
    let mut b = STATE_MAGIC.to_vec();
    put64(&mut b, p.term);
    b.extend_from_slice(&p.voted_for.unwrap_or(NO_VOTE).to_le_bytes());
    put64(&mut b, p.base);
    put64(&mut b, p.base_term);
    let crc = crc32(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

fn decode_persistent(b: &[u8]) -> Result<Persistent, &'static str> {
    if b.len() != STATE_LEN || b[..8] != STATE_MAGIC {
        return Err("bad node state header");
    }
    if get32(b, STATE_LEN - 4) != Some(crc32(&b[..STATE_LEN - 4])) {
        return Err("node state checksum mismatch");
    }
    let voted = get32(b, 16).ok_or("node state ends early")?;
    Ok(Persistent {
        term: get64(b, 8).ok_or("node state ends early")?,
        voted_for: (voted != NO_VOTE).then_some(voted),
        base: get64(b, 20).ok_or("node state ends early")?,
        base_term: get64(b, 28).ok_or("node state ends early")?,
    })
}

/// A snapshot of the committed state after record `index`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snap {
    index: u64,
    term: u64,
    /// The gateway's state encoding.
    state: Arc<Vec<u8>>,
}

/// A snapshot file's payload: the term of the record it covers, then the
/// gateway's state.
fn snap_file(s: &Snap) -> Vec<u8> {
    let mut payload = s.term.to_le_bytes().to_vec();
    payload.extend_from_slice(&s.state);
    encode_snapshot(s.index, &payload)
}

/// Whether the output tells a client that its logon does not fit the state.
fn refuses_logon(o: &Output) -> bool {
    let refusal = ServerMsg::Logout {
        reason: LogoutReason::BadLogon,
        leader_port: 0,
        first_report: 0,
    };
    matches!(o, Output::Send(_, bytes) if *bytes == refusal.encode())
}

/// Removes all but the newest snapshot files.
fn prune_snapshots<S: Storage>(storage: &mut S) -> io::Result<()> {
    let names = storage.list()?.into_iter();
    let mut snaps: Vec<(u64, String)> = names
        .filter_map(|n| parse_snapshot_name(&n).map(|s| (s, n)))
        .collect();
    snaps.sort();
    let old = snaps.len().saturating_sub(SNAPSHOTS_KEPT);
    for (_, name) in snaps.into_iter().take(old) {
        storage.remove(&name)?;
    }
    Ok(())
}

/// The newest snapshot that checks out and decodes.
fn newest_snapshot<S: Storage, M: Machine>(
    storage: &S,
    gw_cfg: GatewayConfig,
) -> Result<Option<(Snap, Sessions<M>)>, WalError> {
    let mut snaps: Vec<(u64, String)> = storage
        .list()?
        .into_iter()
        .filter_map(|n| parse_snapshot_name(&n).map(|s| (s, n)))
        .collect();
    snaps.sort();
    for (index, name) in snaps.iter().rev() {
        let bytes = storage.read(name)?;
        let Ok(payload) = decode_snapshot(*index, &bytes) else {
            continue;
        };
        let Some(term) = get64(payload, 0) else {
            continue;
        };
        let state = &payload[8..];
        if let Ok(gw) = Sessions::decode_state(gw_cfg, state) {
            let snap = Snap {
                index: *index,
                term,
                state: Arc::new(state.to_vec()),
            };
            return Ok(Some((snap, gw)));
        }
    }
    Ok(None)
}

/// What a leader knows of one follower.
#[derive(Clone, Copy, Debug)]
struct Peer {
    /// The next record to send.
    next: u64,
    /// The highest record known to be held durably by the follower.
    matched: u64,
    /// The highest record sent since the last reset.
    sent: u64,
    last_sent_ms: u64,
    /// When it last answered.
    heard_ms: u64,
    /// When the last snapshot was sent to it.
    install_sent_ms: Option<u64>,
}

/// What a node did since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeStats {
    pub elections: u64,
    /// Terms the node came to lead, and those it lost to a later term.
    pub won: u64,
    pub lost: u64,
    pub snapshots: u64,
    pub installs_sent: u64,
    pub installs_taken: u64,
}

/// One node of the replicated exchange.
pub type Node<S> = Replicated<S, Exchange>;

/// One node of a cluster that keeps a [`Machine`] in agreement.
pub struct Replicated<S: Storage, M: Machine> {
    cfg: NodeConfig,
    gw_cfg: GatewayConfig,
    quorum: usize,
    role: Role,
    term: u64,
    voted_for: Option<u32>,
    leader: Option<u32>,
    wal: Wal<S>,
    /// The record before the first one in `log`, and its term.
    base: u64,
    base_term: u64,
    /// Records `base + 1` to the last, as in the write-ahead log.
    log: Vec<LogRecord<M::Request>>,
    commit: u64,
    /// The gateway holds the state after this record.
    applied: u64,
    gw: Sessions<M>,
    snap: Option<Arc<Snap>>,
    /// A snapshot job is with the caller.
    snapshotting: bool,
    election_at: u64,
    rng: u64,
    votes: BTreeSet<u32>,
    peers: BTreeMap<u32, Peer>,
    /// The highest record known to match the current leader's log.
    verified: u64,
    /// Client outputs waiting for their index to be committed.
    held: VecDeque<(u64, Output)>,
    /// Client connections open to this node.
    conns: BTreeSet<ConnId>,
    /// Records committed since the last `take_committed`.
    committed: Vec<LogRecord<M::Request>>,
    failure: Option<String>,
    now: u64,
    /// When the timer last synced the log.
    synced_at: u64,
    /// A sync job is with the caller.
    syncing: bool,
    stats: NodeStats,
}

/// SplitMix64: the election timeouts' generator.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn fresh_gateway<M: Machine>(gw_cfg: GatewayConfig) -> Sessions<M> {
    let mut gw = Sessions::start(gw_cfg);
    gw.record_applied();
    gw
}

impl<S: Storage, M: Machine> Replicated<S, M> {
    /// Starts a node from its storage (empty for a new node): the newest
    /// snapshot gives the state, the log is read whole and checked against
    /// its base and the snapshot. The node starts as a follower.
    pub fn recover(
        cfg: NodeConfig,
        gw_cfg: GatewayConfig,
        storage: S,
        now: u64,
    ) -> Result<Self, WalError> {
        let mut p = match storage.read(STATE_FILE) {
            Ok(b) => decode_persistent(&b).map_err(|what| corrupt(STATE_FILE, 0, what))?,
            Err(e) if e.kind() == ErrorKind::NotFound => Persistent::default(),
            Err(e) => return Err(e.into()),
        };
        match storage.read(BASE_FILE) {
            Ok(b) => {
                let (base, term) = decode_base(&b).map_err(|what| corrupt(BASE_FILE, 0, what))?;
                if base > p.base {
                    (p.base, p.base_term) = (base, term);
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let snapshot = newest_snapshot(&storage, gw_cfg)?;
        let mut log = Vec::new();
        let found = scan_log(&storage, false, &mut |r| {
            log.push(r);
            Ok(())
        })?;
        let mut wal = Wal::open(storage, &found, cfg.policy, cfg.segment_bytes)?;
        // The log must continue its base: start right after it, or hold it
        // with its term.
        let first = log.first().map(|r| r.seq);
        let continues = match first {
            None => true,
            Some(f) if f == p.base + 1 => true,
            Some(f) if f <= p.base => log
                .get((p.base - f) as usize)
                .is_some_and(|r| r.seq == p.base && r.term == p.base_term),
            Some(_) => false,
        };
        if continues {
            if let Some(f) = first.filter(|f| *f <= p.base) {
                log.drain(..(p.base - f + 1) as usize);
            }
        }
        let (snap, gw) = match snapshot {
            Some((s, gw)) => {
                if s.index < p.base {
                    return Err(corrupt(
                        STATE_FILE,
                        0,
                        format!("no snapshot covers the log's base {}", p.base),
                    ));
                }
                let last = p.base + log.len() as u64;
                let holds = (s.index == p.base && s.term == p.base_term)
                    || (s.index > p.base
                        && s.index <= last
                        && log[(s.index - p.base - 1) as usize].term == s.term);
                if !continues || !holds {
                    // The snapshot replaces the log (a crash while a
                    // snapshot from the leader was being installed).
                    wal.reset(s.index + 1)?;
                    log.clear();
                    p.base = s.index;
                    p.base_term = s.term;
                    wal.storage_mut()
                        .write_atomic(STATE_FILE, &encode_persistent(&p))?;
                }
                let mut gw = gw;
                gw.record_applied();
                (Some(s), gw)
            }
            None => {
                if !continues || p.base > 0 {
                    return Err(corrupt(
                        STATE_FILE,
                        0,
                        "the log does not continue its base and no snapshot covers it",
                    ));
                }
                (None, fresh_gateway(gw_cfg))
            }
        };
        // Compaction removes the segments up to the snapshot; if every later
        // record was lost unsynced in a crash, the log is empty and must
        // continue after the base, not at 1.
        if log.is_empty() && wal.next_seq() != p.base + 1 {
            wal.reset(p.base + 1)?;
        }
        let start = snap.as_ref().map_or(0, |s| s.index);
        let nodes: BTreeSet<u32> = cfg.nodes.iter().copied().collect();
        let quorum = nodes.len() / 2 + 1;
        let rng = cfg.seed ^ (u64::from(cfg.id) << 32) ^ p.term;
        let mut node = Self {
            cfg,
            gw_cfg,
            quorum,
            role: Role::Follower,
            term: p.term,
            voted_for: p.voted_for,
            leader: None,
            wal,
            base: p.base,
            base_term: p.base_term,
            log,
            commit: start,
            applied: start,
            gw,
            snap: snap.map(Arc::new),
            snapshotting: false,
            election_at: 0,
            rng,
            votes: BTreeSet::new(),
            peers: BTreeMap::new(),
            verified: 0,
            held: VecDeque::new(),
            conns: BTreeSet::new(),
            committed: Vec::new(),
            failure: None,
            now,
            synced_at: now,
            syncing: false,
            stats: NodeStats::default(),
        };
        node.wal.set_deferred(node.cfg.deferred_sync);
        node.reset_election();
        Ok(node)
    }

    pub fn id(&self) -> u32 {
        self.cfg.id
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn term(&self) -> u64 {
        self.term
    }

    /// The leader this node knows of in its term.
    pub fn leader(&self) -> Option<u32> {
        self.leader
    }

    pub fn commit_index(&self) -> u64 {
        self.commit
    }

    pub fn applied_index(&self) -> u64 {
        self.applied
    }

    pub fn last_index(&self) -> u64 {
        self.base + self.log.len() as u64
    }

    fn last_term(&self) -> u64 {
        self.log.last().map_or(self.base_term, |r| r.term)
    }

    /// The record just before the first one held in memory.
    pub fn base_index(&self) -> u64 {
        self.base
    }

    /// A record of the log, if this node still holds it.
    pub fn record(&self, index: u64) -> Option<&LogRecord<M::Request>> {
        if index <= self.base {
            return None;
        }
        self.log.get((index - self.base - 1) as usize)
    }

    /// The gateway, holding the state after `applied_index`.
    pub fn gateway(&self) -> &Sessions<M> {
        &self.gw
    }

    /// Why the node stopped, if it did (a storage error, or a fault in the
    /// protocol it detected). A stopped node does nothing more.
    pub fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }

    pub fn storage(&self) -> &S {
        self.wal.storage()
    }

    pub fn storage_mut(&mut self) -> &mut S {
        self.wal.storage_mut()
    }

    /// Whether completing the job would tell this node anything new.
    pub fn sync_is_current(&self, job: &SyncJob) -> bool {
        self.wal.is_current(job)
    }

    pub fn into_storage(self) -> S {
        self.wal.into_storage()
    }

    /// Client outputs held until their state is committed.
    pub fn held_outputs(&self) -> usize {
        self.held.len()
    }

    pub fn stats(&self) -> NodeStats {
        self.stats
    }

    /// On the leader, the records of its log that follower `id` has not
    /// acknowledged; 0 otherwise.
    pub fn follower_lag(&self, id: u32) -> u64 {
        if self.role != Role::Leader {
            return 0;
        }
        self.peers
            .get(&id)
            .map_or(0, |p| self.last_index().saturating_sub(p.matched))
    }

    /// The highest record held durably.
    pub fn durable_index(&self) -> u64 {
        self.wal.durable_seq().min(self.last_index())
    }

    /// The records this node committed since the last call, in order, if
    /// `keep_committed` is set. Records committed through a snapshot from
    /// the leader are not among them.
    pub fn take_committed(&mut self) -> Vec<LogRecord<M::Request>> {
        std::mem::take(&mut self.committed)
    }

    /// Raises the commit index and keeps the records it covers.
    fn set_commit(&mut self, to: u64) {
        if to <= self.commit {
            return;
        }
        if self.cfg.keep_committed {
            for i in self.commit + 1..=to {
                if let Some(r) = self.record(i).copied() {
                    self.committed.push(r);
                }
            }
        }
        self.commit = to;
    }

    fn term_at(&self, index: u64) -> Option<u64> {
        if index == self.base {
            return Some(self.base_term);
        }
        self.record(index).map(|r| r.term)
    }

    fn fail(&mut self, why: impl Into<String>) {
        if self.failure.is_none() {
            self.failure = Some(why.into());
        }
    }

    fn check<T>(&mut self, r: io::Result<T>) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                self.fail(format!("storage: {e}"));
                None
            }
        }
    }

    fn persist(&mut self) -> bool {
        let p = Persistent {
            term: self.term,
            voted_for: self.voted_for,
            base: self.base,
            base_term: self.base_term,
        };
        let r = self
            .wal
            .storage_mut()
            .write_atomic(STATE_FILE, &encode_persistent(&p));
        self.check(r).is_some()
    }

    fn reset_election(&mut self) {
        let min = self.cfg.election_min_ms;
        let span = self.cfg.election_max_ms.saturating_sub(min) + 1;
        self.election_at = self.now + min + next_random(&mut self.rng) % span;
    }

    fn others(&self) -> Vec<u32> {
        let mut v: Vec<u32> = self
            .cfg
            .nodes
            .iter()
            .copied()
            .filter(|n| *n != self.cfg.id)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }

    // ------------------------------------------------------------ inputs

    /// Timers: elections, heartbeats, the gateway's own timers and syncing
    /// records the policy left unsynced. Call it regularly.
    pub fn on_tick(&mut self, now: u64) -> Vec<Step<M::Request>> {
        let mut out = Vec::new();
        self.now = now;
        if self.failure.is_some() {
            return out;
        }
        if self.role == Role::Leader {
            for p in self.others() {
                let due = self
                    .peers
                    .get(&p)
                    .is_some_and(|peer| now >= peer.last_sent_ms + self.cfg.heartbeat_ms);
                if due {
                    if let Some(peer) = self.peers.get_mut(&p) {
                        // Resend what was not acknowledged.
                        peer.sent = peer.next - 1;
                    }
                    self.send_new(p, true, &mut out);
                }
            }
            let ticks = self.gw.on_tick(now);
            self.hold(ticks);
        } else if now >= self.election_at {
            self.start_election(&mut out);
        }
        let sync_due = self.wal.unsynced() > 0 && now >= self.synced_at + self.cfg.sync_interval_ms;
        if sync_due && self.cfg.deferred_sync {
            self.issue_sync(&mut out);
        } else if sync_due {
            self.synced_at = now;
            let r = self.wal.sync();
            if self.check(r).is_none() {
                return out;
            }
            self.acknowledge(&mut out);
        }
        self.after(&mut out);
        out
    }

    /// A follower tells its leader what it now holds durably.
    fn acknowledge(&self, out: &mut Vec<Step<M::Request>>) {
        if self.role != Role::Follower {
            return;
        }
        if let Some(l) = self.leader {
            out.push(Step::Send(
                l,
                PeerMsg::AppendReply {
                    term: self.term,
                    ok: true,
                    index: self.ack(),
                },
            ));
        }
    }

    /// Hands the caller a sync of every record written so far, unless one
    /// is out already.
    fn issue_sync(&mut self, out: &mut Vec<Step<M::Request>>) {
        if self.syncing {
            return;
        }
        if let Some(job) = self.wal.sync_job() {
            self.syncing = true;
            self.synced_at = self.now;
            out.push(Step::Sync(job));
        }
    }

    /// The caller finished a sync job, or failed to (`Err`).
    pub fn on_synced(
        &mut self,
        job: &SyncJob,
        result: Result<(), String>,
        now: u64,
    ) -> Vec<Step<M::Request>> {
        let mut out = Vec::new();
        self.now = now;
        self.syncing = false;
        if self.failure.is_some() {
            return out;
        }
        match result {
            Ok(()) => {
                if self.wal.synced(job) {
                    self.acknowledge(&mut out);
                }
            }
            // A file removed since the job was issued cannot be synced, and
            // nothing waits for it.
            Err(why) if self.wal.is_current(job) => {
                self.fail(format!("storage: sync of {}: {why}", job.file));
                return out;
            }
            Err(_) => {}
        }
        self.after(&mut out);
        out
    }

    /// A message from another node.
    pub fn on_message(
        &mut self,
        from: u32,
        msg: PeerMsg<M::Request>,
        now: u64,
    ) -> Vec<Step<M::Request>> {
        let mut out = Vec::new();
        self.now = now;
        if self.failure.is_some() || from == self.cfg.id || !self.cfg.nodes.contains(&from) {
            return out;
        }
        if msg.term() > self.term {
            // Records and snapshots come only from the term's leader.
            let leader =
                matches!(msg, PeerMsg::Append { .. } | PeerMsg::Install { .. }).then_some(from);
            self.observe_term(msg.term(), leader, &mut out);
            if self.failure.is_some() {
                return out;
            }
        }
        if let Some(p) = self.peers.get_mut(&from) {
            p.heard_ms = now;
        }
        match msg {
            PeerMsg::Vote {
                term,
                last_index,
                last_term,
            } => self.on_vote(from, term, last_index, last_term, &mut out),
            PeerMsg::VoteReply { term, granted } => {
                if self.role == Role::Candidate && term == self.term && granted {
                    self.votes.insert(from);
                    if self.votes.len() >= self.quorum {
                        self.become_leader(&mut out);
                    }
                }
            }
            PeerMsg::Append {
                term,
                prev_index,
                prev_term,
                commit,
                entries,
            } => self.on_append(from, term, prev_index, prev_term, commit, entries, &mut out),
            PeerMsg::AppendReply { term, ok, index } => {
                if self.role == Role::Leader && term == self.term {
                    self.on_append_reply(from, ok, index, &mut out);
                }
            }
            PeerMsg::Install {
                term,
                index,
                index_term,
                state,
            } => self.on_install(from, term, index, index_term, state, &mut out),
            PeerMsg::InstallReply { term, index } => {
                if self.role == Role::Leader && term == self.term && index > 0 {
                    self.on_ack(from, index, &mut out);
                }
            }
        }
        self.after(&mut out);
        out
    }

    /// A client connected to this node.
    pub fn on_connect(&mut self, conn: ConnId, now: u64) {
        self.now = now;
        self.conns.insert(conn);
        if self.role == Role::Leader {
            self.gw.on_connect(conn, now);
        }
    }

    /// A client connection closed.
    pub fn on_disconnect(&mut self, conn: ConnId) {
        self.conns.remove(&conn);
        self.gw.on_disconnect(conn);
    }

    /// Bytes from a client. A node that is not the leader answers with a
    /// "not the leader" logout naming the leader's port if it knows it.
    pub fn on_data(&mut self, conn: ConnId, bytes: &[u8], now: u64) -> Vec<Step<M::Request>> {
        let mut out = Vec::new();
        self.now = now;
        if self.failure.is_some() || !self.conns.contains(&conn) {
            return out;
        }
        if self.role != Role::Leader {
            self.refuse(conn, &mut out);
            return out;
        }
        let outputs = self.gw.on_data(conn, bytes, now);
        let applied = self.gw.take_applied();
        self.gw.machine_mut().discard_side_outputs();
        if !applied.is_empty() {
            let mut records = Vec::with_capacity(applied.len());
            for (client, client_seq, request) in applied {
                records.push(LogRecord {
                    seq: self.last_index() + 1 + records.len() as u64,
                    term: self.term,
                    client,
                    client_seq,
                    request: Some(request),
                });
            }
            if !self.append_local(records) {
                return out;
            }
            self.applied = self.last_index();
        }
        // A client that knows more than this node is refused, but the node
        // may lead no more without having heard of it: the refusal waits
        // for a record of its own, which only the real leader commits.
        if outputs.iter().any(refuses_logon) {
            let noop = LogRecord::noop(self.last_index() + 1, self.term);
            if !self.append_local(vec![noop]) {
                return out;
            }
            self.applied = self.last_index();
        }
        self.hold(outputs);
        for p in self.others() {
            self.send_new(p, false, &mut out);
        }
        self.after(&mut out);
        out
    }

    // ------------------------------------------------------------ roles

    /// A higher term was seen: adopt it, forget the vote, follow (`leader`
    /// if the message came from the term's leader, so that a redirect can
    /// name it).
    fn observe_term(&mut self, term: u64, leader: Option<u32>, out: &mut Vec<Step<M::Request>>) {
        self.term = term;
        self.voted_for = None;
        self.leader = leader;
        self.verified = 0;
        if self.role != Role::Follower {
            self.step_down(out);
        }
        self.persist();
    }

    fn start_election(&mut self, out: &mut Vec<Step<M::Request>>) {
        self.stats.elections += 1;
        self.term += 1;
        self.voted_for = Some(self.cfg.id);
        self.role = Role::Candidate;
        self.leader = None;
        self.verified = 0;
        self.votes = BTreeSet::from([self.cfg.id]);
        if !self.persist() {
            return;
        }
        self.reset_election();
        if self.votes.len() >= self.quorum {
            self.become_leader(out);
            return;
        }
        let (last_index, last_term) = (self.last_index(), self.last_term());
        for p in self.others() {
            out.push(Step::Send(
                p,
                PeerMsg::Vote {
                    term: self.term,
                    last_index,
                    last_term,
                },
            ));
        }
    }

    fn on_vote(
        &mut self,
        from: u32,
        term: u64,
        last_index: u64,
        last_term: u64,
        out: &mut Vec<Step<M::Request>>,
    ) {
        let up_to_date = last_term > self.last_term()
            || (last_term == self.last_term() && last_index >= self.last_index());
        let free = self.voted_for.is_none_or(|v| v == from);
        let granted = term == self.term && free && up_to_date;
        if granted {
            if self.voted_for != Some(from) {
                self.voted_for = Some(from);
                if !self.persist() {
                    return;
                }
            }
            self.reset_election();
        }
        out.push(Step::Send(
            from,
            PeerMsg::VoteReply {
                term: self.term,
                granted,
            },
        ));
    }

    fn become_leader(&mut self, out: &mut Vec<Step<M::Request>>) {
        self.stats.won += 1;
        self.role = Role::Leader;
        self.leader = Some(self.cfg.id);
        self.votes.clear();
        // The leader's state includes every record it holds.
        self.apply_through(self.last_index());
        if self.failure.is_some() {
            return;
        }
        for &conn in &self.conns {
            self.gw.on_connect(conn, self.now);
        }
        // A no-op of this term commits the records of earlier terms.
        let noop = LogRecord::noop(self.last_index() + 1, self.term);
        if !self.append_local(vec![noop]) {
            return;
        }
        self.applied = self.last_index();
        self.peers.clear();
        for p in self.others() {
            self.peers.insert(
                p,
                Peer {
                    next: noop.seq,
                    matched: 0,
                    sent: noop.seq - 1,
                    last_sent_ms: self.now,
                    heard_ms: self.now,
                    install_sent_ms: None,
                },
            );
            self.send_new(p, true, out);
        }
    }

    /// Leaves leadership (or candidacy). A leader drops every output it
    /// held, sends its clients a "not the leader" logout, and rebuilds its
    /// state from the committed records only.
    fn step_down(&mut self, out: &mut Vec<Step<M::Request>>) {
        let was_leader = self.role == Role::Leader;
        self.role = Role::Follower;
        self.votes.clear();
        self.peers.clear();
        if was_leader {
            self.stats.lost += 1;
            self.held.clear();
            let conns: Vec<ConnId> = self.conns.iter().copied().collect();
            for conn in conns {
                self.refuse(conn, out);
            }
            self.rebuild_committed();
        }
        self.reset_election();
    }

    /// The gateway rebuilt from the newest snapshot and the committed
    /// records after it.
    fn rebuild_committed(&mut self) {
        let (start, gw) = match &self.snap {
            Some(s) => match Sessions::decode_state(self.gw_cfg, &s.state) {
                Ok(mut gw) => {
                    gw.record_applied();
                    (s.index, gw)
                }
                Err(why) => {
                    self.fail(format!("snapshot does not decode: {why}"));
                    return;
                }
            },
            None => (0, fresh_gateway(self.gw_cfg)),
        };
        self.gw = gw;
        self.applied = start;
        self.apply_through(self.commit);
    }

    /// Answers a client of a node that is not the leader and closes it.
    fn refuse(&mut self, conn: ConnId, out: &mut Vec<Step<M::Request>>) {
        let leader_port = self
            .leader
            .filter(|l| *l != self.cfg.id)
            .and_then(|l| self.cfg.order_ports.get(&l).copied())
            .unwrap_or(0);
        let msg = ServerMsg::Logout {
            reason: LogoutReason::NotLeader,
            leader_port,
            first_report: 0,
        };
        out.push(Step::Client {
            index: 0,
            output: Output::Send(conn, msg.encode()),
        });
        out.push(Step::Client {
            index: 0,
            output: Output::Close(conn),
        });
        self.conns.remove(&conn);
        self.gw.on_disconnect(conn);
    }

    // ------------------------------------------------------------ log

    /// Appends records to the log (memory and write-ahead log) and commits
    /// the write under the sync policy.
    fn append_local(&mut self, records: Vec<LogRecord<M::Request>>) -> bool {
        for rec in records {
            let r = self.wal.append_record(&rec);
            if self.check(r).is_none() {
                return false;
            }
            self.log.push(rec);
        }
        let r = self.wal.commit();
        self.check(r).is_some()
    }

    /// Applies records up to `target` to the gateway.
    fn apply_through(&mut self, target: u64) {
        while self.applied < target && self.failure.is_none() {
            let index = self.applied + 1;
            let Some(rec) = self.record(index).copied() else {
                self.fail(format!("record {index} to apply is not held"));
                return;
            };
            if let Some(request) = rec.request {
                if let Err(why) = self.gw.apply_logged(rec.client, rec.client_seq, request) {
                    self.fail(format!("record {index}: {why}"));
                    return;
                }
            }
            self.applied = index;
        }
        let _ = self.gw.take_applied();
        self.gw.machine_mut().discard_side_outputs();
    }

    /// The highest record this node holds durably and knows to match the
    /// leader's log.
    fn ack(&self) -> u64 {
        self.verified.min(self.wal.durable_seq())
    }

    #[allow(clippy::too_many_arguments)]
    fn on_append(
        &mut self,
        from: u32,
        term: u64,
        prev_index: u64,
        prev_term: u64,
        commit: u64,
        entries: Vec<LogRecord<M::Request>>,
        out: &mut Vec<Step<M::Request>>,
    ) {
        let reply = |term: u64, ok: bool, index: u64| {
            Step::Send(from, PeerMsg::AppendReply { term, ok, index })
        };
        if term < self.term {
            out.push(reply(self.term, false, 0));
            return;
        }
        if self.role == Role::Leader {
            self.fail(format!("two leaders in term {term}"));
            return;
        }
        self.role = Role::Follower;
        self.votes.clear();
        self.leader = Some(from);
        self.reset_election();
        let end = prev_index + entries.len() as u64;
        // Records up to the base are committed and the leader holds them.
        let (prev_index, prev_term, entries) = if prev_index < self.base {
            if entries
                .iter()
                .any(|e| e.seq == self.base && e.term != self.base_term)
            {
                self.fail(format!("leader differs at committed record {}", self.base));
                return;
            }
            let keep: Vec<LogRecord<M::Request>> =
                entries.into_iter().filter(|e| e.seq > self.base).collect();
            (self.base, self.base_term, keep)
        } else {
            (prev_index, prev_term, entries)
        };
        let last = self.last_index();
        if prev_index > last {
            out.push(reply(self.term, false, last + 1));
            return;
        }
        if self.term_at(prev_index) != Some(prev_term) {
            if prev_index <= self.commit {
                self.fail(format!("leader differs at committed record {prev_index}"));
                return;
            }
            // Resume from the first record of the conflicting term.
            let t = self.term_at(prev_index);
            let floor = self.commit.max(self.base) + 1;
            let mut hint = prev_index;
            while hint > floor && self.term_at(hint - 1) == t {
                hint -= 1;
            }
            out.push(reply(self.term, false, hint));
            return;
        }
        let mut new = Vec::new();
        for e in entries {
            if new.is_empty() && e.seq <= self.last_index() {
                if self.term_at(e.seq) == Some(e.term) {
                    continue;
                }
                if e.seq <= self.commit {
                    self.fail(format!("leader would replace committed record {}", e.seq));
                    return;
                }
                let r = self.wal.truncate_after(e.seq - 1);
                if self.check(r).is_none() {
                    return;
                }
                self.log.truncate((e.seq - 1 - self.base) as usize);
            }
            new.push(e);
        }
        if !self.append_local(new) {
            return;
        }
        let end = end.max(prev_index);
        self.verified = self.verified.max(end);
        let to = commit.min(end);
        if to > self.commit {
            self.set_commit(to);
            self.apply_through(to);
        }
        out.push(reply(self.term, true, self.ack()));
    }

    fn on_append_reply(
        &mut self,
        from: u32,
        ok: bool,
        index: u64,
        out: &mut Vec<Step<M::Request>>,
    ) {
        if ok {
            self.on_ack(from, index, out);
            return;
        }
        if index == 0 {
            return;
        }
        if let Some(p) = self.peers.get_mut(&from) {
            if index <= p.sent {
                p.next = index.max(p.matched + 1);
                p.sent = p.next - 1;
            }
        }
        self.send_new(from, false, out);
    }

    /// A follower holds the leader's records up to `index` durably.
    fn on_ack(&mut self, from: u32, index: u64, out: &mut Vec<Step<M::Request>>) {
        let index = index.min(self.last_index());
        if let Some(p) = self.peers.get_mut(&from) {
            p.matched = p.matched.max(index);
            p.next = p.next.max(index + 1);
            p.sent = p.sent.max(p.next - 1);
            if p.next > self.base {
                p.install_sent_ms = None;
            }
        }
        self.advance_commit();
        self.send_new(from, false, out);
    }

    /// Sends a follower the records after what was sent to it, within the
    /// window; with `heartbeat`, sends a message even if there is none.
    fn send_new(&mut self, to: u32, heartbeat: bool, out: &mut Vec<Step<M::Request>>) {
        let Some(mut p) = self.peers.get(&to).copied() else {
            return;
        };
        if p.next <= self.base {
            self.send_install(to, &mut p, out);
            self.peers.insert(to, p);
            return;
        }
        let last = self.last_index();
        let mut first = true;
        loop {
            let from = p.sent + 1;
            let to_index = last
                .min(p.sent + self.cfg.max_entries.max(1) as u64)
                .min(p.matched + self.cfg.max_in_flight.max(1));
            if from > to_index && !(heartbeat && first) {
                break;
            }
            let prev_index = from - 1;
            let Some(prev_term) = self.term_at(prev_index) else {
                // Behind the base: the follower needs a snapshot.
                p.next = prev_index.min(self.base);
                self.send_install(to, &mut p, out);
                break;
            };
            let entries: Vec<LogRecord<M::Request>> = (from..=to_index)
                .filter_map(|i| self.record(i).copied())
                .collect();
            out.push(Step::Send(
                to,
                PeerMsg::Append {
                    term: self.term,
                    prev_index,
                    prev_term,
                    commit: self.commit,
                    entries,
                },
            ));
            p.sent = p.sent.max(to_index);
            p.last_sent_ms = self.now;
            first = false;
            if to_index >= last {
                break;
            }
        }
        self.peers.insert(to, p);
    }

    fn send_install(&mut self, to: u32, p: &mut Peer, out: &mut Vec<Step<M::Request>>) {
        let Some(s) = &self.snap else {
            return;
        };
        if p.install_sent_ms
            .is_some_and(|t| self.now < t + self.cfg.heartbeat_ms * 4)
        {
            return;
        }
        out.push(Step::Send(
            to,
            PeerMsg::Install {
                term: self.term,
                index: s.index,
                index_term: s.term,
                state: Arc::clone(&s.state),
            },
        ));
        self.stats.installs_sent += 1;
        p.install_sent_ms = Some(self.now);
        p.last_sent_ms = self.now;
    }

    fn on_install(
        &mut self,
        from: u32,
        term: u64,
        index: u64,
        index_term: u64,
        state: Arc<Vec<u8>>,
        out: &mut Vec<Step<M::Request>>,
    ) {
        let reply = |term: u64, index: u64| Step::Send(from, PeerMsg::InstallReply { term, index });
        if term < self.term {
            out.push(reply(self.term, 0));
            return;
        }
        if self.role == Role::Leader {
            self.fail(format!("two leaders in term {term}"));
            return;
        }
        self.role = Role::Follower;
        self.votes.clear();
        self.leader = Some(from);
        self.reset_election();
        if index <= self.commit {
            out.push(reply(self.term, self.commit.min(self.wal.durable_seq())));
            return;
        }
        let Ok(mut gw) = Sessions::decode_state(self.gw_cfg, &state) else {
            return;
        };
        gw.record_applied();
        let snap = Snap {
            index,
            term: index_term,
            state,
        };
        if !self.write_snapshot(&snap) {
            return;
        }
        if self.term_at(index) != Some(index_term) {
            // The log does not hold the snapshot's record: replace it.
            let r = self.wal.reset(index + 1);
            if self.check(r).is_none() {
                return;
            }
            self.log.clear();
            self.base = index;
            self.base_term = index_term;
            if !self.persist() {
                return;
            }
        }
        self.gw = gw;
        self.commit = index;
        self.applied = index;
        self.snap = Some(Arc::new(snap));
        self.verified = self.verified.max(index);
        self.stats.installs_taken += 1;
        out.push(reply(self.term, index));
    }

    /// Commits the highest record of the leader's term that a majority
    /// holds durably (the leader's own durable records count).
    fn advance_commit(&mut self) {
        if self.role != Role::Leader {
            return;
        }
        let mut held: Vec<u64> = self.peers.values().map(|p| p.matched).collect();
        held.push(self.wal.durable_seq().min(self.last_index()));
        held.sort_unstable_by(|a, b| b.cmp(a));
        let Some(&n) = held.get(self.quorum - 1) else {
            return;
        };
        if n > self.commit && self.term_at(n) == Some(self.term) {
            self.set_commit(n);
        }
    }

    // ------------------------------------------------------------ outputs

    fn hold(&mut self, outputs: Vec<Output>) {
        for o in outputs {
            self.held.push_back((self.applied, o));
        }
    }

    /// Releases held outputs, commits for a single-node majority and takes
    /// a snapshot when one is due.
    fn after(&mut self, out: &mut Vec<Step<M::Request>>) {
        if self.failure.is_some() {
            return;
        }
        self.advance_commit();
        while self.held.front().is_some_and(|(i, _)| *i <= self.commit) {
            let Some((index, output)) = self.held.pop_front() else {
                break;
            };
            if let Output::Close(conn) = output {
                self.conns.remove(&conn);
            }
            out.push(Step::Client { index, output });
        }
        self.maybe_snapshot(out);
        if self.cfg.deferred_sync {
            let due = match self.cfg.policy {
                SyncPolicy::Always => self.wal.unsynced() > 0,
                SyncPolicy::EveryN(n) => self.wal.unsynced() >= u64::from(n.max(1)),
                SyncPolicy::Never => false,
            };
            if due {
                self.issue_sync(out);
            }
        }
    }

    // ------------------------------------------------------------ snapshots

    fn write_snapshot(&mut self, snap: &Snap) -> bool {
        let r = self
            .wal
            .storage_mut()
            .write_atomic(&snapshot_name(snap.index), &snap_file(snap));
        if self.check(r).is_none() {
            return false;
        }
        let r = prune_snapshots(self.wal.storage_mut());
        self.check(r).is_some()
    }

    /// Takes a snapshot of the committed state when enough records were
    /// committed since the last one, then removes the log segments it
    /// covers. With the disk work left to the caller it is built from the
    /// committed records; otherwise it is the node's own state, which must
    /// then hold nothing uncommitted.
    fn maybe_snapshot(&mut self, out: &mut Vec<Step<M::Request>>) {
        if self.snapshotting {
            return;
        }
        let every = self.cfg.snapshot_every;
        let last = self.snap.as_ref().map_or(0, |s| s.index);
        if every == 0 || self.commit < last + every {
            return;
        }
        if self.cfg.deferred_sync {
            let index = self.commit.min(last + MAX_JOB_RECORDS);
            let first = (last - self.base) as usize;
            let records = self.log.get(first..(index - self.base) as usize);
            let (Some(term), Some(records)) = (self.term_at(index), records) else {
                self.fail(format!("records {} to {index} are not held", last + 1));
                return;
            };
            let job = Job {
                index,
                term,
                prev: self.snap.clone(),
                records: records.to_vec(),
            };
            // The log stays whole until the file is there.
            self.snapshotting = true;
            out.push(Step::Snapshot(SnapshotJob(Arc::new(job))));
            return;
        }
        let index = self.commit;
        let Some(term) = self.term_at(index).filter(|_| self.applied == index) else {
            return;
        };
        let snap = Arc::new(Snap {
            index,
            term,
            state: Arc::new(self.gw.encode_state()),
        });
        if self.write_snapshot(&snap) {
            self.compact_to(snap, out);
        }
    }

    /// The caller wrote a snapshot's file, or failed to (`Err`).
    pub fn on_snapshot_written(
        &mut self,
        job: &SnapshotJob<M::Request>,
        result: Result<Written, String>,
        now: u64,
    ) -> Vec<Step<M::Request>> {
        let mut out = Vec::new();
        self.now = now;
        self.snapshotting = false;
        if self.failure.is_some() {
            return out;
        }
        let snap = match result {
            Ok(written) => written.0,
            Err(why) => {
                self.fail(format!("snapshot {}: {why}", job.index()));
                return out;
            }
        };
        // A snapshot from the leader may have overtaken this one.
        if self.snap.as_ref().is_none_or(|s| s.index < snap.index) {
            self.compact_to(snap, &mut out);
        }
        self.after(&mut out);
        out
    }

    /// How far a log covered by a snapshot at `index` may go. A leader keeps
    /// what a follower that answers has yet to get, within a limit: one that
    /// is a moment behind would otherwise have to take the whole state, on
    /// its protocol thread. Without the disk work left to the caller, as in
    /// the older campaigns, nothing is kept.
    fn not_needed(&self, index: u64) -> u64 {
        if !self.cfg.deferred_sync || self.role != Role::Leader {
            return index;
        }
        let live = |p: &&Peer| self.now <= p.heard_ms + self.cfg.election_max_ms;
        let behind = self.peers.values().filter(live).map(|p| p.matched).min();
        let most = KEPT_SNAPSHOTS * self.cfg.snapshot_every;
        let least = index.saturating_sub(most);
        behind.map_or(index, |m| index.min(m.max(least)))
    }

    /// The caller could not carry out a [`CompactJob`].
    pub fn on_compact_failed(&mut self, why: &str) {
        self.fail(format!("storage: {why}"));
    }

    /// Takes over a snapshot whose file is written and removes the log
    /// segments it covers.
    fn compact_to(&mut self, snap: Arc<Snap>, out: &mut Vec<Step<M::Request>>) {
        let index = self.not_needed(snap.index);
        self.stats.snapshots += 1;
        self.snap = Some(snap);
        // Compaction: the base moves to the record before the first one
        // kept, written before the segments go.
        let first = self.wal.first_kept(index);
        if first > self.base + 1 {
            let new_base = first - 1;
            let Some(new_base_term) = self.term_at(new_base) else {
                return;
            };
            let old = self.base;
            self.base = new_base;
            self.base_term = new_base_term;
            if self.cfg.deferred_sync {
                out.push(Step::Compact(CompactJob {
                    base: new_base,
                    base_term: new_base_term,
                    files: self.wal.drop_through(index),
                }));
            } else {
                if !self.persist() {
                    return;
                }
                let r = self.wal.remove_through(index);
                if self.check(r).is_none() {
                    return;
                }
            }
            self.log.drain(..(new_base - old) as usize);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::storage::MemStorage;

    /// A node never makes such a job; a builder given one must not write a
    /// snapshot of it.
    #[test]
    fn a_snapshot_job_with_missing_records_is_refused() {
        let job = |index, seqs: &[u64]| {
            let records = seqs.iter().map(|&s| LogRecord::noop(s, 1)).collect();
            let prev = None;
            SnapshotJob(Arc::new(Job::<crate::protocol::Request> {
                index,
                term: 1,
                prev,
                records,
            }))
        };
        for (index, seqs) in [(2, &[1, 3][..]), (2, &[2, 1]), (3, &[1, 2]), (1, &[1, 2])] {
            let mut w = SnapshotWriter::<Exchange>::new(GatewayConfig::default());
            let mut files = MemStorage::new();
            assert!(w.write(&job(index, seqs), &mut files).is_err(), "{seqs:?}");
            assert!(files.list().unwrap().is_empty());
            // It starts afresh with the next one.
            let done = w.write(&job(2, &[1, 2]), &mut files).unwrap();
            assert_eq!(done.0.index, 2);
        }
    }

    #[test]
    fn a_damaged_log_base_is_refused() {
        let good = encode_base(77, 5);
        assert_eq!(decode_base(&good), Ok((77, 5)));
        for bit in 0..good.len() * 8 {
            let mut b = good.clone();
            b[bit / 8] ^= 1 << (bit % 8);
            assert!(decode_base(&b).is_err(), "bit {bit}");
        }
        assert!(decode_base(&good[..27]).is_err());
    }
}
