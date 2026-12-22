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

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::consensus::{Action, Msg, Node, NodeConfig, Role};
use crate::gateway::{ConnId, GatewayConfig, Output};
use crate::replication::{frame_len, FRAME_HEADER, MAX_BODY};
use crate::storage::DirStorage;

/// How long the core waits for an event before it runs the timers.
const TICK: Duration = Duration::from_millis(2);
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
    /// timers (sync included), in milliseconds.
    pub longest_step_ms: u64,
}

enum Event {
    Peer(u32, Msg),
    Connected(ConnId, TcpStream),
    Data(ConnId, Vec<u8>),
    Closed(ConnId),
}

/// One running node.
pub struct NetNode {
    pub id: u32,
    pub order_addr: SocketAddr,
    pub peer_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<Status>>,
    streams: Arc<Mutex<Vec<TcpStream>>>,
    threads: Vec<JoinHandle<()>>,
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

    pub fn watch(&self) -> Watch {
        Watch {
            order_addr: self.order_addr,
            status: self.status.clone(),
        }
    }

    /// Stops the node at once and closes its connections.
    pub fn kill(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(streams) = self.streams.lock() {
            for s in streams.iter() {
                let _ = s.shutdown(Shutdown::Both);
            }
        }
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

fn loopback() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

fn listen() -> io::Result<TcpListener> {
    let l = TcpListener::bind(loopback())?;
    l.set_nonblocking(true)?;
    Ok(l)
}

/// Starts a cluster of `dirs.len()` nodes (ids 1, 2, …) on loopback ports,
/// each with its storage in its directory. `base` gives the protocol
/// settings; ids, members and ports are filled in.
pub fn start_cluster(
    base: &NodeConfig,
    gateway: GatewayConfig,
    dirs: &[PathBuf],
) -> io::Result<Vec<NetNode>> {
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
        nodes.push(spawn(cfg, gateway, dir.clone(), pl, ol, peers.clone())?);
    }
    Ok(nodes)
}

fn spawn(
    cfg: NodeConfig,
    gateway: GatewayConfig,
    dir: PathBuf,
    peer_listener: TcpListener,
    order_listener: TcpListener,
    peers: BTreeMap<u32, SocketAddr>,
) -> io::Result<NetNode> {
    let id = cfg.id;
    let storage = DirStorage::open(&dir)?;
    let node = Node::recover(cfg, gateway, storage, 0)
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let stop = Arc::new(AtomicBool::new(false));
    let status = Arc::new(Mutex::new(Status::default()));
    let streams = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    let peer_addr = peer_listener.local_addr()?;
    let order_addr = order_listener.local_addr()?;
    let mut threads = Vec::new();
    // Writers to the other nodes.
    let mut outboxes = BTreeMap::new();
    for (&p, &addr) in &peers {
        if p == id {
            continue;
        }
        let (otx, orx) = mpsc::sync_channel::<Vec<u8>>(PEER_QUEUE);
        outboxes.insert(p, otx);
        let (stop, streams) = (stop.clone(), streams.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-to{p}"))
                .spawn(move || peer_writer(addr, &orx, &stop, &streams))?,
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
    {
        let (stop, status) = (stop.clone(), status.clone());
        threads.push(
            thread::Builder::new()
                .name(format!("node{id}-core"))
                .spawn(move || core(node, &rx, outboxes, &stop, &status))?,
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
    })
}

fn core(
    mut node: Node<DirStorage>,
    rx: &Receiver<Event>,
    outboxes: BTreeMap<u32, SyncSender<Vec<u8>>>,
    stop: &AtomicBool,
    status: &Mutex<Status>,
) {
    let start = Instant::now();
    let now = || start.elapsed().as_millis() as u64;
    let mut clients: BTreeMap<ConnId, TcpStream> = BTreeMap::new();
    let mut last_tick = 0;
    let mut longest_step_ms = 0;
    while !stop.load(Ordering::SeqCst) {
        let event = rx.recv_timeout(TICK);
        let step = Instant::now();
        let actions = match event {
            Ok(Event::Peer(from, msg)) => node.on_message(from, msg, now()),
            Ok(Event::Connected(conn, stream)) => {
                clients.insert(conn, stream);
                node.on_connect(conn, now());
                Vec::new()
            }
            Ok(Event::Data(conn, bytes)) => node.on_data(conn, &bytes, now()),
            Ok(Event::Closed(conn)) => {
                clients.remove(&conn);
                node.on_disconnect(conn);
                Vec::new()
            }
            Err(RecvTimeoutError::Timeout) => Vec::new(),
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let mut actions = actions;
        let t = now();
        if t >= last_tick + TICK.as_millis() as u64 {
            last_tick = t;
            actions.extend(node.on_tick(t));
        }
        for a in actions {
            match a {
                // Asked for only with `NodeConfig::deferred_sync`.
                Action::Sync(_) | Action::Snapshot(_) => {}
                Action::Send(to, msg) => {
                    if let Some(q) = outboxes.get(&to) {
                        // A full queue drops the message, as a lossy link would.
                        let _ = q.try_send(msg.encode(node.id()));
                    }
                }
                Action::Client { output, .. } => match output {
                    Output::Send(conn, bytes) => {
                        let gone = clients
                            .get_mut(&conn)
                            .is_some_and(|s| s.write_all(&bytes).is_err());
                        if gone {
                            if let Some(s) = clients.remove(&conn) {
                                let _ = s.shutdown(Shutdown::Both);
                            }
                            node.on_disconnect(conn);
                        }
                    }
                    Output::Close(conn) => {
                        if let Some(s) = clients.remove(&conn) {
                            let _ = s.shutdown(Shutdown::Both);
                        }
                        node.on_disconnect(conn);
                    }
                },
            }
        }
        longest_step_ms = longest_step_ms.max(step.elapsed().as_millis() as u64);
        if let Ok(mut s) = status.lock() {
            let commit = node.commit_index();
            *s = Status {
                leader: node.role() == Role::Leader,
                term: node.term(),
                commit,
                commit_in_term: node.record(commit).map(|r| r.term) == Some(node.term()),
                failure: node.failure().map(str::to_string),
                longest_step_ms,
            };
        }
        if node.failure().is_some() {
            break;
        }
    }
    for (_, s) in clients {
        let _ = s.shutdown(Shutdown::Both);
    }
}

fn peer_writer(
    addr: SocketAddr,
    queue: &Receiver<Vec<u8>>,
    stop: &AtomicBool,
    streams: &Mutex<Vec<TcpStream>>,
) {
    let mut stream: Option<TcpStream> = None;
    while !stop.load(Ordering::SeqCst) {
        let bytes = match queue.recv_timeout(Duration::from_millis(20)) {
            Ok(b) => b,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        if stream.is_none() {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(50)) {
                Ok(s) => {
                    let _ = s.set_nodelay(true);
                    if let (Ok(c), Ok(mut v)) = (s.try_clone(), streams.lock()) {
                        v.push(c);
                    }
                    stream = Some(s);
                }
                // The message is dropped; the protocol resends.
                Err(_) => continue,
            }
        }
        if let Some(s) = stream.as_mut() {
            if s.write_all(&bytes).is_err() {
                stream = None;
            }
        }
    }
}

fn accept_loop(
    listener: &TcpListener,
    stop: &AtomicBool,
    streams: &Mutex<Vec<TcpStream>>,
    mut f: impl FnMut(TcpStream),
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let ok = stream
                    .set_nonblocking(false)
                    .and_then(|()| stream.set_nodelay(true))
                    .and_then(|()| stream.try_clone());
                match (ok, streams.lock()) {
                    (Ok(c), Ok(mut v)) => {
                        v.push(c);
                        drop(v);
                        f(stream);
                    }
                    _ => {
                        let _ = stream.shutdown(Shutdown::Both);
                    }
                }
            }
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn accept_peers(
    listener: &TcpListener,
    tx: &Sender<Event>,
    stop: &AtomicBool,
    streams: &Mutex<Vec<TcpStream>>,
) {
    accept_loop(listener, stop, streams, |stream| {
        let tx = tx.clone();
        let _ = thread::Builder::new()
            .name("node-peer-read".into())
            .spawn(move || peer_reader(stream, &tx));
    });
}

/// Reads frames from another node; a frame that does not check out closes
/// the connection (the sender reconnects).
fn peer_reader(mut stream: TcpStream, tx: &Sender<Event>) {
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
            match Msg::decode(&f) {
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

fn accept_clients(
    listener: &TcpListener,
    tx: &Sender<Event>,
    stop: &AtomicBool,
    streams: &Mutex<Vec<TcpStream>>,
) {
    let mut next: ConnId = 0;
    accept_loop(listener, stop, streams, |stream| {
        next += 1;
        let conn = next;
        let Ok(reader) = stream.try_clone() else {
            return;
        };
        if tx.send(Event::Connected(conn, stream)).is_err() {
            return;
        }
        let reader_tx = tx.clone();
        let spawned = thread::Builder::new()
            .name(format!("node-client-{conn}"))
            .spawn(move || client_reader(conn, reader, &reader_tx));
        if spawned.is_err() {
            let _ = tx.send(Event::Closed(conn));
        }
    });
}

fn client_reader(conn: ConnId, mut stream: TcpStream, tx: &Sender<Event>) {
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => {
                let _ = tx.send(Event::Closed(conn));
                return;
            }
            Ok(n) => {
                if tx.send(Event::Data(conn, buf[..n].to_vec())).is_err() {
                    return;
                }
            }
        }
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
