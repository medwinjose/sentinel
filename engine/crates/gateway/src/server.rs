//! The TCP server around [`Gateway`]. One acceptor thread, one reader
//! thread per connection, and one core thread that owns the gateway and the
//! order book: readers send what they receive to the core over one channel,
//! the single inbound queue, and only the core touches the book. The server
//! binds loopback addresses only.

use std::collections::HashMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::exchange::Exchange;
use crate::gateway::{ConnId, Gateway, GatewayConfig, Output};

#[derive(Clone, Copy, Debug)]
pub struct ServerConfig {
    /// Must be a loopback address; port 0 picks a free port.
    pub bind: SocketAddr,
    pub gateway: GatewayConfig,
    pub max_connections: usize,
    /// Keep every applied request in the exchange's log.
    pub record_requests: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: SocketAddr::from(([127, 0, 0, 1], 7001)),
            gateway: GatewayConfig::default(),
            max_connections: 64,
            record_requests: false,
        }
    }
}

enum Event {
    Connected(ConnId, TcpStream),
    Data(ConnId, Vec<u8>),
    Closed(ConnId),
}

pub struct Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
    core: Option<JoinHandle<Exchange>>,
}

/// How long the core waits for an event before it runs the timers.
const TICK: Duration = Duration::from_millis(5);

pub fn start(cfg: ServerConfig) -> io::Result<Server> {
    if !cfg.bind.ip().is_loopback() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the gateway binds loopback addresses only",
        ));
    }
    let listener = TcpListener::bind(cfg.bind)?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Event>();

    let acceptor = {
        let stop = Arc::clone(&stop);
        thread::Builder::new()
            .name("gateway-accept".into())
            .spawn(move || accept_loop(&listener, &tx, &stop))?
    };

    let core = {
        let stop = Arc::clone(&stop);
        let exchange = if cfg.record_requests {
            Exchange::new().with_log()
        } else {
            Exchange::new()
        };
        thread::Builder::new()
            .name("gateway-core".into())
            .spawn(move || {
                let mut gw = Gateway::new(cfg.gateway, exchange);
                let mut streams: HashMap<ConnId, TcpStream> = HashMap::new();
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
                        Err(RecvTimeoutError::Timeout) => Vec::new(),
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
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
                gw.into_exchange()
            })?
    };

    Ok(Server {
        addr,
        stop,
        acceptor: Some(acceptor),
        core: Some(core),
    })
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

    /// Stops the threads, closes every connection, and returns the matching
    /// core with its book (and its request log, if recording was on).
    pub fn shutdown(mut self) -> io::Result<Exchange> {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(a) = self.acceptor.take() {
            a.join()
                .map_err(|_| io::Error::other("acceptor thread panicked"))?;
        }
        match self.core.take() {
            Some(c) => c
                .join()
                .map_err(|_| io::Error::other("core thread panicked")),
            None => Err(io::Error::other("server already stopped")),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
