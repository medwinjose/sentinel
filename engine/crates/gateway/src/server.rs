//! The TCP server around [`Gateway`]. One acceptor thread, one reader
//! thread per connection, and one core thread that owns the gateway and the
//! order book: readers send what they receive to the core over one channel,
//! the single inbound queue, and only the core touches the book. The server
//! binds loopback addresses only.
//!
//! With a feed address, the core also publishes the market-data feed: after
//! each event it reads the trades and changed levels from the exchange and
//! hands each subscriber's messages to that subscriber's writer thread through
//! a bounded queue. A full queue drops the message for that subscriber only,
//! which then finds the gap and recovers; a slow subscriber never blocks the
//! core or the others.
//!
//! With a log directory, the server first recovers the gateway's state from
//! the snapshot and write-ahead log there, then appends every request the
//! core applies to the log before it sends any output of that request
//! (reports, fills, feed messages), syncing as the policy says.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::exchange::Exchange;
use crate::feed::{FeedRequest, Publisher, DEFAULT_RING};
use crate::gateway::{ConnId, Gateway, GatewayConfig, Output};
use crate::protocol::FrameBuffer;
use crate::snapshot::{recover, DurableConfig, RecoveryReport};
use crate::storage::DirStorage;

/// Where and how the server keeps its write-ahead log and snapshots.
#[derive(Clone, Debug)]
pub struct Durability {
    pub dir: PathBuf,
    pub cfg: DurableConfig,
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Must be a loopback address; port 0 picks a free port.
    pub bind: SocketAddr,
    pub gateway: GatewayConfig,
    pub max_connections: usize,
    /// Keep every applied request in the exchange's log.
    pub record_requests: bool,
    /// Address of the market-data feed (loopback only); none: no feed.
    pub feed_bind: Option<SocketAddr>,
    /// Batches of feed bytes held per subscriber before messages are
    /// dropped for it.
    pub feed_queue: usize,
    /// Feed messages kept for retransmission.
    pub feed_ring: usize,
    /// Interval of the feed's heartbeat (ms).
    pub feed_heartbeat_ms: u64,
    /// Write-ahead log and snapshots; none: state is in memory only.
    pub durability: Option<Durability>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 7001)),
            gateway: GatewayConfig::default(),
            max_connections: 64,
            record_requests: false,
            feed_bind: None,
            feed_queue: 4096,
            feed_ring: DEFAULT_RING,
            feed_heartbeat_ms: 50,
            durability: None,
        }
    }
}

enum Event {
    Connected(ConnId, TcpStream),
    Data(ConnId, Vec<u8>),
    Closed(ConnId),
    FeedConnected(ConnId, TcpStream),
    FeedRequest(ConnId, FeedRequest),
    FeedClosed(ConnId),
}

/// A feed subscriber as the core sees it: its writer's queue and a handle
/// to close the connection.
struct Subscriber {
    queue: SyncSender<Vec<u8>>,
    stream: TcpStream,
}

/// Puts one batch on a subscriber's queue; false if the subscriber is gone.
/// A full queue drops the batch.
fn offer(sub: &Subscriber, bytes: Vec<u8>) -> bool {
    !matches!(
        sub.queue.try_send(bytes),
        Err(TrySendError::Disconnected(_))
    )
}

pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    feed_addr: Option<SocketAddr>,
    acceptor: Option<JoinHandle<()>>,
    feed_acceptor: Option<JoinHandle<()>>,
    core: Option<JoinHandle<io::Result<Exchange>>>,
    recovery: Option<RecoveryReport>,
}

/// How long the core waits for an event before it runs the timers.
const TICK: Duration = Duration::from_millis(5);

pub fn start(cfg: ServerConfig) -> io::Result<Server> {
    if !cfg.bind.ip().is_loopback() || cfg.feed_bind.is_some_and(|a| !a.ip().is_loopback()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the gateway binds loopback addresses only",
        ));
    }
    // Recover before opening any port, so a log that does not check out
    // stops the start.
    let mut recovery = None;
    let (mut gw, mut durable) = match &cfg.durability {
        Some(d) => {
            let storage = DirStorage::open(&d.dir)?;
            let (mut gw, durable, report) = recover(storage, d.cfg, cfg.gateway)
                .map_err(|e| io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
            gw.record_applied();
            // Market data of the replay is not published.
            let _ = gw.exchange_mut().take_market_data();
            recovery = Some(report);
            (gw, Some(durable))
        }
        None => (Gateway::new(cfg.gateway, Exchange::new()), None),
    };
    if cfg.record_requests {
        gw.exchange_mut().enable_log();
    }
    let listener = TcpListener::bind(cfg.bind)?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Event>();

    let feed_listener = match cfg.feed_bind {
        Some(a) => {
            let l = TcpListener::bind(a)?;
            l.set_nonblocking(true)?;
            Some(l)
        }
        None => None,
    };
    let feed_addr = match &feed_listener {
        Some(l) => Some(l.local_addr()?),
        None => None,
    };

    let acceptor = {
        let stop = Arc::clone(&stop);
        let tx = tx.clone();
        thread::Builder::new()
            .name("gateway-accept".into())
            .spawn(move || accept_loop(&listener, &tx, &stop))?
    };
    let feed_acceptor = match feed_listener {
        Some(l) => {
            let stop = Arc::clone(&stop);
            let tx = tx.clone();
            Some(
                thread::Builder::new()
                    .name("feed-accept".into())
                    .spawn(move || feed_accept_loop(&l, &tx, &stop))?,
            )
        }
        None => None,
    };
    drop(tx);

    let core = {
        let stop = Arc::clone(&stop);
        thread::Builder::new()
            .name("gateway-core".into())
            .spawn(move || {
                let mut failure: Option<io::Error> = None;
                let mut streams: HashMap<ConnId, TcpStream> = HashMap::new();
                let mut publisher = Publisher::new(cfg.feed_ring);
                let mut subs: HashMap<ConnId, Subscriber> = HashMap::new();
                let mut last_heartbeat = 0u64;
                let started = Instant::now();
                let now = || started.elapsed().as_millis() as u64;
                while !stop.load(Ordering::Relaxed) {
                    let outputs = match rx.recv_timeout(TICK) {
                        Ok(Event::Connected(conn, stream)) => {
                            if streams.len() >= cfg.max_connections
                                || stream
                                    .set_write_timeout(Some(Duration::from_secs(1)))
                                    .is_err()
                            {
                                let _ = stream.shutdown(Shutdown::Both);
                            } else {
                                streams.insert(conn, stream);
                                gw.on_connect(conn, now());
                            }
                            Vec::new()
                        }
                        Ok(Event::Data(conn, bytes)) => gw.on_data(conn, &bytes, now()),
                        Ok(Event::Closed(conn)) => {
                            gw.on_disconnect(conn);
                            streams.remove(&conn);
                            Vec::new()
                        }
                        Ok(Event::FeedConnected(id, stream)) => {
                            if subs.len() < cfg.max_connections {
                                if let Some(s) = subscribe(id, stream, cfg.feed_queue.max(1)) {
                                    subs.insert(id, s);
                                }
                            } else {
                                let _ = stream.shutdown(Shutdown::Both);
                            }
                            Vec::new()
                        }
                        Ok(Event::FeedRequest(id, req)) => {
                            let answer: Vec<u8> = publisher
                                .on_request(req, gw.exchange().book())
                                .iter()
                                .flat_map(|m| m.encode())
                                .collect();
                            let gone = subs
                                .get(&id)
                                .is_some_and(|s| !answer.is_empty() && !offer(s, answer));
                            if gone {
                                subs.remove(&id);
                            }
                            Vec::new()
                        }
                        Ok(Event::FeedClosed(id)) => {
                            if let Some(s) = subs.remove(&id) {
                                let _ = s.stream.shutdown(Shutdown::Both);
                            }
                            Vec::new()
                        }
                        Err(RecvTimeoutError::Timeout) => Vec::new(),
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    // Write-ahead: what this event applied is logged (and
                    // synced, as the policy says) before any output of it.
                    if let Some(d) = durable.as_mut() {
                        if let Err(e) = d.log_applied(&mut gw) {
                            failure = Some(e);
                            break;
                        }
                    }
                    // Market data of whatever the event applied.
                    let (trades, levels) = gw.exchange_mut().take_market_data();
                    if !trades.is_empty() || !levels.is_empty() {
                        let msgs = publisher.publish(gw.exchange().book(), &trades, &levels);
                        for m in msgs {
                            let bytes = m.encode();
                            subs.retain(|_, s| offer(s, bytes.clone()));
                        }
                    }
                    if feed_addr.is_some() && now() >= last_heartbeat + cfg.feed_heartbeat_ms {
                        last_heartbeat = now();
                        let bytes = publisher.heartbeat().encode();
                        subs.retain(|_, s| offer(s, bytes.clone()));
                    }
                    let ticks = gw.on_tick(now());
                    for o in outputs.into_iter().chain(ticks) {
                        match o {
                            Output::Send(conn, bytes) => {
                                let failed = streams
                                    .get_mut(&conn)
                                    .is_some_and(|s| s.write_all(&bytes).is_err());
                                if failed {
                                    gw.on_disconnect(conn);
                                    if let Some(s) = streams.remove(&conn) {
                                        let _ = s.shutdown(Shutdown::Both);
                                    }
                                }
                            }
                            Output::Close(conn) => {
                                if let Some(s) = streams.remove(&conn) {
                                    let _ = s.shutdown(Shutdown::Both);
                                }
                            }
                        }
                    }
                }
                for s in streams.values() {
                    let _ = s.shutdown(Shutdown::Both);
                }
                for s in subs.values() {
                    let _ = s.stream.shutdown(Shutdown::Both);
                }
                if let Some(d) = durable.as_mut() {
                    if let Err(e) = d.wal_mut().sync() {
                        failure.get_or_insert(e);
                    }
                }
                match failure {
                    Some(e) => Err(io::Error::other(format!("write-ahead log failed: {e}"))),
                    None => Ok(gw.into_exchange()),
                }
            })?
    };

    Ok(Server {
        addr,
        stop,
        feed_addr,
        acceptor: Some(acceptor),
        feed_acceptor,
        core: Some(core),
        recovery,
    })
}

/// Starts a subscriber's writer thread; none if the stream cannot be
/// cloned or the thread cannot start (the connection is then closed).
fn subscribe(id: ConnId, stream: TcpStream, queue: usize) -> Option<Subscriber> {
    let (qtx, qrx) = mpsc::sync_channel::<Vec<u8>>(queue);
    let Ok(writer) = stream.try_clone() else {
        let _ = stream.shutdown(Shutdown::Both);
        return None;
    };
    let spawned = thread::Builder::new()
        .name(format!("feed-write-{id}"))
        .spawn(move || write_loop(writer, &qrx));
    if spawned.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return None;
    }
    Some(Subscriber { queue: qtx, stream })
}

fn write_loop(mut stream: TcpStream, queue: &Receiver<Vec<u8>>) {
    while let Ok(bytes) = queue.recv() {
        if stream.write_all(&bytes).is_err() {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}

fn feed_accept_loop(listener: &TcpListener, tx: &Sender<Event>, stop: &AtomicBool) {
    let mut next: ConnId = 0;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                next += 1;
                let id = next;
                let reader = stream
                    .set_nonblocking(false)
                    .and_then(|()| stream.set_nodelay(true))
                    .and_then(|()| stream.try_clone());
                let Ok(reader) = reader else {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                if tx.send(Event::FeedConnected(id, stream)).is_err() {
                    return;
                }
                let reader_tx = tx.clone();
                let spawned = thread::Builder::new()
                    .name(format!("feed-read-{id}"))
                    .spawn(move || feed_read_loop(id, reader, &reader_tx));
                if spawned.is_err() {
                    let _ = tx.send(Event::FeedClosed(id));
                }
            }
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

/// Reads a subscriber's requests; a malformed frame closes the subscriber.
fn feed_read_loop(id: ConnId, mut stream: TcpStream, tx: &Sender<Event>) {
    let mut buf = [0u8; 1024];
    let mut frames = FrameBuffer::default();
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => 0,
            Ok(n) => n,
        };
        if n == 0 {
            let _ = tx.send(Event::FeedClosed(id));
            return;
        }
        frames.push(&buf[..n]);
        loop {
            let req = match frames.next_frame() {
                Ok(Some(c)) => FeedRequest::decode(&c).map(Some),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            };
            match req {
                Ok(Some(r)) => {
                    if tx.send(Event::FeedRequest(id, r)).is_err() {
                        return;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    let _ = tx.send(Event::FeedClosed(id));
                    return;
                }
            }
        }
    }
}

fn accept_loop(listener: &TcpListener, tx: &Sender<Event>, stop: &AtomicBool) {
    let mut next: ConnId = 0;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                next += 1;
                let conn = next;
                let reader = stream
                    .set_nonblocking(false)
                    .and_then(|()| stream.set_nodelay(true))
                    .and_then(|()| stream.try_clone());
                let Ok(reader) = reader else {
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                };
                if tx.send(Event::Connected(conn, stream)).is_err() {
                    return;
                }
                let reader_tx = tx.clone();
                let spawned = thread::Builder::new()
                    .name(format!("gateway-read-{conn}"))
                    .spawn(move || read_loop(conn, reader, &reader_tx));
                if spawned.is_err() {
                    // No reader: the core closes the connection.
                    let _ = tx.send(Event::Closed(conn));
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(2)),
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

fn read_loop(conn: ConnId, mut stream: TcpStream, tx: &Sender<Event>) {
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

impl Server {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// What recovery found at start, if the server keeps a log.
    pub fn recovery(&self) -> Option<&RecoveryReport> {
        self.recovery.as_ref()
    }

    /// The feed's address, if the server publishes one.
    pub fn feed_addr(&self) -> Option<SocketAddr> {
        self.feed_addr
    }

    /// Stops the threads, closes every connection, syncs the write-ahead log
    /// if there is one, and returns the matching core with its book (and its
    /// request log, if recording was on). An error if the log failed; the
    /// core then stopped before sending the failed batch's outputs.
    pub fn shutdown(mut self) -> io::Result<Exchange> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(a) = self.acceptor.take() {
            a.join()
                .map_err(|_| io::Error::other("acceptor thread panicked"))?;
        }
        if let Some(a) = self.feed_acceptor.take() {
            a.join()
                .map_err(|_| io::Error::other("feed acceptor thread panicked"))?;
        }
        match self.core.take() {
            Some(c) => c
                .join()
                .map_err(|_| io::Error::other("core thread panicked"))?,
            None => Err(io::Error::other("server already stopped")),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
