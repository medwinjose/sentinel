//! A seeded, single-threaded simulation of a replicated sequencer
//! (`consensus`) and its clients: simulated time in milliseconds, a network
//! between the nodes that loses, duplicates, delays and reorders messages
//! and can be partitioned, crashes that keep a random part of each file's
//! unsynced bytes, and clients that log on, send requests, follow "not the
//! leader" logouts and resend after a reconnect. Every run replays exactly
//! from its seed.
//!
//! While it runs it checks that no two nodes commit different records at
//! one index, that no term has two leaders, and that no output to a client
//! leaves a node before the state it shows is committed. At the end, with
//! every fault healed, it checks that every node's state equals one gateway
//! applying the committed records, that no request was applied twice, and
//! that each client received exactly a prefix of its reports in that state.
//! It also measures how long after the faults stop a leader is working and
//! the requests pending at that time are answered.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::consensus::{
    Action, CompactJob, Msg, Node, NodeConfig, Role, SnapshotJob, SnapshotWriter,
};
use crate::consensus_observers::{ObserverConfig, ObserverReport, Observers};
use crate::exchange::Exchange;
use crate::gateway::{ConnId, Gateway, GatewayConfig, Output};
use crate::linearizability::{self, History, Operation};
use crate::protocol::{
    ClientMsg, FrameBuffer, LogoutReason, Report, Request, ServerMsg, SIDE_ASK, SIDE_BID,
};
use crate::snapshot::state_hash;
use crate::storage::MemStorage;
use crate::wal::{Record, SyncJob, SyncPolicy};

/// Settings of one simulated run.
#[derive(Clone, Debug)]
pub struct SimConfig {
    pub seed: u64,
    pub nodes: u32,
    pub clients: u32,
    pub requests_per_client: u64,
    /// Requests a client has sent and not yet seen answered, at most.
    pub window: u64,
    /// Time a client waits between two requests, uniform in this range.
    pub pace_ms: (u64, u64),
    pub policy: SyncPolicy,
    pub snapshot_every: u64,
    pub segment_bytes: u64,
    pub election_min_ms: u64,
    pub election_max_ms: u64,
    pub heartbeat_ms: u64,
    pub client_heartbeat_ms: u32,
    /// Inject faults until each kind has been injected once, this share
    /// of all requests is answered, or `fault_max_ms` passes; none if 0.
    pub fault_share: f64,
    pub fault_max_ms: u64,
    /// Between two injected faults, uniform in this range.
    pub fault_gap_ms: (u64, u64),
    /// Message loss and duplication while faults are injected.
    pub loss: f64,
    pub duplicate: f64,
    /// Delay of a message between nodes, uniform in this range (a range
    /// reorders messages).
    pub delay_ms: (u64, u64),
    /// Time between two timer calls of every node and client.
    pub tick_ms: u64,
    /// The run fails if the clients are not done by then, or after this
    /// many events (a cluster that only exchanges messages).
    pub deadline_ms: u64,
    pub max_events: u64,
    /// Each node's clock runs at a rate drawn uniformly from
    /// [1 − skew, 1 + skew] and starts at an offset of 0 to 1 000 ms
    /// (both 0 when `clock_skew` is 0); clients keep simulated time.
    pub clock_skew: f64,
    /// Check the clients' histories for linearizability against
    /// [`linearizability::Model`], with this bound on the search.
    pub check_history: bool,
    pub history_limit: u64,
    /// After this share of its logons, a client resends every request it
    /// has no answer for, also those the server says it already has (which
    /// the gateway must ignore as duplicates); otherwise it resends from
    /// the number the server expects.
    pub resend_all: f64,
    /// Reports a client takes before it confirms them, with one of its
    /// requests; 0: never.
    pub confirm_every: u64,
    /// The nodes hand their syncs to the simulated disk and go on; each
    /// finishes after a delay drawn from `sync_ms`, or from
    /// `sync_stall_ms` with probability `sync_stall`. Off: a sync takes no
    /// time.
    pub deferred_sync: bool,
    pub sync_ms: (u64, u64),
    pub sync_stall_ms: (u64, u64),
    pub sync_stall: f64,
    /// A feed publisher with subscribers and divergence-checking replicas
    /// following the committed log (off by default).
    pub observers: ObserverConfig,
}

impl SimConfig {
    pub fn new(seed: u64, nodes: u32) -> Self {
        Self {
            seed,
            nodes,
            clients: 4,
            requests_per_client: 500,
            window: 4,
            pace_ms: (10, 30),
            policy: SyncPolicy::Always,
            snapshot_every: 400,
            segment_bytes: 8 << 10,
            election_min_ms: 150,
            election_max_ms: 300,
            heartbeat_ms: 50,
            client_heartbeat_ms: 100,
            fault_share: 0.9,
            fault_max_ms: 60_000,
            fault_gap_ms: (200, 600),
            loss: 0.10,
            duplicate: 0.05,
            delay_ms: (1, 15),
            tick_ms: 5,
            deadline_ms: 120_000,
            max_events: 2_000_000,
            clock_skew: 0.0,
            check_history: true,
            history_limit: 5_000_000,
            resend_all: 0.0,
            confirm_every: 0,
            deferred_sync: false,
            sync_ms: (1, 10),
            sync_stall_ms: (200, 600),
            sync_stall: 0.02,
            observers: ObserverConfig::default(),
        }
    }
}

/// The faults one run injected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FaultCounts {
    /// Leader crashes: before it appends a client's request; after it
    /// appends, before it sends it; when a majority holds a record the
    /// leader has not yet heard of; after it commits, before its reply
    /// leaves.
    pub leader_crashes: [u64; 4],
    pub follower_crashes: u64,
    pub partitions: u64,
    pub lost: u64,
    pub duplicated: u64,
}

/// What one run did and found.
#[derive(Clone, Debug, Default)]
pub struct SimReport {
    pub seed: u64,
    pub nodes: u32,
    /// FNV-1a over every event in order: equal for two runs of one seed.
    pub history_hash: u64,
    pub requests: u64,
    pub answered: u64,
    pub committed: u64,
    pub faults: FaultCounts,
    /// Terms in which a node was leader.
    pub leader_terms: u64,
    /// Snapshots delivered to followers that were behind the leader's log.
    pub installs: u64,
    pub faults_end_ms: u64,
    /// After the faults stop: until a leader commits in its own term, and
    /// until every request pending when they stopped is answered.
    pub leader_after_ms: Option<u64>,
    pub pending_after_ms: Option<u64>,
    pub end_ms: u64,
    /// Events processed.
    pub events: u64,
    /// Client outputs that left a node, and those found before their
    /// state was committed.
    pub outputs: u64,
    /// Messages and bytes sent between nodes (each copy counted).
    pub peer_messages: u64,
    pub peer_bytes: u64,
    /// Time from a request's first sending to its answer, per request.
    pub latency_ms: Vec<u64>,
    /// The clients' operations and reports; FNV-1a over them; the history
    /// check's work (operations applied to the model, undone) and time.
    pub history: History,
    pub history_digest: u64,
    pub check_applied: u64,
    pub check_backtracks: u64,
    pub check_us: u64,
    /// Requests resent below the number the server expected (duplicates
    /// the gateway must ignore).
    pub duplicate_resends: u64,
    /// Syncs the simulated disk finished, those that found their node
    /// crashed or their records removed, and the stalled ones.
    pub syncs: u64,
    pub syncs_void: u64,
    pub sync_stalls: u64,
    /// Snapshot files the simulated disk wrote.
    pub snapshot_files: u64,
    /// What the observers did, when they ran.
    pub observers: Option<ObserverReport>,
    /// Everything that did not hold; empty for a passing run.
    pub violations: Vec<String>,
}

impl SimReport {
    pub fn passed(&self) -> bool {
        self.violations.is_empty()
    }
}

/// SplitMix64.
#[derive(Clone, Debug)]
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..=hi`.
    pub(crate) fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi.saturating_sub(lo) + 1)
    }

    pub(crate) fn chance(&mut self, p: f64) -> bool {
        ((self.next() >> 11) as f64 / (1u64 << 53) as f64) < p
    }
}

#[derive(Clone, Debug)]
enum Ev {
    Tick,
    Peer {
        from: u32,
        to: u32,
        bytes: Vec<u8>,
    },
    ToNode {
        conn: ConnId,
        bytes: Vec<u8>,
    },
    ToClient {
        conn: ConnId,
        output: Output,
    },
    Fault,
    Restart(u32),
    Heal,
    /// The disk finished a node's sync; `life` is the node's start it was
    /// asked in.
    Synced {
        node: u32,
        life: u64,
        job: SyncJob,
    },
    /// It finished writing a node's snapshot file.
    Snapshot {
        node: u32,
        life: u64,
        job: SnapshotJob<Request>,
    },
    /// It comes to removing log files a snapshot covers.
    Compact {
        node: u32,
        life: u64,
        job: CompactJob,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    BeforeAppend,
    AfterAppend,
    MajorityUnknown,
    AfterCommit,
}

const PHASES: [Phase; 4] = [
    Phase::BeforeAppend,
    Phase::AfterAppend,
    Phase::MajorityUnknown,
    Phase::AfterCommit,
];

#[derive(Clone, Copy, Debug)]
enum Fault {
    LeaderCrash(Phase),
    FollowerCrash,
    IsolateLeader,
    Split,
}

/// A connection between a client and a node.
#[derive(Clone, Copy, Debug)]
struct Conn {
    client: u32,
    node: u32,
    open: bool,
}

struct Client {
    id: u32,
    rng: Rng,
    conn: Option<ConnId>,
    logged_on: bool,
    frames: FrameBuffer,
    opened: u64,
    last_rx: u64,
    last_tx: u64,
    retry_at: u64,
    next_request_at: u64,
    target: u32,
    /// The next request number.
    next_seq: u64,
    /// Requests sent and not yet answered, by number.
    sent: BTreeMap<u64, Request>,
    /// When each unanswered request was first sent.
    sent_at: BTreeMap<u64, u64>,
    /// Requests answered (the answers come in request order).
    answered: u64,
    next_ord: u64,
    acked: Vec<u64>,
    reports: Vec<Report>,
    /// Reports it has confirmed.
    confirmed: u64,
    /// Per request number − 1: the request, the event that first sent it
    /// and the event at which its answer arrived.
    ops: Vec<(Request, u64, Option<u64>)>,
}

impl Client {
    fn done(&self, quota: u64) -> bool {
        self.answered >= quota
    }
}

struct Sim {
    cfg: SimConfig,
    gw_cfg: GatewayConfig,
    rng: Rng,
    now: u64,
    order: u64,
    queue: BTreeMap<(u64, u64), Ev>,
    nodes: BTreeMap<u32, Node<MemStorage>>,
    down: BTreeMap<u32, MemStorage>,
    node_cfgs: BTreeMap<u32, NodeConfig>,
    clients: Vec<Client>,
    conns: BTreeMap<ConnId, Conn>,
    next_conn: ConnId,
    blocked: BTreeSet<(u32, u32)>,
    faulting: bool,
    plan: Vec<Fault>,
    armed: Option<Phase>,
    /// Fault kinds injected so far (the four leader crashes, a follower
    /// crash, an isolated leader, a split).
    kinds: BTreeSet<u8>,
    committed: BTreeMap<u64, Record>,
    leaders: BTreeMap<u64, u32>,
    pending_at_end: BTreeMap<u32, u64>,
    report: SimReport,
    hash: u64,
    /// Client events (first sends and answers), numbered in order.
    step: u64,
    /// Per node: clock rate and offset.
    clocks: BTreeMap<u32, (f64, u64)>,
    /// Draws the syncs' delays, apart from the run's generator.
    disk_rng: Rng,
    /// Per node: how often it was started.
    lives: BTreeMap<u32, u64>,
    /// Per node: the builder of its snapshots, and the life it belongs to.
    writers: BTreeMap<u32, (u64, SnapshotWriter<Exchange>)>,
    /// Per node: a gateway that applied the committed records up to its last
    /// snapshot, to compare each snapshot with.
    snapshot_refs: BTreeMap<u32, (u64, Gateway)>,
    obs: Option<Observers>,
}

/// The longest the observers may take to settle after a run.
const OBSERVER_SETTLE_MS: u64 = 30_000;

fn fnv(h: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *h ^= u64::from(b);
        *h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn is_answer(r: &Report) -> bool {
    matches!(
        r,
        Report::Ack { .. }
            | Report::Reject { .. }
            | Report::CancelAck { .. }
            | Report::KillState { .. }
            | Report::Confirmed { .. }
    )
}

impl Sim {
    fn new(cfg: SimConfig) -> Self {
        let mut rng = Rng(cfg.seed ^ 0x5EED_0F5E_9E0C_E550);
        let ids: Vec<u32> = (1..=cfg.nodes).collect();
        let ports: BTreeMap<u32, u16> = ids.iter().map(|&i| (i, 7000 + i as u16)).collect();
        let gw_cfg = GatewayConfig::default();
        // A generator of its own, so that runs without skew are unchanged.
        let mut clock_rng = Rng(cfg.seed ^ 0xC10C_5CE3_0F5E_7A11);
        let clocks: BTreeMap<u32, (f64, u64)> = ids
            .iter()
            .map(|&i| {
                if cfg.clock_skew > 0.0 {
                    let u = (clock_rng.next() >> 11) as f64 / (1u64 << 53) as f64;
                    let rate = 1.0 - cfg.clock_skew + 2.0 * cfg.clock_skew * u;
                    (i, (rate, clock_rng.range(0, 1_000)))
                } else {
                    (i, (1.0, 0))
                }
            })
            .collect();
        let mut nodes = BTreeMap::new();
        let mut node_cfgs = BTreeMap::new();
        for &id in &ids {
            let mut c = NodeConfig::new(id, ids.clone());
            c.election_min_ms = cfg.election_min_ms;
            c.election_max_ms = cfg.election_max_ms;
            c.heartbeat_ms = cfg.heartbeat_ms;
            c.policy = cfg.policy;
            c.segment_bytes = cfg.segment_bytes;
            c.snapshot_every = cfg.snapshot_every;
            c.order_ports = ports.clone();
            c.seed = rng.next();
            c.keep_committed = true;
            c.deferred_sync = cfg.deferred_sync;
            // A new node's storage is empty, so recovery cannot fail.
            let start = clocks.get(&id).map_or(0, |c| c.1);
            if let Ok(n) = Node::recover(c.clone(), gw_cfg, MemStorage::new(), start) {
                nodes.insert(id, n);
            }
            node_cfgs.insert(id, c);
        }
        let clients = (1..=cfg.clients)
            .map(|id| Client {
                id,
                rng: Rng(rng.next()),
                conn: None,
                logged_on: false,
                frames: FrameBuffer::default(),
                opened: 0,
                last_rx: 0,
                last_tx: 0,
                retry_at: 0,
                next_request_at: 0,
                target: 1 + (id - 1) % cfg.nodes,
                next_seq: 1,
                sent: BTreeMap::new(),
                sent_at: BTreeMap::new(),
                answered: 0,
                next_ord: 1,
                acked: Vec::new(),
                reports: Vec::new(),
                confirmed: 0,
                ops: Vec::new(),
            })
            .collect();
        let report = SimReport {
            seed: cfg.seed,
            nodes: cfg.nodes,
            requests: u64::from(cfg.clients) * cfg.requests_per_client,
            ..SimReport::default()
        };
        let faulting = cfg.fault_share > 0.0;
        let obs = cfg.observers.on().then(|| {
            Observers::new(
                cfg.observers,
                cfg.seed,
                gw_cfg,
                cfg.loss,
                cfg.duplicate,
                cfg.delay_ms,
            )
        });
        let disk_rng = Rng(cfg.seed ^ 0xD15C_0F5E_ED5E_ED11);
        Self {
            cfg,
            gw_cfg,
            rng,
            now: 0,
            order: 0,
            queue: BTreeMap::new(),
            nodes,
            down: BTreeMap::new(),
            node_cfgs,
            clients,
            conns: BTreeMap::new(),
            next_conn: 1,
            blocked: BTreeSet::new(),
            faulting,
            plan: Vec::new(),
            armed: None,
            kinds: BTreeSet::new(),
            committed: BTreeMap::new(),
            leaders: BTreeMap::new(),
            pending_at_end: BTreeMap::new(),
            report,
            hash: 0xcbf2_9ce4_8422_2325,
            step: 0,
            clocks,
            disk_rng,
            lives: BTreeMap::new(),
            writers: BTreeMap::new(),
            snapshot_refs: BTreeMap::new(),
            obs,
        }
    }

    /// Node `id`'s clock now.
    fn local(&self, id: u32) -> u64 {
        let (rate, offset) = self.clocks.get(&id).copied().unwrap_or((1.0, 0));
        offset + (self.now as f64 * rate) as u64
    }

    fn at(&mut self, time: u64, ev: Ev) {
        self.order += 1;
        self.queue.insert((time, self.order), ev);
    }

    fn violation(&mut self, what: String) {
        if self.report.violations.len() < 50 {
            self.report.violations.push(what);
        }
    }

    // -------------------------------------------------------------- network

    fn send_peer(&mut self, from: u32, to: u32, msg: &Msg) {
        let bytes = msg.encode(from);
        let copies = if self.faulting && self.rng.chance(self.cfg.loss) {
            self.report.faults.lost += 1;
            0
        } else if self.faulting && self.rng.chance(self.cfg.duplicate) {
            self.report.faults.duplicated += 1;
            2
        } else {
            1
        };
        self.report.peer_messages += copies;
        self.report.peer_bytes += copies * bytes.len() as u64;
        for _ in 0..copies {
            let delay = self.rng.range(self.cfg.delay_ms.0, self.cfg.delay_ms.1);
            let ev = Ev::Peer {
                from,
                to,
                bytes: bytes.clone(),
            };
            self.at(self.now + delay, ev);
        }
    }

    /// Carries out a node's actions; client outputs are checked against the
    /// node's commit index first.
    fn act(&mut self, node: u32, actions: Vec<Action>) {
        let commit = self.nodes.get(&node).map_or(0, |n| n.commit_index());
        for a in actions {
            match a {
                Action::Send(to, msg) => self.send_peer(node, to, &msg),
                Action::Sync(job) => {
                    let (at, life) = self.disk(node);
                    // The bytes reach the file at once and are durable
                    // when the job is done: a crash between keeps any part.
                    let written = self
                        .nodes
                        .get_mut(&node)
                        .map_or(Ok(true), |n| job.write(n.storage_mut()));
                    if let Err(e) = written {
                        self.violation(format!("node {node}: {e}"));
                    }
                    self.at(at, Ev::Synced { node, life, job });
                }
                Action::Snapshot(job) => {
                    let (at, life) = self.disk(node);
                    self.at(at, Ev::Snapshot { node, life, job });
                }
                Action::Compact(job) => {
                    let (at, life) = self.disk(node);
                    self.at(at, Ev::Compact { node, life, job });
                }
                Action::Client { index, output } => {
                    self.report.outputs += 1;
                    if index > commit {
                        self.violation(format!(
                            "node {node} released an output of index {index} at commit {commit}"
                        ));
                    }
                    let conn = match &output {
                        Output::Send(c, _) | Output::Close(c) => *c,
                    };
                    if matches!(output, Output::Close(_)) {
                        if let Some(c) = self.conns.get_mut(&conn) {
                            c.open = false;
                        }
                    }
                    // Client links keep their order: one fixed delay.
                    self.at(self.now + 1, Ev::ToClient { conn, output });
                }
            }
        }
    }

    // -------------------------------------------------------------- checks

    /// Records each node's newly committed records and leadership, and
    /// checks them against what other nodes committed.
    fn observe(&mut self) {
        let ids: Vec<u32> = self.nodes.keys().copied().collect();
        for id in ids {
            let Some(n) = self.nodes.get_mut(&id) else {
                continue;
            };
            let recs = n.take_committed();
            let (role, term) = (n.role(), n.term());
            let failure = n.failure().map(str::to_string);
            for r in recs {
                match self.committed.get(&r.seq) {
                    Some(c) if *c != r => {
                        let what = format!("node {id} committed a different record at {}", r.seq);
                        self.violation(what);
                    }
                    Some(_) => {}
                    None => {
                        self.committed.insert(r.seq, r);
                    }
                }
            }
            if role == Role::Leader {
                match self.leaders.get(&term) {
                    Some(&l) if l != id => {
                        self.violation(format!("nodes {l} and {id} both lead term {term}"))
                    }
                    Some(_) => {}
                    None => {
                        self.leaders.insert(term, id);
                    }
                }
            }
            if let Some(f) = failure {
                self.violation(format!("node {id} stopped: {f}"));
                if let Some(n) = self.nodes.remove(&id) {
                    self.down.insert(id, n.into_storage());
                }
            }
        }
    }

    fn leader(&self) -> Option<u32> {
        // The leader of the highest term among live leaders.
        self.nodes
            .values()
            .filter(|n| n.role() == Role::Leader)
            .max_by_key(|n| n.term())
            .map(|n| n.id())
    }

    // -------------------------------------------------------------- faults

    fn crash(&mut self, id: u32) {
        let Some(n) = self.nodes.remove(&id) else {
            return;
        };
        let mut rng = Rng(self.rng.next());
        let image = n
            .storage()
            .crash(|_, unsynced| rng.range(0, unsynced as u64) as usize);
        drop(n);
        self.down.insert(id, image);
        let gone: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, c)| c.node == id && c.open)
            .map(|(k, _)| *k)
            .collect();
        for conn in gone {
            if let Some(c) = self.conns.get_mut(&conn) {
                c.open = false;
            }
            self.at(
                self.now + 1,
                Ev::ToClient {
                    conn,
                    output: Output::Close(conn),
                },
            );
        }
        if self.faulting {
            let back = self.rng.range(200, 800);
            self.at(self.now + back, Ev::Restart(id));
        }
    }

    fn restart(&mut self, id: u32) {
        let Some(storage) = self.down.remove(&id) else {
            return;
        };
        let Some(cfg) = self.node_cfgs.get(&id).cloned() else {
            return;
        };
        let t = self.local(id);
        match Node::recover(cfg, self.gw_cfg, storage, t) {
            Ok(n) => {
                self.nodes.insert(id, n);
                *self.lives.entry(id).or_default() += 1;
            }
            Err(e) => self.violation(format!("node {id} did not recover: {e}")),
        }
    }

    fn next_fault(&mut self) -> Fault {
        if self.plan.is_empty() {
            let mut p: Vec<Fault> = PHASES.iter().map(|&ph| Fault::LeaderCrash(ph)).collect();
            p.extend([
                Fault::FollowerCrash,
                Fault::FollowerCrash,
                Fault::IsolateLeader,
                Fault::Split,
            ]);
            // Fisher-Yates.
            for i in (1..p.len()).rev() {
                let j = self.rng.range(0, i as u64) as usize;
                p.swap(i, j);
            }
            self.plan = p;
        }
        self.plan.pop().unwrap_or(Fault::FollowerCrash)
    }

    fn inject(&mut self) {
        if !self.faulting {
            return;
        }
        let gap = self
            .rng
            .range(self.cfg.fault_gap_ms.0, self.cfg.fault_gap_ms.1);
        self.at(self.now + gap, Ev::Fault);
        // One fault at a time: wait while a node is down, the network is
        // split or a leader crash is waiting for its moment.
        if !self.down.is_empty() || !self.blocked.is_empty() || self.armed.is_some() {
            return;
        }
        match self.next_fault() {
            Fault::LeaderCrash(ph) => self.armed = Some(ph),
            Fault::FollowerCrash => {
                let leader = self.leader();
                let others: Vec<u32> = self
                    .nodes
                    .keys()
                    .copied()
                    .filter(|i| Some(*i) != leader)
                    .collect();
                if !others.is_empty() {
                    let i = others[self.rng.range(0, others.len() as u64 - 1) as usize];
                    self.report.faults.follower_crashes += 1;
                    self.kinds.insert(4);
                    self.crash(i);
                }
            }
            Fault::IsolateLeader => {
                // The leader and up to f - 1 followers: a minority.
                if let Some(l) = self.leader() {
                    let f = (self.cfg.nodes - 1) / 2;
                    let mut side = BTreeSet::from([l]);
                    let mut others: Vec<u32> = (1..=self.cfg.nodes).filter(|i| *i != l).collect();
                    let extra = self.rng.range(0, u64::from(f.saturating_sub(1))) as usize;
                    for _ in 0..extra.min(others.len()) {
                        let j = self.rng.range(0, others.len() as u64 - 1) as usize;
                        side.insert(others.swap_remove(j));
                    }
                    self.split(&side);
                    self.report.faults.partitions += 1;
                    self.kinds.insert(5);
                    let heal = self.rng.range(300, 900);
                    self.at(self.now + heal, Ev::Heal);
                }
            }
            Fault::Split => {
                // A random minority of followers (1 to f nodes).
                let leader = self.leader();
                let f = (self.cfg.nodes - 1) / 2;
                let mut others: Vec<u32> = (1..=self.cfg.nodes)
                    .filter(|i| Some(*i) != leader)
                    .collect();
                let size = self.rng.range(1, u64::from(f.max(1))) as usize;
                let mut side = BTreeSet::new();
                for _ in 0..size.min(others.len()) {
                    let j = self.rng.range(0, others.len() as u64 - 1) as usize;
                    side.insert(others.swap_remove(j));
                }
                self.split(&side);
                self.report.faults.partitions += 1;
                self.kinds.insert(6);
                let heal = self.rng.range(300, 900);
                self.at(self.now + heal, Ev::Heal);
            }
        }
    }

    /// Cuts every link between `side` and the other nodes.
    fn split(&mut self, side: &BTreeSet<u32>) {
        for a in 1..=self.cfg.nodes {
            for b in 1..=self.cfg.nodes {
                if side.contains(&a) != side.contains(&b) {
                    self.blocked.insert((a, b));
                }
            }
        }
    }

    /// Stops injecting faults: heals the network and restarts every node.
    fn stop_faults(&mut self) {
        self.faulting = false;
        self.armed = None;
        self.blocked.clear();
        let down: Vec<u32> = self.down.keys().copied().collect();
        for id in down {
            self.restart(id);
        }
        self.report.faults_end_ms = self.now;
        for c in &self.clients {
            if c.next_seq - 1 > c.answered {
                self.pending_at_end.insert(c.id, c.next_seq - 1);
            }
        }
    }

    // -------------------------------------------------------------- clients

    fn client_send(&mut self, k: usize, msg: &ClientMsg) {
        let c = &mut self.clients[k];
        let Some(conn) = c.conn else {
            return;
        };
        c.last_tx = self.now;
        let bytes = msg.encode();
        self.at(self.now + 1, Ev::ToNode { conn, bytes });
    }

    fn client_close(&mut self, k: usize, next_target: bool) {
        let c = &mut self.clients[k];
        let Some(conn) = c.conn.take() else {
            return;
        };
        c.logged_on = false;
        c.frames = FrameBuffer::default();
        c.retry_at = self.now + 10;
        if next_target {
            c.target = c.target % self.cfg.nodes + 1;
        }
        if let Some(info) = self.conns.get_mut(&conn) {
            info.open = false;
            let node = info.node;
            if let Some(n) = self.nodes.get_mut(&node) {
                n.on_disconnect(conn);
            }
        }
    }

    fn new_request(&mut self, k: usize) -> Request {
        let c = &mut self.clients[k];
        if !c.acked.is_empty() && c.rng.chance(0.3) {
            let i = c.rng.range(0, c.acked.len() as u64 - 1) as usize;
            let cl_ord_id = c.acked.swap_remove(i);
            return Request::Cancel { cl_ord_id };
        }
        let cl_ord_id = c.next_ord;
        c.next_ord += 1;
        let side = if c.rng.chance(0.5) {
            SIDE_BID
        } else {
            SIDE_ASK
        };
        let price = 95 + c.rng.range(0, 10) as i64;
        let quantity = c.rng.range(1, 10);
        Request::NewOrder {
            cl_ord_id,
            side,
            price,
            quantity,
        }
    }

    fn client_tick(&mut self, k: usize) {
        let hb = u64::from(self.cfg.client_heartbeat_ms);
        let now = self.now;
        let c = &self.clients[k];
        if c.conn.is_none() {
            if now < c.retry_at || c.done(self.cfg.requests_per_client) {
                return;
            }
            let (node, id) = (c.target, c.id);
            let conn = self.next_conn;
            self.next_conn += 1;
            self.conns.insert(
                conn,
                Conn {
                    client: id,
                    node,
                    open: true,
                },
            );
            let c = &mut self.clients[k];
            c.conn = Some(conn);
            c.opened = now;
            c.last_rx = now;
            let t = self.local(node);
            match self.nodes.get_mut(&node) {
                Some(n) => n.on_connect(conn, t),
                None => {
                    // Connection refused.
                    self.client_close(k, true);
                    return;
                }
            }
            let c = &self.clients[k];
            let logon = ClientMsg::Logon {
                client_id: c.id,
                next_seq: c.next_seq,
                last_received: c.reports.len() as u64,
                heartbeat_ms: self.cfg.client_heartbeat_ms,
            };
            self.client_send(k, &logon);
            return;
        }
        if now.saturating_sub(c.last_rx) > 3 * hb {
            self.client_close(k, true);
            return;
        }
        if !c.logged_on {
            return;
        }
        let quota = self.cfg.requests_per_client;
        let c = &self.clients[k];
        if now >= c.next_request_at
            && c.next_seq - 1 < quota
            && c.next_seq - 1 - c.answered < self.cfg.window
        {
            let c = &self.clients[k];
            let have = c.reports.len() as u64;
            let every = self.cfg.confirm_every;
            let request = if every > 0 && have >= c.confirmed + every {
                self.clients[k].confirmed = have;
                Request::Confirm { through: have }
            } else {
                self.new_request(k)
            };
            let pace = self.clients[k]
                .rng
                .range(self.cfg.pace_ms.0, self.cfg.pace_ms.1);
            let c = &mut self.clients[k];
            c.next_request_at = now + pace;
            let seq = c.next_seq;
            c.next_seq += 1;
            c.sent.insert(seq, request);
            c.sent_at.insert(seq, now);
            self.step += 1;
            c.ops.push((request, self.step, None));
            self.client_send(k, &ClientMsg::App { seq, request });
        }
        if now.saturating_sub(self.clients[k].last_tx) >= hb {
            self.client_send(k, &ClientMsg::Heartbeat);
        }
    }

    fn client_receive(&mut self, conn: ConnId, output: Output) {
        let Some(info) = self.conns.get(&conn).copied() else {
            return;
        };
        let k = (info.client - 1) as usize;
        if self.clients[k].conn != Some(conn) {
            return;
        }
        let bytes = match output {
            Output::Close(_) => {
                self.client_close(k, false);
                return;
            }
            Output::Send(_, b) => b,
        };
        self.clients[k].last_rx = self.now;
        self.clients[k].frames.push(&bytes);
        loop {
            let frame = match self.clients[k].frames.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => {
                    self.violation(format!("client {} got a bad frame: {e}", info.client));
                    break;
                }
            };
            let msg = match ServerMsg::decode(&frame) {
                Ok(m) => m,
                Err(e) => {
                    self.violation(format!("client {} got a bad message: {e}", info.client));
                    break;
                }
            };
            self.client_message(k, msg);
        }
    }

    fn client_message(&mut self, k: usize, msg: ServerMsg) {
        let id = self.clients[k].id;
        match msg {
            ServerMsg::LogonAck { next_expected, .. } => {
                let c = &mut self.clients[k];
                c.logged_on = true;
                if next_expected > c.next_seq {
                    let what = format!("client {id} told to resume beyond its requests");
                    self.violation(what);
                    return;
                }
                // No draw when the option is off, so such runs are unchanged.
                let all = self.cfg.resend_all > 0.0 && c.rng.chance(self.cfg.resend_all);
                let from = if all { 0 } else { next_expected };
                let resend: Vec<(u64, Request)> =
                    c.sent.range(from..).map(|(s, r)| (*s, *r)).collect();
                let below = resend.iter().filter(|(s, _)| *s < next_expected).count();
                self.report.duplicate_resends += below as u64;
                for (seq, request) in resend {
                    self.client_send(k, &ClientMsg::App { seq, request });
                }
            }
            ServerMsg::App { seq, report } => {
                let c = &mut self.clients[k];
                let have = c.reports.len() as u64;
                if seq <= have {
                    self.violation(format!("client {id} received report {seq} twice"));
                    return;
                }
                if seq > have + 1 {
                    self.violation(format!("client {id} missed report {}", have + 1));
                    return;
                }
                c.reports.push(report);
                if is_answer(&report) {
                    c.answered += 1;
                    let answered = c.answered;
                    self.step += 1;
                    if let Some(op) = c.ops.get_mut(answered as usize - 1) {
                        op.2 = Some(self.step);
                    }
                    c.sent.remove(&answered);
                    if let Some(t) = c.sent_at.remove(&answered) {
                        let latency = self.now.saturating_sub(t);
                        self.report.latency_ms.push(latency);
                    }
                    if let Report::Ack { cl_ord_id, .. } = report {
                        c.acked.push(cl_ord_id);
                    }
                }
            }
            ServerMsg::Heartbeat => {}
            ServerMsg::Logout {
                reason,
                leader_port,
                ..
            } => match reason {
                LogoutReason::NotLeader => {
                    let c = &mut self.clients[k];
                    c.target = if leader_port >= 7001 && leader_port <= 7000 + self.cfg.nodes as u16
                    {
                        u32::from(leader_port - 7000)
                    } else {
                        c.target % self.cfg.nodes + 1
                    };
                }
                LogoutReason::Timeout | LogoutReason::ClientRequest => {}
                other => self.violation(format!("client {id} logged out: {other:?}")),
            },
        }
    }

    // -------------------------------------------------------------- events

    fn deliver_to_node(&mut self, conn: ConnId, bytes: Vec<u8>) {
        let Some(info) = self.conns.get(&conn).copied() else {
            return;
        };
        if !info.open {
            return;
        }
        let id = info.node;
        let Some(n) = self.nodes.get(&id) else {
            return;
        };
        let leading = n.role() == Role::Leader;
        let before = n.last_index();
        if leading && self.armed == Some(Phase::BeforeAppend) {
            self.armed = None;
            self.report.faults.leader_crashes[0] += 1;
            self.kinds.insert(0);
            self.crash(id);
            return;
        }
        let t = self.local(id);
        let Some(n) = self.nodes.get_mut(&id) else {
            return;
        };
        let actions = n.on_data(conn, &bytes, t);
        let appended = n.last_index() > before;
        if leading && appended && self.armed == Some(Phase::AfterAppend) {
            self.armed = None;
            self.report.faults.leader_crashes[1] += 1;
            self.kinds.insert(1);
            self.observe();
            self.crash(id);
            return;
        }
        self.after_node(id, actions);
    }

    fn deliver_peer(&mut self, from: u32, to: u32, bytes: Vec<u8>) {
        if self.blocked.contains(&(from, to)) {
            return;
        }
        let Ok((sender, msg)) = Msg::decode(&bytes) else {
            self.violation(format!("message {from} -> {to} did not decode"));
            return;
        };
        let Some(n) = self.nodes.get(&to) else {
            return;
        };
        if matches!(msg, Msg::Install { .. }) {
            self.report.installs += 1;
        }
        if self.armed == Some(Phase::MajorityUnknown)
            && n.role() == Role::Leader
            && matches!(msg, Msg::AppendReply { ok: true, .. })
        {
            // Crash the leader if a majority holds its last record and it
            // has not yet heard so.
            let (last, term, commit) = (
                n.last_index(),
                n.record(n.last_index()).map(|r| r.term),
                n.commit_index(),
            );
            let holders = self
                .nodes
                .values()
                .filter(|m| m.durable_index() >= last && m.record(last).map(|r| r.term) == term)
                .count();
            if commit < last && holders > self.cfg.nodes as usize / 2 {
                self.armed = None;
                self.report.faults.leader_crashes[2] += 1;
                self.kinds.insert(2);
                self.crash(to);
                return;
            }
        }
        let t = self.local(to);
        let Some(n) = self.nodes.get_mut(&to) else {
            return;
        };
        let actions = n.on_message(sender, msg, t);
        self.after_node(to, actions);
    }

    /// When the disk finishes a job node `id` gives it now, and the life
    /// the node is in.
    fn disk(&mut self, id: u32) -> (u64, u64) {
        let range = if self.disk_rng.chance(self.cfg.sync_stall) {
            self.report.sync_stalls += 1;
            self.cfg.sync_stall_ms
        } else {
            self.cfg.sync_ms
        };
        let delay = self.disk_rng.range(range.0, range.1);
        let life = self.lives.get(&id).copied().unwrap_or(0);
        (self.now + delay, life)
    }

    /// The disk finished a snapshot's file: it is there as a whole, unless
    /// the node crashed since.
    fn snapshot_done(&mut self, id: u32, life: u64, job: &SnapshotJob<Request>) {
        let same = self.lives.get(&id).copied().unwrap_or(0) == life;
        let t = self.local(id);
        let Some(n) = self.nodes.get_mut(&id).filter(|_| same) else {
            self.report.syncs_void += 1;
            return;
        };
        self.report.snapshot_files += 1;
        let fresh = || (life, SnapshotWriter::new(GatewayConfig::default()));
        let writer = self.writers.entry(id).or_insert_with(fresh);
        if writer.0 != life {
            *writer = fresh();
        }
        let done = writer.1.write(job, n.storage_mut());
        let state = done.as_ref().map(|w| w.state().to_vec()).ok();
        let actions = n.on_snapshot_written(job, done, t);
        self.after_node(id, actions);
        if let Some(state) = state {
            self.check_snapshot(id, job.index(), &state);
        }
    }

    /// Removes the log files a snapshot covers, unless the node crashed
    /// since.
    fn compact(&mut self, id: u32, life: u64, job: &CompactJob) {
        if self.lives.get(&id).copied().unwrap_or(0) != life {
            return;
        }
        if let Some(n) = self.nodes.get_mut(&id) {
            if let Err(e) = job.run(n.storage_mut()) {
                n.on_compact_failed(&e.to_string());
            }
        }
    }

    /// The state built apart from the node must be, byte for byte, that of a
    /// gateway that applied the committed records.
    fn check_snapshot(&mut self, id: u32, index: u64, state: &[u8]) {
        let fresh = || (0, Gateway::new(GatewayConfig::default(), Exchange::new()));
        let at = self.snapshot_refs.entry(id).or_insert_with(fresh);
        if at.0 > index {
            *at = fresh();
        }
        let mut whole = true;
        while at.0 < index && whole {
            at.0 += 1;
            whole = self.committed.get(&at.0).is_some_and(|r| match r.request {
                Some(q) => at.1.apply_logged(r.client, r.client_seq, q).is_ok(),
                None => true,
            });
        }
        if !whole || at.1.encode_state() != state {
            self.violation(format!(
                "node {id}'s snapshot at {index} differs from the committed records"
            ));
        }
    }

    /// The disk finished a sync: the bytes the file held when it was asked
    /// for are durable, unless the node crashed or cut its log since.
    fn sync_done(&mut self, id: u32, life: u64, job: &SyncJob) {
        self.report.syncs += 1;
        let same = self.lives.get(&id).copied().unwrap_or(0) == life;
        let t = self.local(id);
        let Some(n) = self.nodes.get_mut(&id).filter(|_| same) else {
            self.report.syncs_void += 1;
            return;
        };
        if n.sync_is_current(job) {
            n.storage_mut().sync_to(&job.file, job.bytes);
        } else {
            self.report.syncs_void += 1;
        }
        let actions = n.on_synced(job, Ok(()), t);
        self.after_node(id, actions);
    }

    /// After a node's step: observe it, and if a crash after commit is
    /// armed and the step releases a report, crash the leader before it
    /// leaves.
    fn after_node(&mut self, id: u32, actions: Vec<Action>) {
        self.observe();
        let leading = self
            .nodes
            .get(&id)
            .is_some_and(|n| n.role() == Role::Leader);
        if leading
            && self.armed == Some(Phase::AfterCommit)
            && actions
                .iter()
                .any(|a| matches!(a, Action::Client { index, .. } if *index > 0))
        {
            self.armed = None;
            self.report.faults.leader_crashes[3] += 1;
            self.kinds.insert(3);
            self.crash(id);
            return;
        }
        self.act(id, actions);
    }

    fn tick(&mut self) {
        let ids: Vec<u32> = self.nodes.keys().copied().collect();
        for id in ids {
            let t = self.local(id);
            let Some(n) = self.nodes.get_mut(&id) else {
                continue;
            };
            let actions = n.on_tick(t);
            self.after_node(id, actions);
        }
        for k in 0..self.clients.len() {
            self.client_tick(k);
        }
        self.at(self.now + self.cfg.tick_ms, Ev::Tick);
    }

    fn hash_event(&mut self, ev: &Ev) {
        let mut h = self.hash;
        fnv(&mut h, &self.now.to_le_bytes());
        match ev {
            Ev::Tick => fnv(&mut h, b"t"),
            Ev::Peer { from, to, bytes } => {
                fnv(&mut h, &[b'p', *from as u8, *to as u8]);
                fnv(&mut h, bytes);
            }
            Ev::ToNode { conn, bytes } => {
                fnv(&mut h, &conn.to_le_bytes());
                fnv(&mut h, bytes);
            }
            Ev::ToClient { conn, output } => {
                fnv(&mut h, &conn.to_le_bytes());
                if let Output::Send(_, b) = output {
                    fnv(&mut h, b);
                }
            }
            Ev::Fault => fnv(&mut h, b"f"),
            Ev::Restart(i) => fnv(&mut h, &[b'r', *i as u8]),
            Ev::Heal => fnv(&mut h, b"h"),
            Ev::Synced { node, life, job } => {
                fnv(&mut h, &[b's', *node as u8]);
                fnv(&mut h, &life.to_le_bytes());
                fnv(&mut h, &job.through.to_le_bytes());
            }
            Ev::Snapshot { node, life, job } => {
                fnv(&mut h, &[b'n', *node as u8]);
                fnv(&mut h, &life.to_le_bytes());
                fnv(&mut h, &job.index().to_le_bytes());
            }
            Ev::Compact { node, life, .. } => {
                fnv(&mut h, &[b'c', *node as u8]);
                fnv(&mut h, &life.to_le_bytes());
            }
        }
        self.hash = h;
    }

    fn all_done(&self) -> bool {
        self.clients
            .iter()
            .all(|c| c.done(self.cfg.requests_per_client))
    }

    fn answered(&self) -> u64 {
        self.clients.iter().map(|c| c.answered).sum()
    }

    fn run(mut self) -> SimReport {
        self.at(0, Ev::Tick);
        if self.faulting {
            let first = self
                .rng
                .range(self.cfg.fault_gap_ms.0, self.cfg.fault_gap_ms.1);
            self.at(first, Ev::Fault);
        } else {
            self.report.faults_end_ms = 0;
        }
        let total = self.report.requests;
        let settle = 4 * self.cfg.election_max_ms + 500;
        let mut done_at: Option<u64> = None;
        while let Some(((time, _), ev)) = self.queue.pop_first() {
            self.now = time;
            self.report.events += 1;
            self.hash_event(&ev);
            match ev {
                Ev::Tick => self.tick(),
                Ev::Peer { from, to, bytes } => self.deliver_peer(from, to, bytes),
                Ev::ToNode { conn, bytes } => self.deliver_to_node(conn, bytes),
                Ev::ToClient { conn, output } => self.client_receive(conn, output),
                Ev::Fault => self.inject(),
                Ev::Restart(id) => {
                    if self.faulting {
                        self.restart(id);
                    }
                }
                Ev::Heal => self.blocked.clear(),
                Ev::Synced { node, life, job } => self.sync_done(node, life, &job),
                Ev::Snapshot { node, life, job } => self.snapshot_done(node, life, &job),
                Ev::Compact { node, life, job } => self.compact(node, life, &job),
            }
            if let Some(o) = self.obs.as_mut() {
                o.advance(self.now, self.faulting, &self.committed);
            }
            if self.faulting
                && (self.kinds.len() == 7
                    || self.answered() as f64 >= self.cfg.fault_share * total as f64
                    || self.now >= self.cfg.fault_max_ms)
            {
                self.stop_faults();
            }
            if !self.faulting {
                let since = self.now - self.report.faults_end_ms;
                if self.report.leader_after_ms.is_none() {
                    let working = self.nodes.values().any(|n| {
                        n.role() == Role::Leader
                            && n.record(n.commit_index()).map(|r| r.term) == Some(n.term())
                    });
                    if working {
                        self.report.leader_after_ms = Some(since);
                    }
                }
                if self.report.pending_after_ms.is_none()
                    && self.clients.iter().all(|c| {
                        self.pending_at_end
                            .get(&c.id)
                            .is_none_or(|&upto| c.answered >= upto)
                    })
                {
                    self.report.pending_after_ms = Some(since);
                }
            }
            if done_at.is_none() && !self.faulting && self.all_done() {
                done_at = Some(self.now);
            }
            if done_at.is_some_and(|t| self.now >= t + settle) {
                break;
            }
            if self.now >= self.cfg.deadline_ms || self.report.events >= self.cfg.max_events {
                self.violation(format!(
                    "clients not done by {} ms, {} events ({} of {total} answered)",
                    self.now,
                    self.report.events,
                    self.answered()
                ));
                break;
            }
        }
        self.finish()
    }

    /// The checks on the final state.
    fn finish(mut self) -> SimReport {
        self.report.end_ms = self.now;
        self.report.answered = self.answered();
        self.report.history_hash = self.hash;
        self.report.leader_terms = self.leaders.len() as u64;
        // First, so that it runs whatever the checks below find.
        self.check_history();
        let limit = self.cfg.election_max_ms;
        if let Some(t) = self.report.leader_after_ms {
            if t > 10 * limit {
                self.violation(format!("a leader worked {t} ms after the faults stopped"));
            }
        }
        if let Some(t) = self.report.pending_after_ms {
            if t > 20 * limit {
                self.violation(format!("pending requests answered {t} ms after the faults"));
            }
        }
        // Every node at the same commit index, with that state applied.
        let commits: BTreeSet<(u64, u64)> = self
            .nodes
            .values()
            .map(|n| (n.commit_index(), n.applied_index()))
            .collect();
        if self.nodes.len() != self.cfg.nodes as usize || commits.len() != 1 {
            self.violation(format!(
                "nodes did not converge: {} live, (commit, applied) {commits:?}",
                self.nodes.len()
            ));
        }
        let commit = commits.iter().map(|c| c.0).max().unwrap_or(0);
        self.report.committed = commit;
        // The committed log as observed, replayed into one gateway.
        let mut reference = Gateway::new(self.gw_cfg, Exchange::new());
        let mut seen = BTreeSet::new();
        let mut numbers: BTreeMap<u32, Vec<u64>> = BTreeMap::new();
        for i in 1..=commit {
            let Some(r) = self.committed.get(&i).copied() else {
                self.violation(format!("committed record {i} was never observed"));
                return self.report;
            };
            let Some(request) = r.request else {
                continue;
            };
            numbers.entry(r.client).or_default().push(r.client_seq);
            if !seen.insert((r.client, r.client_seq)) {
                self.violation(format!(
                    "request {} of client {} committed twice",
                    r.client_seq, r.client
                ));
            }
            if let Err(why) = reference.apply_logged(r.client, r.client_seq, request) {
                self.violation(format!("committed record {i} does not apply: {why}"));
                return self.report;
            }
        }
        let want = state_hash(&reference);
        if let Some(mut o) = self.obs.take() {
            o.settle(self.now, &self.committed, OBSERVER_SETTLE_MS);
            for v in o.check(commit, reference.exchange().book(), want) {
                self.violation(v);
            }
            self.report.observers = Some(o.report().clone());
        }
        let bad: Vec<u32> = self
            .nodes
            .values()
            .filter(|n| state_hash(n.gateway()) != want)
            .map(|n| n.id())
            .collect();
        if !bad.is_empty() {
            self.violation(format!(
                "nodes {bad:?} differ from the committed log's state"
            ));
        }
        for c in &self.clients {
            // Request numbers 1, 2, ... in the log, each once, covering
            // every answered request.
            let got = numbers.get(&c.id).map_or(&[][..], |v| v.as_slice());
            let in_order = got.iter().enumerate().all(|(i, &n)| n == i as u64 + 1);
            if !in_order || (got.len() as u64) < c.answered {
                self.report.violations.push(format!(
                    "client {}: {} answered, log holds numbers {:?}..",
                    c.id,
                    c.answered,
                    &got[..got.len().min(5)]
                ));
            }
            // Every report was compared with the model above; here those the
            // server still has.
            let last = reference.session(c.id).map_or(0, |s| s.1);
            let n = c.reports.len();
            let kept = reference.reports_after(c.id, 0);
            let same =
                |(i, r): (u64, Report)| c.reports.get(i as usize - 1).is_none_or(|x| *x == r);
            if n as u64 > last || !kept.into_iter().all(same) {
                let mut what = format!("client {} received reports not in the log", c.id);
                let _ = write!(what, " ({n} received, {last} in the log)");
                self.report.violations.push(what);
            }
            if !c.done(self.cfg.requests_per_client) {
                self.report
                    .violations
                    .push(format!("client {} answered {}", c.id, c.answered));
            }
        }
        self.report
    }

    /// Builds the clients' history and checks it for linearizability.
    fn check_history(&mut self) {
        let mut h = History::default();
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        for c in &self.clients {
            for (request, invoked, answered) in &c.ops {
                fnv(
                    &mut digest,
                    format!("{} {request:?} {invoked} {answered:?}", c.id).as_bytes(),
                );
                if let Some(answered) = *answered {
                    h.ops.push(Operation {
                        client: c.id,
                        request: *request,
                        invoked: *invoked,
                        answered,
                    });
                }
            }
            for r in &c.reports {
                fnv(&mut digest, format!("{} {r:?}", c.id).as_bytes());
            }
            h.reports.insert(c.id, c.reports.clone());
        }
        self.report.history_digest = digest;
        if self.cfg.check_history {
            let started = std::time::Instant::now();
            match linearizability::check(&h, self.cfg.history_limit) {
                Ok(stats) => {
                    self.report.check_applied = stats.applied;
                    self.report.check_backtracks = stats.backtracks;
                }
                Err(why) => self
                    .report
                    .violations
                    .push(format!("client history not linearizable: {why}")),
            }
            self.report.check_us = started.elapsed().as_micros() as u64;
        }
        self.report.history = h;
    }
}

/// Runs one simulation.
pub fn run(cfg: SimConfig) -> SimReport {
    Sim::new(cfg).run()
}
