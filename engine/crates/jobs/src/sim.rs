//! A seeded simulation of the whole scheduler on one thread: a cluster of
//! nodes with their logs on simulated disks, workers and drivers with
//! sessions to them, and faults in all of them. Nodes crash and come back,
//! the network between them loses, repeats and reorders messages and splits;
//! workers crash, stall for longer than their lease, or give wrong results;
//! drivers start again without their memory. The same seed gives the same
//! run.
//!
//! At the end every committed request is applied again and checked against
//! the rules by [`Audit`], and the outcomes against the right results.

use std::collections::{BTreeMap, BTreeSet};

use sentinel_gateway::consensus::{NodeConfig, PeerMsg, Replicated, Role, Step};
use sentinel_gateway::follow::Event;
use sentinel_gateway::gateway::{ConnId, GatewayConfig, Output};
use sentinel_gateway::machine::Machine;
use sentinel_gateway::snapshot::Enc;
use sentinel_gateway::storage::MemStorage;
use sentinel_gateway::wal::{LogRecord, SyncPolicy};
use sha2::{Digest, Sha256};

use crate::audit::{Audit, Counts};
use crate::driver::{Driver, NewJob, Outcome};
use crate::table::{Hash, JobRequest, JobState, JobTable, Needs};
use crate::worker::{Work, Worker};
use crate::Session;

#[derive(Clone, Copy, Debug)]
pub struct SimConfig {
    pub seed: u64,
    pub nodes: u32,
    pub workers: u32,
    pub drivers: u32,
    pub jobs_per_driver: u32,
    /// Share of the jobs that two workers must agree on.
    pub repeated: f64,
    /// Workers, the first ones, that give wrong results for every job.
    pub liars: u32,
    pub policy: SyncPolicy,
    pub faults: bool,
    pub loss: f64,
    pub duplicate: f64,
    pub delay_ms: (u64, u64),
    pub lease_ms: u64,
    pub limit_ms: u64,
}

impl SimConfig {
    pub fn new(seed: u64, nodes: u32) -> Self {
        Self {
            seed,
            nodes,
            workers: 5,
            drivers: 2,
            jobs_per_driver: 60,
            repeated: 0.2,
            liars: 0,
            policy: SyncPolicy::Always,
            faults: true,
            loss: 0.05,
            duplicate: 0.02,
            delay_ms: (1, 10),
            lease_ms: 800,
            limit_ms: 300_000,
        }
    }
}

/// Faults that happened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Faults {
    pub leader_crashes: u64,
    pub follower_crashes: u64,
    pub partitions: u64,
    pub worker_crashes: u64,
    pub worker_stalls: u64,
    pub driver_restarts: u64,
    pub lost: u64,
    pub duplicated: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub seed: u64,
    pub end_ms: u64,
    pub records: u64,
    pub faults: Faults,
    pub counts: Counts,
    /// Jobs whose accepted result is wrong.
    pub wrong: u64,
    /// Liars whose word was compared with another worker's, and those of
    /// them that were excluded.
    pub liars_compared: u64,
    pub liars_excluded: u64,
    /// Hash of every committed request and of the end state.
    pub history: u64,
    pub violations: Vec<String>,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
    fn chance(&mut self, p: f64) -> bool {
        ((self.next() >> 11) as f64 / (1u64 << 53) as f64) < p
    }
}

enum Ev {
    Peer {
        from: u32,
        to: u32,
        bytes: Vec<u8>,
    },
    ToNode {
        conn: ConnId,
        bytes: Vec<u8>,
    },
    ToProc {
        conn: ConnId,
        output: Output,
    },
    NodeTick(u32),
    ProcTick(u32),
    /// A job's process ends in this life of the worker.
    JobEnd {
        proc: u32,
        life: u64,
        lease: u64,
        result: Option<Hash>,
    },
    RestartNode(u32),
    RestartProc(u32),
    Heal,
    Fault,
}

enum Part {
    Worker(Worker),
    Driver(Driver),
}

/// A worker's or a driver's process.
struct Proc {
    part: Part,
    session: Session,
    conn: Option<ConnId>,
    /// Which start of the process this is.
    life: u64,
    down: bool,
    /// It does nothing until then.
    stalled_until: u64,
    retry_at: u64,
    target: u32,
    quit: bool,
}

struct Conn {
    node: u32,
    proc: u32,
    open: bool,
    /// Bytes keep their order in each direction.
    last_to_node: u64,
    last_to_proc: u64,
}

const WORKER_IDS: u32 = 100;
const HEARTBEAT_MS: u32 = 300;
const NODE_TICK_MS: u64 = 10;
const PROC_TICK_MS: u64 = 10;
const OFFER: Needs = Needs {
    cpus: 4,
    gpus: 1,
    memory_mb: 4_000,
};

/// The right result of a job.
pub fn right_result(spec: &Hash) -> Hash {
    Sha256::new_with_prefix(b"result")
        .chain_update(spec)
        .finalize()
        .into()
}

fn wrong_result(spec: &Hash, worker: u32) -> Hash {
    Sha256::new_with_prefix(b"wrong")
        .chain_update(worker.to_le_bytes())
        .chain_update(spec)
        .finalize()
        .into()
}

struct Sim {
    cfg: SimConfig,
    rng: Rng,
    now: u64,
    order: u64,
    queue: BTreeMap<(u64, u64), Ev>,
    nodes: BTreeMap<u32, Replicated<MemStorage, JobTable>>,
    disks: BTreeMap<u32, MemStorage>,
    procs: BTreeMap<u32, Proc>,
    jobs: BTreeMap<u32, Vec<NewJob>>,
    conns: BTreeMap<ConnId, Conn>,
    next_conn: ConnId,
    cut_off: BTreeSet<u32>,
    faulting: bool,
    committed: BTreeMap<u64, LogRecord<JobRequest>>,
    report: Report,
}

fn node_config(cfg: &SimConfig, id: u32) -> NodeConfig {
    let mut c = NodeConfig::new(id, (1..=cfg.nodes).collect());
    c.policy = cfg.policy;
    c.snapshot_every = 200;
    c.segment_bytes = 16 << 10;
    c.keep_committed = true;
    c.seed = cfg.seed.wrapping_mul(31) ^ u64::from(id);
    c.order_ports = (1..=cfg.nodes).map(|i| (i, 7000 + i as u16)).collect();
    c
}

impl Sim {
    fn new(cfg: SimConfig) -> Self {
        let mut rng = Rng(cfg.seed ^ 0x10B5_0F5E_9E0C_E550);
        let mut jobs = BTreeMap::new();
        for d in 1..=cfg.drivers {
            let list: Vec<NewJob> = (0..cfg.jobs_per_driver)
                .map(|i| NewJob {
                    spec: Sha256::digest([d.to_le_bytes(), i.to_le_bytes()].concat()).into(),
                    needs: Needs {
                        cpus: rng.range(1, 3) as u16,
                        gpus: u16::from(rng.chance(0.1)),
                        memory_mb: rng.range(100, 1_500) as u32,
                    },
                    copies: if rng.chance(cfg.repeated) { 2 } else { 1 },
                    tries: u8::MAX,
                })
                .collect();
            jobs.insert(d, list);
        }
        let mut sim = Self {
            cfg,
            rng,
            now: 0,
            order: 0,
            queue: BTreeMap::new(),
            nodes: BTreeMap::new(),
            disks: (1..=cfg.nodes).map(|i| (i, MemStorage::new())).collect(),
            procs: BTreeMap::new(),
            jobs,
            conns: BTreeMap::new(),
            next_conn: 0,
            cut_off: BTreeSet::new(),
            faulting: cfg.faults,
            committed: BTreeMap::new(),
            report: Report {
                seed: cfg.seed,
                ..Report::default()
            },
        };
        for id in 1..=cfg.nodes {
            sim.start_node(id);
            sim.at(NODE_TICK_MS, Ev::NodeTick(id));
        }
        let workers = (0..cfg.workers).map(|i| WORKER_IDS + i);
        for id in (1..=cfg.drivers).chain(workers) {
            sim.start_proc(id, 0);
            sim.at(PROC_TICK_MS, Ev::ProcTick(id));
        }
        if cfg.faults {
            sim.at(500, Ev::Fault);
        }
        sim
    }

    fn at(&mut self, time: u64, ev: Ev) {
        self.order += 1;
        self.queue.insert((time, self.order), ev);
    }

    fn violation(&mut self, what: String) {
        if self.report.violations.len() < 20 {
            let what = format!("{} ms: {what}", self.now);
            self.report.violations.push(what);
        }
    }

    // --------------------------------------------------------- processes

    fn start_node(&mut self, id: u32) {
        let Some(disk) = self.disks.remove(&id) else {
            return;
        };
        let cfg = node_config(&self.cfg, id);
        match Replicated::recover(cfg, GatewayConfig::default(), disk, self.now) {
            Ok(n) => {
                self.nodes.insert(id, n);
            }
            Err(e) => self.violation(format!("node {id} did not recover: {e}")),
        }
    }

    fn start_proc(&mut self, id: u32, life: u64) {
        let part = match self.jobs.get(&id) {
            Some(jobs) => Part::Driver(Driver::new(jobs.clone(), self.cfg.lease_ms, self.now)),
            None => Part::Worker(Worker::new(OFFER, life << 32, self.cfg.lease_ms / 4)),
        };
        let mut p = Proc {
            part,
            session: Session::new(id, HEARTBEAT_MS),
            conn: None,
            life,
            down: false,
            stalled_until: 0,
            retry_at: 0,
            target: 1 + id % self.cfg.nodes,
            quit: false,
        };
        if let Part::Worker(w) = &mut p.part {
            if let Work::Send(r) = w.start(self.now) {
                p.session.send(r, self.now);
            }
        }
        self.procs.insert(id, p);
    }

    fn crash_node(&mut self, id: u32) {
        let Some(n) = self.nodes.remove(&id) else {
            return;
        };
        let mut rng = Rng(self.rng.next());
        let image = n
            .storage()
            .crash(|_, unsynced| rng.range(0, unsynced as u64) as usize);
        self.disks.insert(id, image);
        self.close_all(|c| c.node == id);
        let back = self.rng.range(200, 800);
        self.at(self.now + back, Ev::RestartNode(id));
    }

    fn crash_proc(&mut self, id: u32) {
        if let Some(p) = self.procs.get_mut(&id) {
            p.down = true;
            p.conn = None;
        }
        self.close_all(|c| c.proc == id);
        let back = self.rng.range(100, 2_000);
        self.at(self.now + back, Ev::RestartProc(id));
    }

    /// Closes connections at both ends: the node sees it now, the process
    /// when it next looks.
    fn close_all(&mut self, which: impl Fn(&Conn) -> bool) {
        let ids: Vec<ConnId> = self
            .conns
            .iter()
            .filter(|(_, c)| c.open && which(c))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.close(id);
        }
    }

    fn close(&mut self, conn: ConnId) {
        let Some(c) = self.conns.get_mut(&conn).filter(|c| c.open) else {
            return;
        };
        c.open = false;
        let (node, proc) = (c.node, c.proc);
        if let Some(n) = self.nodes.get_mut(&node) {
            n.on_disconnect(conn);
        }
        if let Some(p) = self.procs.get_mut(&proc).filter(|p| p.conn == Some(conn)) {
            p.conn = None;
            p.session.closed();
            p.retry_at = self.now + 50;
        }
    }

    // ------------------------------------------------------------ network

    fn act(&mut self, node: u32, steps: Vec<Step<JobRequest>>) {
        for s in steps {
            match s {
                Step::Send(to, msg) => {
                    if self.cut_off.contains(&node) != self.cut_off.contains(&to) {
                        continue;
                    }
                    let copies = if self.faulting && self.rng.chance(self.cfg.loss) {
                        self.report.faults.lost += 1;
                        0
                    } else if self.faulting && self.rng.chance(self.cfg.duplicate) {
                        self.report.faults.duplicated += 1;
                        2
                    } else {
                        1
                    };
                    let bytes = msg.encode(node);
                    for _ in 0..copies {
                        let d = self.rng.range(self.cfg.delay_ms.0, self.cfg.delay_ms.1);
                        let bytes = bytes.clone();
                        let from = node;
                        self.at(self.now + d, Ev::Peer { from, to, bytes });
                    }
                }
                Step::Client { output, .. } => {
                    let conn = match &output {
                        Output::Send(c, _) | Output::Close(c) => *c,
                    };
                    let d = self.rng.range(1, 5);
                    if let Some(c) = self.conns.get_mut(&conn) {
                        let at = c.last_to_proc.max(self.now + d);
                        c.last_to_proc = at;
                        self.at(at, Ev::ToProc { conn, output });
                    }
                }
                Step::Sync(_) | Step::Snapshot(_) | Step::Compact(_) => {}
            }
        }
        self.collect(node);
    }

    fn collect(&mut self, id: u32) {
        let Some(n) = self.nodes.get_mut(&id) else {
            return;
        };
        let (new, failure) = (n.take_committed(), n.failure().map(str::to_string));
        for r in new {
            match self.committed.get(&r.seq) {
                Some(c) if *c != r => {
                    self.violation(format!("two different records committed at {}", r.seq));
                }
                Some(_) => {}
                None => {
                    self.committed.insert(r.seq, r);
                }
            }
        }
        if let Some(f) = failure {
            self.violation(format!("node {id} stopped: {f}"));
            self.nodes.remove(&id);
        }
    }

    fn send_node(&mut self, conn: ConnId, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        let d = self.rng.range(1, 5);
        if let Some(c) = self.conns.get_mut(&conn).filter(|c| c.open) {
            let at = c.last_to_node.max(self.now + d);
            c.last_to_node = at;
            self.at(at, Ev::ToNode { conn, bytes });
        }
    }

    // ---------------------------------------------------------- processes

    fn proc_tick(&mut self, id: u32) {
        let (now, nodes) = (self.now, self.cfg.nodes);
        let Some(p) = self.procs.get_mut(&id) else {
            return;
        };
        if p.down || p.quit || now < p.stalled_until {
            return;
        }
        let Some(conn) = p.conn else {
            if now < p.retry_at {
                return;
            }
            p.retry_at = now + 50;
            let node = p.target;
            // Unless a node names the leader, the next attempt tries the
            // next one.
            p.target = 1 + p.target % nodes;
            let Some(n) = self.nodes.get_mut(&node) else {
                return;
            };
            self.next_conn += 1;
            let conn = self.next_conn;
            n.on_connect(conn, now);
            p.conn = Some(conn);
            let hello = p.session.open(now);
            self.conns.insert(
                conn,
                Conn {
                    node,
                    proc: id,
                    open: true,
                    last_to_node: 0,
                    last_to_proc: 0,
                },
            );
            self.send_node(conn, hello);
            return;
        };
        let mut out = Vec::new();
        match p.session.on_tick(now) {
            Some(b) => out.extend(b),
            None => {
                self.close(conn);
                return;
            }
        }
        if p.session.up() {
            let requests = match &mut p.part {
                Part::Worker(w) => w.on_tick(now).into_iter().collect(),
                Part::Driver(d) => d.on_tick(now).into_iter().map(Work::Send).collect(),
            };
            let requests: Vec<Work> = requests;
            for r in requests {
                if let Work::Send(r) = r {
                    out.extend(p.session.send(r, now));
                }
            }
        }
        self.send_node(conn, out);
    }

    fn deliver(&mut self, conn: ConnId, output: Output) {
        let Some(c) = self.conns.get(&conn) else {
            return;
        };
        let id = c.proc;
        let Some(p) = self.procs.get_mut(&id).filter(|p| p.conn == Some(conn)) else {
            return;
        };
        if self.now < p.stalled_until {
            // It waits in the socket; the order is kept by the queue.
            let at = p.stalled_until;
            return self.at(at, Ev::ToProc { conn, output });
        }
        let Output::Send(_, bytes) = output else {
            return self.close(conn);
        };
        let (events, mut out) = p.session.on_data(&bytes, self.now);
        let mut works = Vec::new();
        let mut down = false;
        for e in events {
            match e {
                Event::Up => {}
                Event::Report(r) => match &mut p.part {
                    Part::Worker(w) => works.extend(w.on_report(r, self.now)),
                    Part::Driver(d) => d.on_report(r, self.now),
                },
                Event::Down(leader) => {
                    if let Some(port) = leader {
                        p.target = u32::from(port - 7000);
                    }
                    down = true;
                }
            }
        }
        let mut starts = Vec::new();
        for w in works {
            match w {
                Work::Send(r) => out.extend(p.session.send(r, self.now)),
                Work::Start { lease, spec, .. } => starts.push((lease, spec)),
                // The process ends; what it would have said is ignored by
                // the worker itself.
                Work::Stop(_) => {}
                Work::Quit => p.quit = true,
            }
        }
        let life = p.life;
        for (lease, spec) in starts {
            let took = self.rng.range(20, 600);
            let fails = self.faulting && self.rng.chance(0.03);
            let result = if fails {
                None
            } else if id < WORKER_IDS + self.cfg.liars {
                Some(wrong_result(&spec, id))
            } else {
                Some(right_result(&spec))
            };
            let end = Ev::JobEnd {
                proc: id,
                life,
                lease,
                result,
            };
            self.at(self.now + took, end);
        }
        self.send_node(conn, out);
        if down {
            self.close(conn);
        }
    }

    fn job_end(&mut self, id: u32, life: u64, lease: u64, result: Option<Hash>) {
        let Some(p) = self
            .procs
            .get_mut(&id)
            .filter(|p| p.life == life && !p.down)
        else {
            return;
        };
        if self.now < p.stalled_until {
            let at = p.stalled_until;
            let end = Ev::JobEnd {
                proc: id,
                life,
                lease,
                result,
            };
            return self.at(at, end);
        }
        let Part::Worker(w) = &mut p.part else { return };
        if let Some(Work::Send(r)) = w.on_finished(lease, result, self.now) {
            let bytes = p.session.send(r, self.now);
            if let Some(c) = p.conn {
                self.send_node(c, bytes);
            }
        }
    }

    // ------------------------------------------------------------- faults

    fn leader(&self) -> Option<u32> {
        let leads = self.nodes.values().filter(|n| n.role() == Role::Leader);
        leads.max_by_key(|n| n.term()).map(|n| n.id())
    }

    fn fault(&mut self) {
        if !self.faulting {
            return;
        }
        let gap = self.rng.range(150, 700);
        self.at(self.now + gap, Ev::Fault);
        let workers: Vec<u32> = (0..self.cfg.workers).map(|i| WORKER_IDS + i).collect();
        let up = |s: &Self, id: u32| s.procs.get(&id).is_some_and(|p| !p.down && !p.quit);
        match self.rng.range(0, 6) {
            // One node fault at a time, so that a majority remains.
            0 | 1 if self.nodes.len() as u32 == self.cfg.nodes && self.cut_off.is_empty() => {
                let leader = self.leader();
                let hit_leader = self.rng.chance(0.6);
                let pick: Vec<u32> = self
                    .nodes
                    .keys()
                    .copied()
                    .filter(|n| (Some(*n) == leader) == hit_leader)
                    .collect();
                if pick.is_empty() {
                    return;
                }
                let id = pick[self.rng.range(0, pick.len() as u64 - 1) as usize];
                if hit_leader {
                    self.report.faults.leader_crashes += 1;
                } else {
                    self.report.faults.follower_crashes += 1;
                }
                self.crash_node(id);
            }
            2 if self.nodes.len() as u32 == self.cfg.nodes && self.cut_off.is_empty() => {
                let id = match self.leader() {
                    Some(l) if self.rng.chance(0.7) => l,
                    _ => self.rng.range(1, u64::from(self.cfg.nodes)) as u32,
                };
                self.cut_off.insert(id);
                self.report.faults.partitions += 1;
                let heal = self.rng.range(300, 1_500);
                self.at(self.now + heal, Ev::Heal);
            }
            3 | 4 => {
                let id = workers[self.rng.range(0, workers.len() as u64 - 1) as usize];
                if up(self, id) {
                    self.report.faults.worker_crashes += 1;
                    self.crash_proc(id);
                }
            }
            5 => {
                let id = workers[self.rng.range(0, workers.len() as u64 - 1) as usize];
                let until = self.now + self.rng.range(200, 4 * self.cfg.lease_ms);
                if up(self, id) {
                    self.report.faults.worker_stalls += 1;
                    if let Some(p) = self.procs.get_mut(&id) {
                        p.stalled_until = until;
                    }
                }
            }
            _ => {
                let id = self.rng.range(1, u64::from(self.cfg.drivers)) as u32;
                if up(self, id) {
                    self.report.faults.driver_restarts += 1;
                    self.crash_proc(id);
                }
            }
        }
    }

    // ---------------------------------------------------------------- run

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Peer { from, to, bytes } => {
                let Some(n) = self.nodes.get_mut(&to) else {
                    return;
                };
                match PeerMsg::decode(&bytes) {
                    Ok((_, msg)) => {
                        let steps = n.on_message(from, msg, self.now);
                        self.act(to, steps);
                    }
                    Err(e) => self.violation(format!("message did not decode: {e}")),
                }
            }
            Ev::ToNode { conn, bytes } => {
                let Some(c) = self.conns.get(&conn).filter(|c| c.open) else {
                    return;
                };
                let id = c.node;
                if let Some(n) = self.nodes.get_mut(&id) {
                    let steps = n.on_data(conn, &bytes, self.now);
                    let state = n.gateway().machine().check();
                    self.act(id, steps);
                    if let Err(e) = state {
                        self.violation(format!("node {id}: {e}"));
                    }
                }
            }
            Ev::ToProc { conn, output } => self.deliver(conn, output),
            Ev::NodeTick(id) => {
                self.at(self.now + NODE_TICK_MS, Ev::NodeTick(id));
                if let Some(n) = self.nodes.get_mut(&id) {
                    let steps = n.on_tick(self.now);
                    self.act(id, steps);
                }
            }
            Ev::ProcTick(id) => {
                self.at(self.now + PROC_TICK_MS, Ev::ProcTick(id));
                self.proc_tick(id);
            }
            Ev::JobEnd {
                proc,
                life,
                lease,
                result,
            } => self.job_end(proc, life, lease, result),
            Ev::RestartNode(id) => self.start_node(id),
            Ev::RestartProc(id) => {
                let life = self.procs.get(&id).map_or(0, |p| p.life);
                self.start_proc(id, life + 1);
            }
            Ev::Heal => self.cut_off.clear(),
            Ev::Fault => self.fault(),
        }
    }

    fn step(&mut self) -> bool {
        let Some(((t, _), ev)) = self.queue.pop_first() else {
            return false;
        };
        self.now = t;
        self.handle(ev);
        true
    }

    fn drivers_finished(&self) -> bool {
        self.jobs.keys().all(|d| {
            self.procs
                .get(d)
                .is_some_and(|p| !p.down && matches!(&p.part, Part::Driver(d) if d.finished()))
        })
    }

    /// Every node is up and holds every committed record applied.
    fn nodes_agree(&self) -> bool {
        let last = self.committed.keys().next_back().copied().unwrap_or(0);
        let all = self.nodes.values();
        self.nodes.len() as u32 == self.cfg.nodes
            && all.clone().all(|n| n.applied_index() == n.commit_index())
            && all.clone().all(|n| n.commit_index() == last)
    }

    fn run(mut self) -> Report {
        while !self.drivers_finished() {
            if self.now > self.cfg.limit_ms || !self.step() {
                self.violation("the jobs did not finish in time".into());
                return self.report;
            }
        }
        self.faulting = false;
        self.report.end_ms = self.now;
        // The processes stop; the nodes come back together.
        for p in self.procs.values_mut() {
            p.quit = true;
        }
        let deadline = self.now + 20_000;
        loop {
            if self.now > deadline || !self.step() {
                self.violation("the nodes did not come back together".into());
                break;
            }
            if self.queue.keys().next().is_some_and(|(t, _)| *t > self.now) && self.nodes_agree() {
                break;
            }
        }
        self.finish();
        self.report
    }

    fn finish(&mut self) {
        let mut table = JobTable::default();
        let mut audit = Audit::default();
        let mut history = Sha256::new();
        for (i, (seq, r)) in self.committed.iter().enumerate() {
            if *seq != i as u64 + 1 {
                self.report
                    .violations
                    .push(format!("record {} is missing", i + 1));
                break;
            }
            let Some(q) = r.request else { continue };
            history.update(r.client.to_le_bytes());
            history.update(format!("{q:?}"));
            let reports = table.apply(r.client, q);
            audit.step(r.client, q, &reports);
        }
        let encode = |t: &JobTable| {
            let mut e = Enc::default();
            t.encode(&mut e);
            e.0
        };
        let state = encode(&table);
        history.update(&state);
        let h = history.finalize();
        self.report.history = h.iter().take(8).fold(0, |a, b| a << 8 | u64::from(*b));
        self.report.records = self.committed.len() as u64;
        self.report.counts = audit.counts;
        self.report.violations.append(&mut audit.problems);
        for (id, n) in &self.nodes {
            if encode(n.gateway().machine()) != state {
                let what = format!("node {id} holds another table than the log gives");
                self.report.violations.push(what);
            }
        }
        self.outcomes(&table, &audit);
    }

    /// The outcomes against the right results, and the liars.
    fn outcomes(&mut self, table: &JobTable, audit: &Audit) {
        let liars: BTreeSet<u32> = (0..self.cfg.liars).map(|i| WORKER_IDS + i).collect();
        let excluded = audit.excluded();
        let mut bad = Vec::new();
        let mut wrong = 0;
        for (&owner, jobs) in &self.jobs {
            let Some(Proc {
                part: Part::Driver(d),
                ..
            }) = self.procs.get(&owner)
            else {
                continue;
            };
            for (i, j) in jobs.iter().enumerate() {
                let number = i as u64 + 1;
                let held = table.job(owner, number);
                let told = d.outcomes().get(&number).copied();
                let right = right_result(&j.spec);
                match (held, told) {
                    (Some(JobState::Accepted(h)), Some(Outcome::Result(t))) if h == t => {
                        if h != right {
                            wrong += 1;
                            let voters = table.votes(owner, number);
                            let single = j.copies == 1;
                            let caught = voters.iter().any(|(w, _)| excluded.contains(w));
                            if !single || caught || liars.is_empty() {
                                bad.push(format!("job {number} of {owner}: a wrong result stands"));
                            }
                        }
                    }
                    _ => bad.push(format!(
                        "job {number} of {owner}: table {held:?}, driver {told:?}"
                    )),
                }
            }
        }
        for w in &excluded {
            if !liars.contains(w) {
                bad.push(format!("the honest worker {w} was excluded"));
            }
        }
        self.report.wrong = wrong;
        self.report.liars_excluded = excluded.intersection(&liars).count() as u64;
        let compared: BTreeSet<u32> = liars.intersection(&audit.compared).copied().collect();
        self.report.liars_compared = compared.len() as u64;
        for w in compared.difference(&excluded) {
            bad.push(format!("the liar {w} was compared and not excluded"));
        }
        for b in bad {
            self.violation(b);
        }
    }
}

pub fn run(cfg: SimConfig) -> Report {
    Sim::new(cfg).run()
}
