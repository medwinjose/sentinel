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
//! core or the others. Answers to a subscriber's requests wait in a queue of
//! their own that is written first and drops nothing, so a subscriber can
//! recover while its other queue is full; one that lets `MAX_ANSWERS` answers
//! pile up is disconnected.
//!
//! With a log directory, the server first recovers the gateway's state from
//! the snapshot and write-ahead log there, then appends every request the
//! core applies to the log before it sends any output of that request
//! (reports, fills, feed messages), syncing as the policy says.

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SendError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::exchange::Exchange;
use crate::feed::DEFAULT_RING;
pub use crate::feed_server::MAX_ANSWERS;
use crate::feed_server::{accept_subscribers, Feed, FeedEvent};
use crate::gateway::{ConnId, Gateway, GatewayConfig, Output};
use crate::instruments::{ServerMetrics, Stage};
use crate::intake::{read_client, Slot};
use crate::outbox::Outbox;
use crate::snapshot::{recover, DurableConfig, RecoveryReport};
use crate::storage::DirStorage;
use crate::telemetry::{serve, Endpoint, Gauge, Page, Registry};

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
    /// Address of the metrics endpoint (loopback only); none: nothing is
    /// measured.
    pub metrics_bind: Option<SocketAddr>,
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
            metrics_bind: None,
        }
    }
}

enum Event {
    Connected(ConnId, Outbox),
    Data(ConnId, Vec<u8>, Slot),
    Closed(ConnId),
    Feed(FeedEvent),
}

/// An event and when it reached this process.
struct Arrived {
    at: Instant,
    event: Event,
}

/// The core's inbound queue as the threads that fill it see it.
#[derive(Clone)]
struct Inbox {
    tx: Sender<Arrived>,
    /// Events waiting, when measured.
    depth: Option<Arc<Gauge>>,
}

impl Inbox {
    fn send(&self, event: Event) -> Result<(), SendError<Arrived>> {
        if let Some(d) = &self.depth {
            d.add(1);
        }
        self.tx.send(Arrived {
            at: Instant::now(),
            event,
        })
    }
}

pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    feed_addr: Option<SocketAddr>,
    acceptor: Option<JoinHandle<()>>,
    feed_acceptor: Option<JoinHandle<()>>,
    core: Option<JoinHandle<io::Result<Exchange>>>,
    recovery: Option<RecoveryReport>,
    endpoint: Option<Endpoint>,
}

/// How long the core waits for an event before it runs the timers.
const TICK: Duration = Duration::from_millis(5);

pub fn start(cfg: ServerConfig) -> io::Result<Server> {
    let public = |a: SocketAddr| !a.ip().is_loopback();
    if public(cfg.bind) || cfg.feed_bind.is_some_and(public) || cfg.metrics_bind.is_some_and(public)
    {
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
            gw.clear_stats();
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
    let (tx, rx) = mpsc::channel::<Arrived>();
    let (mut metrics, endpoint) = match cfg.metrics_bind {
        Some(a) => {
            let mut registry = Registry::default();
            let m = ServerMetrics::new(&mut registry);
            let page = Page {
                registry,
                traces: None,
            };
            (Some(m), Some(serve(a, Arc::new(page))?))
        }
        None => (None, None),
    };
    let tx = Inbox {
        tx,
        depth: metrics.as_ref().map(|m| m.inbound.clone()),
    };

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
                    .spawn(move || {
                        accept_subscribers(&l, &stop, move |e| tx.send(Event::Feed(e)).is_ok());
                    })?,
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
                let mut streams: HashMap<ConnId, Outbox> = HashMap::new();
                let mut feed = Feed::new(
                    cfg.feed_ring,
                    cfg.feed_queue,
                    cfg.max_connections,
                    cfg.feed_heartbeat_ms,
                );
                let started = Instant::now();
                let now = || started.elapsed().as_millis() as u64;
                while !stop.load(Ordering::Relaxed) {
                    let event = rx.recv_timeout(TICK);
                    // The times of an event that brings bytes from a client.
                    let mut timed: Option<(Instant, Instant)> = None;
                    if let (Some(m), Ok(a)) = (&metrics, &event) {
                        m.inbound.add(-1);
                        if matches!(a.event, Event::Data(..)) {
                            timed = Some((a.at, Instant::now()));
                        }
                    }
                    let before = gw.stats().requests;
                    let outputs = match event.map(|a| a.event) {
                        Ok(Event::Connected(conn, stream)) => {
                            if streams.len() >= cfg.max_connections {
                                stream.abort();
                            } else {
                                streams.insert(conn, stream);
                                gw.on_connect(conn, now());
                            }
                            Vec::new()
                        }
                        Ok(Event::Data(conn, bytes, _slot)) => gw.on_data(conn, &bytes, now()),
                        Ok(Event::Closed(conn)) => {
                            gw.on_disconnect(conn);
                            if let Some(s) = streams.remove(&conn) {
                                s.close();
                            }
                            Vec::new()
                        }
                        Ok(Event::Feed(e)) => {
                            feed.on_event(e, gw.exchange().book(), metrics.as_ref());
                            Vec::new()
                        }
                        Err(RecvTimeoutError::Timeout) => Vec::new(),
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    // Only batches that applied a request are measured.
                    let mut timed = timed.filter(|_| gw.stats().requests > before);
                    if let (Some(m), Some((at, start))) = (&metrics, timed) {
                        m.stage(Stage::Queue, start - at);
                    }
                    let mut lap = |metrics: &Option<ServerMetrics>, stage: Stage| {
                        if let (Some(m), Some((_, last))) = (metrics, timed.as_mut()) {
                            let now = Instant::now();
                            m.stage(stage, now - *last);
                            *last = now;
                        }
                    };
                    lap(&metrics, Stage::Apply);
                    // Write-ahead: what this event applied is logged (and
                    // synced, as the policy says) before any output of it.
                    if let Some(d) = durable.as_mut() {
                        if let Err(e) = d.log_applied(&mut gw) {
                            failure = Some(e);
                            break;
                        }
                    }
                    lap(&metrics, Stage::Log);
                    // Market data of whatever the event applied.
                    let (trades, levels) = gw.exchange_mut().take_market_data();
                    feed.publish(gw.exchange().book(), &trades, &levels, metrics.as_ref());
                    if feed_addr.is_some() {
                        feed.on_tick(now(), metrics.as_ref());
                    }
                    let ticks = gw.on_tick(now());
                    for o in outputs.into_iter().chain(ticks) {
                        match o {
                            Output::Send(conn, bytes) => {
                                let failed = streams.get(&conn).is_some_and(|s| !s.push(bytes));
                                if failed {
                                    gw.on_disconnect(conn);
                                    if let Some(s) = streams.remove(&conn) {
                                        s.close();
                                    }
                                }
                            }
                            Output::Close(conn) => {
                                if let Some(s) = streams.remove(&conn) {
                                    s.close();
                                }
                            }
                        }
                    }
                    lap(&metrics, Stage::Send);
                    if let Some(m) = metrics.as_mut() {
                        if let Some((at, last)) = timed {
                            m.stage(Stage::Total, last - at);
                        }
                        m.show(gw.stats());
                        m.connections.set(streams.len() as u64);
                        m.subscribers.set(feed.subscribers() as u64);
                        if let Some(d) = &durable {
                            let (records, syncs) = d.wal().counts();
                            m.log_records.set(records);
                            m.log_syncs.set(syncs);
                        }
                    }
                }
                streams.values().for_each(Outbox::close);
                streams.values().for_each(Outbox::wait_closed);
                drop(feed);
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
        endpoint,
    })
}

fn accept_loop(listener: &TcpListener, tx: &Inbox, stop: &AtomicBool) {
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
                let Ok(outbox) = Outbox::start(stream, format!("gateway-write-{conn}")) else {
                    let _ = reader.shutdown(Shutdown::Both);
                    continue;
                };
                if tx.send(Event::Connected(conn, outbox.clone())).is_err() {
                    return;
                }
                let reader_tx = tx.clone();
                let spawned = thread::Builder::new()
                    .name(format!("gateway-read-{conn}"))
                    .spawn(move || read_loop(conn, reader, &outbox, &reader_tx));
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

fn read_loop(conn: ConnId, stream: TcpStream, outbox: &Outbox, tx: &Inbox) {
    let forward = |bytes, slot| tx.send(Event::Data(conn, bytes, slot)).is_ok();
    if read_client(stream, outbox, forward) {
        let _ = tx.send(Event::Closed(conn));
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

    /// The metrics endpoint's address, if there is one.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.endpoint.as_ref().map(Endpoint::local_addr)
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
