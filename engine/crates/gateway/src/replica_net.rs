//! Replicas on their own threads: behind channels ([`ThreadLink`]), or as a
//! server on a loopback TCP port that the sequencer side connects to
//! ([`serve`], [`TcpLink`]). Both carry the frames of `replication`.
//!
//! Over TCP the replica never blocks on a write: its reports wait in a
//! buffer that is written whenever the socket takes bytes, while it keeps
//! reading. So the sequencer side may block on a write without the two
//! sides waiting for each other.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::replication::{frame_len, Replica, ReplicaLink, FRAME_HEADER, MAX_BODY};

const IDLE: Duration = Duration::from_micros(200);

/// A replica on its own thread, fed through channels. Dropping the link
/// ends the thread.
pub struct ThreadLink {
    to: Option<Sender<Vec<u8>>>,
    from: Receiver<Vec<u8>>,
    handle: Option<JoinHandle<Replica>>,
}

impl ThreadLink {
    pub fn spawn(mut replica: Replica) -> io::Result<Self> {
        let (to, inbox) = mpsc::channel::<Vec<u8>>();
        let (outbox, from) = mpsc::channel::<Vec<u8>>();
        let handle = thread::Builder::new()
            .name("replica".into())
            .spawn(move || {
                while let Ok(frame) = inbox.recv() {
                    for r in replica.on_frame(&frame) {
                        if outbox.send(r.encode()).is_err() {
                            return replica;
                        }
                    }
                }
                replica
            })?;
        Ok(Self {
            to: Some(to),
            from,
            handle: Some(handle),
        })
    }

    /// Ends the thread after the frames already sent and returns the
    /// replica.
    pub fn stop(mut self) -> Option<Replica> {
        self.to = None;
        self.handle.take().and_then(|h| h.join().ok())
    }
}

impl ReplicaLink for ThreadLink {
    fn send(&mut self, frame: Vec<u8>) -> io::Result<()> {
        match &self.to {
            Some(to) => to
                .send(frame)
                .map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "replica thread ended")),
            None => Err(io::Error::new(ErrorKind::BrokenPipe, "link stopped")),
        }
    }

    fn try_recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self.from.try_recv() {
            Ok(f) => Ok(Some(f)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(io::Error::new(
                ErrorKind::BrokenPipe,
                "replica thread ended",
            )),
        }
    }
}

fn loopback_only(addr: SocketAddr) -> io::Result<()> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidInput,
            "replicas bind and connect to loopback addresses only",
        ))
    }
}

/// Takes the first whole frame off the front of a byte stream; an
/// impossible length is an error (the connection is then closed).
fn take_frame(buf: &mut Vec<u8>) -> io::Result<Option<Vec<u8>>> {
    match frame_len(buf) {
        Some(n) if !(FRAME_HEADER..=8 + 1 + MAX_BODY).contains(&n) => Err(io::Error::new(
            ErrorKind::InvalidData,
            "replication frame length out of range",
        )),
        Some(n) if buf.len() >= n => Ok(Some(buf.drain(..n).collect())),
        _ => Ok(None),
    }
}

/// Reads what the socket has; false once the peer has closed.
fn read_available(stream: &mut TcpStream, buf: &mut Vec<u8>) -> io::Result<bool> {
    let mut chunk = [0u8; 64 * 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(false),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(true),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Writes as much of `out` as the socket takes now.
fn write_available(stream: &mut TcpStream, out: &mut Vec<u8>) -> io::Result<()> {
    while !out.is_empty() {
        match stream.write(out) {
            Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "peer closed")),
            Ok(n) => {
                out.drain(..n);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(()),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A replica serving one connection from the sequencer side.
pub struct ReplicaServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<io::Result<Replica>>>,
}

impl ReplicaServer {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops the server and returns the replica.
    pub fn stop(mut self) -> io::Result<Replica> {
        self.stop.store(true, Ordering::Relaxed);
        match self.handle.take().map(JoinHandle::join) {
            Some(Ok(r)) => r,
            _ => Err(io::Error::other("replica server thread failed")),
        }
    }
}

impl Drop for ReplicaServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Serves `replica` on a loopback address (port 0 picks one): accepts one
/// connection and handles its frames until it closes or `stop` is called.
pub fn serve(bind: SocketAddr, mut replica: Replica) -> io::Result<ReplicaServer> {
    loopback_only(bind)?;
    let listener = TcpListener::bind(bind)?;
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let handle = thread::Builder::new().name("replica-tcp".into()).spawn(
        move || -> io::Result<Replica> {
            let mut stream = loop {
                if flag.load(Ordering::Relaxed) {
                    return Ok(replica);
                }
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(IDLE),
                    Err(e) => return Err(e),
                }
            };
            stream.set_nonblocking(true)?;
            stream.set_nodelay(true)?;
            let mut inbuf = Vec::new();
            let mut out = Vec::new();
            while !flag.load(Ordering::Relaxed) {
                let open = read_available(&mut stream, &mut inbuf)?;
                let mut busy = false;
                while let Some(f) = take_frame(&mut inbuf)? {
                    busy = true;
                    for r in replica.on_frame(&f) {
                        out.extend(r.encode());
                    }
                }
                write_available(&mut stream, &mut out)?;
                if !open {
                    break;
                }
                if !busy {
                    thread::sleep(IDLE);
                }
            }
            Ok(replica)
        },
    )?;
    Ok(ReplicaServer {
        addr,
        stop,
        handle: Some(handle),
    })
}

/// The sequencer side's TCP connection to a replica server.
pub struct TcpLink {
    stream: TcpStream,
    inbuf: Vec<u8>,
}

impl TcpLink {
    pub fn connect(addr: SocketAddr) -> io::Result<Self> {
        loopback_only(addr)?;
        let stream = TcpStream::connect(addr)?;
        stream.set_nonblocking(true)?;
        stream.set_nodelay(true)?;
        Ok(Self {
            stream,
            inbuf: Vec::new(),
        })
    }
}

impl ReplicaLink for TcpLink {
    fn send(&mut self, frame: Vec<u8>) -> io::Result<()> {
        let mut out = frame;
        loop {
            write_available(&mut self.stream, &mut out)?;
            if out.is_empty() {
                return Ok(());
            }
            thread::sleep(IDLE);
        }
    }

    fn try_recv(&mut self) -> io::Result<Option<Vec<u8>>> {
        if let Some(f) = take_frame(&mut self.inbuf)? {
            return Ok(Some(f));
        }
        if !read_available(&mut self.stream, &mut self.inbuf)? {
            return Err(io::Error::new(ErrorKind::BrokenPipe, "replica closed"));
        }
        take_frame(&mut self.inbuf)
    }
}

/// Waits for `f` to return true, polling; false after `limit`.
pub fn wait_until(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let start = std::time::Instant::now();
    loop {
        if f() {
            return true;
        }
        if start.elapsed() > limit {
            return false;
        }
        thread::sleep(IDLE);
    }
}
