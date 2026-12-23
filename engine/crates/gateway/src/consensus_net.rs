//! Nodes of the replicated sequencer (`consensus`) on loopback TCP, each on
//! its own threads with its log and snapshots in its own directory: one
//! core thread owns the node and is fed by reader threads (peers and
//! clients) through one channel; a writer thread per peer keeps a
//! connection to it and drops messages while it cannot connect.
//!
//! A node listens on two loopback ports: one for the other nodes, one for
//! order-entry clients (the gateway protocol). `kill` stops a node at once,
//! as a crash of its process would: nothing more is written and its
//! connections close. Used by the measurement tool `consensus_bench`.
//!
//! With `NodeConfig::deferred_sync` the core hands each sync of the log and
//! each snapshot to a thread for it and goes on with the protocol; the
//! outcome comes back through the core's channel. The snapshot thread builds
//! the state from the committed records, so no step of the core takes longer
//! because the state has grown. Messages to other nodes are encoded by the
//! thread that writes them.

use std::collections::{BTreeMap, VecDeque};
use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SendError, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::consensus::{
    CompactJob, NodeConfig, PeerMsg, Replicated, Role, SnapshotJob, SnapshotWriter, Step, Written,
};
use crate::exchange::Exchange;
use crate::gateway::{ConnId, GatewayConfig, Output};
use crate::instruments::{NodeMetrics, Tracer, Waiting};
use crate::intake::{read_client, Slot};
use crate::machine::{Machine, Wire};
use crate::outbox::Outbox;
use crate::replication::{frame_len, FRAME_HEADER, MAX_BODY};
use crate::storage::{DirStorage, Storage};
use crate::tail::{serve_follower, Followers};
use crate::telemetry::{serve, Endpoint, Gauge, Page, Registry, Trace, TraceRing};
use crate::wal::SyncJob;

/// How long the core waits for an event before it runs the timers.
const TICK: Duration = Duration::from_millis(2);
/// After a step of the core longer than this, the events that were waiting
/// are handled before the timers run again: a leader's heartbeats may be
/// among them, and the node was silent, not the leader.
const LONG_STEP: Duration = Duration::from_millis(25);
/// Messages waiting for one peer's writer, at most; more are dropped.
const PEER_QUEUE: usize = 4096;

/// What a node's core thread last reported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub leader: bool,
    pub term: u64,
    pub commit: u64,
    /// The record at the commit index belongs to the node's current term
    /// (a leader that has committed in its own term).
    pub commit_in_term: bool,
    pub failure: Option<String>,
    /// The longest time the core thread spent handling one event and its
    /// timers (sync included), in milliseconds, since the node started or
    /// [`NetNode::take_longest_step`] was last called.
    pub longest_step_ms: u64,
}

enum Event<Q> {
    Peer(u32, PeerMsg<Q>),
    Connected(ConnId, Outbox),
    Data(ConnId, Vec<u8>, Slot),
    Closed(ConnId),
    /// The job, its outcome and how long the sync took.
    Synced(SyncJob, Result<(), String>, Duration),
    /// A snapshot, likewise.
    Snapshot(SnapshotJob<Q>, Result<Written, String>),
    /// Why old log files could not be removed.
    CompactFailed(String),
    /// A follower of the committed log, and its first record.
    Follow(ConnId, Outbox, u64),
    Unfollow(ConnId),
}

/// An event and when it reached this process.
struct Arrived<Q> {
    at: Instant,
    event: Event<Q>,
}

/// The core's inbound queue as the threads that fill it see it.
struct Inbox<Q> {
    tx: Sender<Arrived<Q>>,
    /// Events waiting, when measured.
    depth: Option<Arc<Gauge>>,
}

impl<Q> Clone for Inbox<Q> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            depth: self.depth.clone(),
        }
    }
}

impl<Q> Inbox<Q> {
    fn send(&self, event: Event<Q>) -> Result<(), SendError<Arrived<Q>>> {
        if let Some(d) = &self.depth {
            d.add(1);
        }
        self.tx.send(Arrived {
            at: Instant::now(),
            event,
        })
    }
}

/// What a cluster's nodes show of themselves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Observe {
    /// A metrics endpoint per node, on a free loopback port.
    pub metrics: bool,
    /// Trace every so many records; 0: none. Needs `metrics`.
    pub trace_every: u64,
}

/// The threads that do a node's disk work.
struct Disk<Q> {
    syncs: Sender<SyncJob>,
    files: Sender<FileJob<Q>>,
}

/// Work for the thread that writes snapshots and removes what they cover.
enum FileJob<Q> {
    Snapshot(SnapshotJob<Q>),
    Compact(CompactJob),
}

/// What a node's core measures, when it does.
struct Instruments {
    metrics: NodeMetrics,
    waiting: Waiting,
    tracer: Option<Tracer>,
}

/// One running node.
pub struct NetNode {
    pub id: u32,
    pub order_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    streams: Arc<Streams>,
    threads: Vec<JoinHandle<()>>,
    endpoint: Option<Endpoint>,
    traces: Option<Arc<TraceRing>>,
}

/// A node's order address and status, readable from other threads.
#[derive(Clone)]
pub struct Watch {
    pub order_addr: SocketAddr,
    status: Arc<Mutex<Status>>,
}

impl Watch {
    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }
}

impl NetNode {
    pub fn status(&self) -> Status {
        self.status.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// The longest step so far; what follows is measured anew.
    pub fn take_longest_step(&self) -> u64 {
        let took = |mut s: MutexGuard<Status>| std::mem::take(&mut s.longest_step_ms);
        self.status.lock().map(took).unwrap_or_default()
    }

    pub fn watch(&self) -> Watch {
        Watch {
            order_addr: self.order_addr,
            status: self.status.clone(),
        }
    }

    /// Connections open now, to clients and to other nodes.
    pub fn open_connections(&self) -> usize {
        self.streams.lock().1.len()
    }

    /// The metrics endpoint's address, if there is one.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.endpoint.as_ref().map(Endpoint::local_addr)
    }

    /// The last complete traces, if the node traces.
    pub fn traces(&self) -> Vec<Trace> {
        self.traces.as_ref().map(|t| t.traces()).unwrap_or_default()
    }

    /// Stops the node at once and closes its connections.
    pub fn kill(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.streams.shutdown();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for NetNode {
    fn drop(&mut self) {
        self.halt();
    }
}

/// Clients connected to one node at once; further connections are closed.
pub const MAX_CLIENTS: usize = 64;

/// The sockets in use, so that stopping a node ends the threads that wait on
/// them.
#[derive(Default)]
struct Streams(Mutex<(u64, BTreeMap<u64, TcpStream>)>);

/// A place in [`Streams`], given up when dropped.
struct Open(Arc<Streams>, u64);

impl Streams {
    fn lock(&self) -> MutexGuard<'_, (u64, BTreeMap<u64, TcpStream>)> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(this: &Arc<Self>, s: &TcpStream) -> io::Result<Open> {
        let s = s.try_clone()?;
        let mut open = this.lock();
        open.0 += 1;
        let key = open.0;
        open.1.insert(key, s);
        Ok(Open(Arc::clone(this), key))
    }

    fn shutdown(&self) {
        for s in self.lock().1.values() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        self.0.lock().1.remove(&self.1);
    }
}

fn loopback() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn listen() -> io::Result<TcpListener> {
    TcpListener::bind(loopback())
}

/// Starts a cluster of `dirs.len()` nodes (ids 1, 2, …) on loopback ports,
/// each with its storage in its directory. `base` gives the protocol
/// settings; ids, members and ports are filled in.
pub fn start_cluster(
    base: &NodeConfig,
    gateway: GatewayConfig,
    dirs: &[PathBuf],
) -> io::Result<Vec<NetNode>> {
    start_observed(base, gateway, dirs, Observe::default())
}

/// As [`start_cluster`], with nodes that measure themselves.
pub fn start_observed(
    base: &NodeConfig,
    gateway: GatewayConfig,
    dirs: &[PathBuf],
    observe: Observe,
) -> io::Result<Vec<NetNode>> {
    // The nodes' traces share one clock.
    let clock = Instant::now();
    let n = dirs.len() as u32;
    let ids: Vec<u32> = (1..=n).collect();
    let mut peer_l = Vec::new();
    let mut order_l = Vec::new();
    for _ in &ids {
        peer_l.push(listen()?);
        order_l.push(listen()?);
    }
    let peers: BTreeMap<u32, SocketAddr> = ids
        .iter()
        .zip(&peer_l)
        .map(|(&i, l)| l.local_addr().map(|a| (i, a)))
        .collect::<io::Result<_>>()?;
    let ports: BTreeMap<u32, u16> = ids
        .iter()
        .zip(&order_l)
        .map(|(&i, l)| l.local_addr().map(|a| (i, a.port())))
        .collect::<io::Result<_>>()?;
    let mut nodes = Vec::new();
    for ((&id, (pl, ol)), dir) in ids.iter().zip(peer_l.into_iter().zip(order_l)).zip(dirs) {
        let mut cfg = base.clone();
        cfg.id = id;
        cfg.nodes = ids.clone();
        cfg.order_ports = ports.clone();
        cfg.seed = base.seed ^ u64::from(id);
        let ports = Ports {
            peers: pl,
            clients: ol,
            metrics: loopback(),
            tail: None,
        };
        let node = start_node::<Exchange>(cfg, gateway, dir, ports, peers.clone(), observe, clock)?;
        nodes.push(node);
    }
    Ok(nodes)
}

/// Where one node listens. The listeners must be bound to loopback
/// addresses.
pub struct Ports {
    pub peers: TcpListener,
    pub clients: TcpListener,
    /// The metrics endpoint, if the node has one; port 0 for a free port.
    pub metrics: SocketAddr,
    /// Where the committed log can be followed ([`crate::tail`]), if
    /// anywhere.
    pub tail: Option<TcpListener>,
}

impl Ports {
    /// Binds both listeners to 127.0.0.1.
    pub fn bind(peers: u16, clients: u16, metrics: u16) -> io::Result<Self> {
        Ok(Self {
            peers: TcpListener::bind((Ipv4Addr::LOCALHOST, peers))?,
            clients: TcpListener::bind((Ipv4Addr::LOCALHOST, clients))?,
            metrics: SocketAddr::from((Ipv4Addr::LOCALHOST, metrics)),
            tail: None,
        })
    }

    /// Adds a tail port on 127.0.0.1.
    pub fn with_tail(mut self, port: u16) -> io::Result<Self> {
        self.tail = Some(TcpListener::bind((Ipv4Addr::LOCALHOST, port))?);
        Ok(self)
    }
}

/// Starts one node of a cluster whose members and ports are known: `cfg`
/// names them, `peers` gives each node's peer address. The nodes may run in
/// processes of their own.
pub fn start_node<M: Machine>(
    cfg: NodeConfig,
    gateway: GatewayConfig,
    dir: &Path,
    ports: Ports,
    peers: BTreeMap<u32, SocketAddr>,
    observe: Observe,
    clock: Instant,
) -> io::Result<NetNode> {
    let id = cfg.id;
    let (peer_listener, order_listener) = (ports.peers, ports.clients);
    let tail_listener = ports.tail;
    for l in [&peer_listener, &order_listener]
        .into_iter()
        .chain(&tail_listener)
    {
        if !l.local_addr()?.ip().is_loopback() {
            let what = "a node listens on loopback addresses only";
            return Err(io::Error::new(ErrorKind::InvalidInput, what));
        }
        l.set_nonblocking(true)?;
    }
    let storage = DirStorage::open(dir)?;
    let deferred = cfg.deferred_sync;
    let node = Replicated::<_, M>::recover(cfg, gateway, storage, 0)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let stop = Arc::new(AtomicBool::new(false));
    let status = Arc::new(Mutex::new(Status::default()));
    let streams = Arc::new(Streams::default());
    let (tx, rx) = mpsc::channel();
    let mut traces = None;
    let (instruments, endpoint) = if observe.metrics {
        let mut registry = Registry::default();
        let others: Vec<u32> = peers.keys().copied().filter(|p| *p != id).collect();
        let metrics = NodeMetrics::new(&mut registry, &others);
        if observe.trace_every > 0 {
            traces = Some(Arc::new(TraceRing::default()));
        }
        let tracer = traces
            .clone()
            .map(|ring| Tracer::new(observe.trace_every, clock, ring));
        let page = Page {
            registry,
            traces: traces.clone(),
        };
        let i = Instruments {
            metrics,
            waiting: Waiting::default(),
            tracer,
        };
        (Some(i), Some(serve(ports.metrics, Arc::new(page))?))
    } else {
        (None, None)
    };
    let tx = Inbox {
        tx,
        depth: instruments.as_ref().map(|i| i.metrics.inbound.clone()),
    };
    let peer_addr = peer_listener.local_addr()?;
    let order_addr = order_listener.local_addr()?;
    let mut threads = Vec::new();
    // Writers to the other nodes.
    let mut outboxes = BTreeMap::new();
    for (&p, &addr) in &peers {
        if p == id {
            continue;
        }
        let (otx, orx) = mpsc::sync_channel::<PeerMsg<M::Request>>(PEER_QUEUE);
        outboxes.insert(p, otx);
        let (stop, streams) = (stop.clone(), streams.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-to{p}"))
                .spawn(move || peer_writer(id, addr, &orx, &stop, &streams))?,
        );
    }
    {
        let (tx, stop, streams) = (tx.clone(), stop.clone(), streams.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-peers"))
                .spawn(move || accept_peers(&peer_listener, &tx, &stop, &streams))?,
        );
    }
    {
        let (tx, stop, streams) = (tx.clone(), stop.clone(), streams.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-clients"))
                .spawn(move || accept_clients(&order_listener, &tx, &stop, &streams))?,
        );
    }
    if let Some(listener) = tail_listener {
        let (tx, stop, streams) = (tx.clone(), stop.clone(), streams.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-tail"))
                .spawn(move || accept_followers(&listener, &tx, &stop, &streams))?,
        );
    }
    let disk = if deferred {
        let (files_tx, files_rx) = mpsc::channel::<FileJob<M::Request>>();
        let mut files = DirStorage::open(dir)?;
        let snapshot_tx = tx.clone();
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-snapshot"))
                .spawn(move || {
                    let mut writer = SnapshotWriter::<M>::new(gateway);
                    while let Ok(job) = files_rx.recv() {
                        let event = match job {
                            FileJob::Snapshot(job) => {
                                let done = writer.write(&job, &mut files);
                                Event::Snapshot(job, done)
                            }
                            FileJob::Compact(job) => match job.run(&mut files) {
                                Ok(()) => continue,
                                Err(e) => Event::CompactFailed(e.to_string()),
                            },
                        };
                        if snapshot_tx.send(event).is_err() {
                            return;
                        }
                    }
                })?,
        );
        let (syncs, jobs_rx) = mpsc::channel::<SyncJob>();
        let log_files = DirStorage::open(dir)?;
        let dir = dir.to_path_buf();
        let tx = tx.clone();
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-sync"))
                .spawn(move || sync_loop(&dir, log_files, &jobs_rx, &tx))?,
        );
        Some(Disk {
            syncs,
            files: files_tx,
        })
    } else {
        None
    };
    {
        let (stop, status) = (stop.clone(), status.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-core"))
                .spawn(move || core(node, &rx, outboxes, disk, &stop, &status, instruments))?,
        );
    }
    Ok(NetNode {
        id,
        order_addr,
        peer_addr,
        stop,
        status,
        streams,
        threads,
        endpoint,
        traces,
    })
}

/// Carries out the core's sync jobs. The file stays open from one job to the
/// next unless the log was cut between them: then a file of that name may
/// have been removed and created again. A batch that was not written here
/// (the log was cut) does not create its file.
fn sync_loop<Q: Wire>(dir: &Path, mut files: DirStorage, jobs: &Receiver<SyncJob>, tx: &Inbox<Q>) {
    let mut last: Option<SyncJob> = None;
    while let Ok(job) = jobs.recv() {
        let start = Instant::now();
        if let Some(l) = last.take().filter(|l| !job.same_file(l)) {
            files.close(&l.file);
        }
        let done = job.write(&mut files).and_then(|written| {
            if written {
                files.sync(&job.file)
            } else {
                let f = OpenOptions::new().append(true).open(dir.join(&job.file))?;
                f.sync_data()
            }
        });
        let done = done.map_err(|e| e.to_string());
        last = Some(job.clone());
        if tx.send(Event::Synced(job, done, start.elapsed())).is_err() {
            return;
        }
    }
}

fn core<M: Machine>(
    mut node: Replicated<DirStorage, M>,
    rx: &Receiver<Arrived<M::Request>>,
    outboxes: BTreeMap<u32, SyncSender<PeerMsg<M::Request>>>,
    disk: Option<Disk<M::Request>>,
    stop: &AtomicBool,
    status: &Mutex<Status>,
    mut instruments: Option<Instruments>,
) {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let mut clients: BTreeMap<ConnId, Outbox> = BTreeMap::new();
    let mut followers = Followers::default();
    // Input keeps its slot until its requests are committed: a client is
    // slowed to the pace of the commits, and what waits for them stays
    // bounded.
    let mut uncommitted: VecDeque<(u64, Slot)> = VecDeque::new();
    let mut last_tick = 0;
    // The end of the last long step: events that arrived before it go
    // before the timers.
    let mut stalled_until: Option<Instant> = None;
    while !stop.load(Ordering::SeqCst) {
        let event = rx.recv_timeout(TICK);
        let step = Instant::now();
        // When a client's bytes arrived, and the log's end before them.
        let mut received = None;
        let last_before = node.last_index();
        if let (Some(i), Ok(a)) = (&instruments, &event) {
            i.metrics.inbound.add(-1);
            i.metrics.queue.observe(step.duration_since(a.at));
            match &a.event {
                Event::Data(..) => received = Some(a.at),
                Event::Synced(_, _, took) => i.metrics.sync.observe(*took),
                _ => {}
            }
        }
        let backlog = match (&event, stalled_until) {
            (Ok(a), Some(end)) => a.at < end,
            _ => false,
        };
        if !backlog {
            stalled_until = None;
        }
        let actions = match event.map(|a| a.event) {
            Ok(Event::Peer(from, msg)) => node.on_message(from, msg, now()),
            Ok(Event::Synced(job, done, _)) => node.on_synced(&job, done, now()),
            Ok(Event::Snapshot(job, done)) => node.on_snapshot_written(&job, done, now()),
            Ok(Event::CompactFailed(why)) => {
                node.on_compact_failed(&why);
                Vec::new()
            }
            Ok(Event::Connected(conn, stream)) => {
                if clients.len() < MAX_CLIENTS {
                    clients.insert(conn, stream);
                    node.on_connect(conn, now());
                } else {
                    stream.abort();
                }
                Vec::new()
            }
            Ok(Event::Data(conn, bytes, slot)) => {
                let actions = node.on_data(conn, &bytes, now());
                uncommitted.push_back((node.last_index(), slot));
                actions
            }
            Ok(Event::Closed(conn)) => {
                if let Some(s) = clients.remove(&conn) {
                    s.close();
                }
                node.on_disconnect(conn);
                Vec::new()
            }
            Ok(Event::Follow(conn, to, from)) => {
                followers.add(conn, to, from);
                Vec::new()
            }
            Ok(Event::Unfollow(conn)) => {
                followers.remove(conn);
                Vec::new()
            }
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut actions = actions;
        let t = now();
        if !backlog && t >= last_tick + TICK.as_millis() as u64 {
            last_tick = t;
            actions.extend(node.on_tick(t));
        }
        if let Some(i) = instruments.as_mut() {
            let at = Instant::now();
            i.waiting.step(&node, last_before, received, at, &i.metrics);
            if let Some(t) = i.tracer.as_mut() {
                t.step(&node, received, at);
            }
        }
        // The highest index whose reports this step writes.
        let mut answered = 0;
        for a in actions {
            match a {
                Step::Sync(job) => {
                    // Without the threads the node never asks for one.
                    if let Some(d) = &disk {
                        let _ = d.syncs.send(job);
                    }
                }
                Step::Snapshot(job) => {
                    if let Some(d) = &disk {
                        let _ = d.files.send(FileJob::Snapshot(job));
                    }
                }
                Step::Compact(job) => {
                    if let Some(d) = &disk {
                        let _ = d.files.send(FileJob::Compact(job));
                    }
                }
                Step::Send(to, msg) => {
                    if let Some(q) = outboxes.get(&to) {
                        // A full queue drops the message, as a lossy link would.
                        let sent = q.try_send(msg).is_ok();
                        if let Some(i) = &instruments {
                            let m = &i.metrics;
                            let c = if sent {
                                &m.messages_sent
                            } else {
                                &m.messages_dropped
                            };
                            c.add(1);
                        }
                    }
                }
                Step::Client { output, index } => match output {
                    Output::Send(conn, bytes) => {
                        answered = answered.max(index);
                        let gone = clients.get(&conn).is_some_and(|s| !s.push(bytes));
                        if gone {
                            if let Some(s) = clients.remove(&conn) {
                                s.close();
                            }
                            node.on_disconnect(conn);
                        }
                    }
                    Output::Close(conn) => {
                        if let Some(s) = clients.remove(&conn) {
                            s.close();
                        }
                        node.on_disconnect(conn);
                    }
                },
            }
        }
        followers.advance(&node);
        // A node that leads no more has dropped what waited.
        let (leads, commit) = (node.role() == Role::Leader, node.commit_index());
        while uncommitted
            .front()
            .is_some_and(|(i, _)| !leads || *i <= commit)
        {
            uncommitted.pop_front();
        }
        if let Some(i) = instruments.as_mut() {
            let at = Instant::now();
            i.waiting.written(at, &i.metrics);
            if let Some(t) = i.tracer.as_mut().filter(|_| answered > 0) {
                t.replied(answered, at);
            }
            i.metrics.show(&node);
            i.metrics.step.observe(at.duration_since(step));
        }
        let took = step.elapsed();
        if disk.is_some() && took >= LONG_STEP {
            stalled_until = Some(Instant::now());
        }
        if let Ok(mut s) = status.lock() {
            let commit = node.commit_index();
            *s = Status {
                leader: node.role() == Role::Leader,
                term: node.term(),
                commit,
                commit_in_term: node.record(commit).map(|r| r.term) == Some(node.term()),
                failure: node.failure().map(str::to_string),
                longest_step_ms: s.longest_step_ms.max(took.as_millis() as u64),
            };
        }
        if node.failure().is_some() {
            break;
        }
    }
    for (_, s) in clients {
        s.abort();
    }
}

fn peer_writer<Q: Wire>(
    id: u32,
    addr: SocketAddr,
    queue: &Receiver<PeerMsg<Q>>,
    stop: &AtomicBool,
    streams: &Arc<Streams>,
) {
    let mut stream: Option<(TcpStream, Open)> = None;
    while !stop.load(Ordering::SeqCst) {
        let msg = match queue.recv_timeout(Duration::from_millis(20)) {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if stream.is_none() {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(50)) {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    stream = Streams::add(streams, &s).ok().map(|open| (s, open));
                }
                // The message is dropped; the protocol resends.
                Err(_) => continue,
            }
        }
        if let Some((s, _)) = stream.as_mut() {
            if s.write_all(&msg.encode(id)).is_err() {
                stream = None;
            }
        }
    }
}

fn accept_loop(
    listener: &TcpListener,
    stop: &AtomicBool,
    streams: &Arc<Streams>,
    mut f: impl FnMut(TcpStream, Open),
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let ok = stream
                    .set_nonblocking(false)
                    .and_then(|()| stream.set_nodelay(true))
                    .and_then(|()| Streams::add(streams, &stream));
                match ok {
                    Ok(open) => f(stream, open),
                    Err(_) => {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                }
            }
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn accept_peers<Q: Wire>(
    listener: &TcpListener,
    tx: &Inbox<Q>,
    stop: &AtomicBool,
    streams: &Arc<Streams>,
) {
    accept_loop(listener, stop, streams, |stream, open| {
        let tx = tx.clone();
        let _ = thread::Builder::new()
            .name("node-peer-read".into())
            .spawn(move || {
                let _open = open;
                peer_reader(stream, &tx);
            });
    });
}

/// Reads frames from another node; a frame that does not check out closes
/// the connection (the sender reconnects).
fn peer_reader<Q: Wire>(mut stream: TcpStream, tx: &Inbox<Q>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        while let Some(len) = frame_len(&buf) {
            if !(FRAME_HEADER..=FRAME_HEADER + MAX_BODY).contains(&len) {
                return;
            }
            if buf.len() < len {
                break;
            }
            let f: Vec<u8> = buf.drain(..len).collect();
            match PeerMsg::decode(&f) {
                Ok((from, msg)) => {
                    if tx.send(Event::Peer(from, msg)).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    }
}

fn accept_clients<Q: Wire>(
    listener: &TcpListener,
    tx: &Inbox<Q>,
    stop: &AtomicBool,
    streams: &Arc<Streams>,
) {
    let mut next: ConnId = 0;
    accept_loop(listener, stop, streams, |stream, open| {
        next += 1;
        let conn = next;
        let Ok(reader) = stream.try_clone() else {
            return;
        };
        let Ok(outbox) = Outbox::start(stream, format!("node-write-{conn}")) else {
            return;
        };
        if tx.send(Event::Connected(conn, outbox.clone())).is_err() {
            return;
        }
        let reader_tx = tx.clone();
        let spawned = thread::Builder::new()
            .name(format!("node-client-{conn}"))
            .spawn(move || {
                let _open = open;
                client_reader(conn, reader, &outbox, &reader_tx);
            });
        if spawned.is_err() {
            let _ = tx.send(Event::Closed(conn));
        }
    });
}

fn accept_followers<Q: Wire>(
    listener: &TcpListener,
    tx: &Inbox<Q>,
    stop: &AtomicBool,
    streams: &Arc<Streams>,
) {
    let mut next: ConnId = 0;
    accept_loop(listener, stop, streams, |stream, open| {
        next += 1;
        let conn = next;
        let Ok(reader) = stream.try_clone() else {
            return;
        };
        let Ok(outbox) = Outbox::start(stream, format!("node-tail-{conn}")) else {
            return;
        };
        let tx = tx.clone();
        // Without the thread the connection closes: its last handle is
        // dropped.
        let _ = thread::Builder::new()
            .name(format!("node-follower-{conn}"))
            .spawn(move || {
                let _open = open;
                serve_follower(reader, |from| {
                    tx.send(Event::Follow(conn, outbox.clone(), from)).is_ok()
                });
                outbox.close();
                let _ = tx.send(Event::Unfollow(conn));
            });
    });
}

fn client_reader<Q: Wire>(conn: ConnId, stream: TcpStream, outbox: &Outbox, tx: &Inbox<Q>) {
    let forward = |bytes, slot| tx.send(Event::Data(conn, bytes, slot)).is_ok();
    if read_client(stream, outbox, forward) {
        let _ = tx.send(Event::Closed(conn));
    }
}

/// Waits until some node is a leader that has committed in its own term,
/// above `min_term`; its index in `nodes`.
pub fn wait_for_leader(nodes: &[&NetNode], min_term: u64, limit: Duration) -> Option<usize> {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        let found = nodes.iter().position(|n| {
            let s = n.status();
            s.leader && s.commit_in_term && s.term > min_term
        });
        if found.is_some() {
            return found;
        }
        thread::sleep(Duration::from_micros(200));
    }
    None
}
