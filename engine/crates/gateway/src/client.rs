//! A blocking client of the gateway. It numbers its requests, keeps them
//! until the server confirms it has applied them, drops report numbers it
//! already has, and after a reconnect resends what the server did not apply
//! and receives what it missed.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::protocol::{ClientMsg, FrameBuffer, Request, ServerMsg};

pub struct Client {
    addr: SocketAddr,
    client_id: u32,
    heartbeat_ms: u32,
    stream: TcpStream,
    frames: FrameBuffer,
    next_seq: u64,
    last_received: u64,
    /// Requests sent and not yet confirmed as applied (by a logon
    /// acknowledgement), by number.
    sent: BTreeMap<u64, Request>,
    inbox: VecDeque<ServerMsg>,
    last_tx: Instant,
}

fn protocol_error(what: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what)
}

impl Client {
    /// Connects and logs on as `client_id`.
    pub fn connect(addr: SocketAddr, client_id: u32, heartbeat_ms: u32) -> io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let mut c = Self {
            addr,
            client_id,
            heartbeat_ms,
            stream,
            frames: FrameBuffer::default(),
            next_seq: 1,
            last_received: 0,
            sent: BTreeMap::new(),
            inbox: VecDeque::new(),
            last_tx: Instant::now(),
        };
        c.logon()?;
        Ok(c)
    }

    pub fn last_received(&self) -> u64 {
        self.last_received
    }

    fn write(&mut self, msg: &ClientMsg) -> io::Result<()> {
        self.stream.write_all(&msg.encode())?;
        self.last_tx = Instant::now();
        Ok(())
    }

    fn logon(&mut self) -> io::Result<()> {
        self.write(&ClientMsg::Logon {
            client_id: self.client_id,
            next_seq: self.next_seq,
            last_received: self.last_received,
            heartbeat_ms: self.heartbeat_ms,
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.read_one(deadline)? {
                Some(ServerMsg::LogonAck { next_expected, .. }) => {
                    // Everything below next_expected was applied.
                    self.sent = self.sent.split_off(&next_expected);
                    let resend: Vec<(u64, Request)> =
                        self.sent.iter().map(|(&s, &r)| (s, r)).collect();
                    for (seq, request) in resend {
                        self.write(&ClientMsg::App { seq, request })?;
                    }
                    return Ok(());
                }
                Some(ServerMsg::Logout { reason }) => {
                    return Err(protocol_error(format!("logon refused: {reason:?}")))
                }
                Some(other) => self.inbox.push_back(other),
                None => {
                    return Err(io::Error::new(
                        ErrorKind::TimedOut,
                        "no logon acknowledgement",
                    ))
                }
            }
        }
    }

    /// Sends a request; returns its number.
    pub fn send(&mut self, request: Request) -> io::Result<u64> {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.sent.insert(seq, request);
        self.write(&ClientMsg::App { seq, request })?;
        Ok(seq)
    }

    /// Sends a request with a chosen number, without recording it (tests of
    /// the server's sequence checks).
    pub fn send_raw(&mut self, msg: &ClientMsg) -> io::Result<()> {
        self.write(msg)
    }

    /// The next message from the server, waiting up to `timeout`. Reports
    /// already received are dropped; heartbeats are answered and not
    /// returned.
    pub fn recv(&mut self, timeout: Duration) -> io::Result<Option<ServerMsg>> {
        let deadline = Instant::now() + timeout;
        loop {
            let msg = match self.inbox.pop_front() {
                Some(m) => Some(m),
                None => self.read_one(deadline)?,
            };
            match msg {
                None => return Ok(None),
                Some(ServerMsg::Heartbeat) => {}
                Some(ServerMsg::App { seq, .. }) if seq <= self.last_received => {}
                Some(m @ ServerMsg::App { seq, .. }) => {
                    self.last_received = seq;
                    return Ok(Some(m));
                }
                Some(m) => return Ok(Some(m)),
            }
        }
    }

    /// Reads until one message is complete or the deadline passes; sends a
    /// heartbeat when the client has been quiet for half the interval.
    fn read_one(&mut self, deadline: Instant) -> io::Result<Option<ServerMsg>> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(content) = self
                .frames
                .next_frame()
                .map_err(|e| protocol_error(e.to_string()))?
            {
                return ServerMsg::decode(&content)
                    .map(Some)
                    .map_err(|e| protocol_error(e.to_string()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            if now.duration_since(self.last_tx)
                >= Duration::from_millis(u64::from(self.heartbeat_ms) / 2)
            {
                self.write(&ClientMsg::Heartbeat)?;
            }
            let wait = (deadline - now).min(
                Duration::from_millis(u64::from(self.heartbeat_ms) / 4)
                    .max(Duration::from_millis(1)),
            );
            self.stream.set_read_timeout(Some(wait))?;
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::ConnectionAborted,
                        "server closed the connection",
                    ))
                }
                Ok(n) => self.frames.push(&buf[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Drops the connection without logging out (as a failure would).
    pub fn disconnect(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        self.frames = FrameBuffer::default();
        self.inbox.clear();
    }

    /// Opens a new connection and logs on again: the server replays the
    /// reports after the last one received, and the client resends the
    /// requests the server had not applied.
    pub fn reconnect(&mut self) -> io::Result<()> {
        self.disconnect();
        self.stream = TcpStream::connect(self.addr)?;
        self.stream.set_nodelay(true)?;
        self.logon()
    }

    /// Logs out and waits for the server's logout.
    pub fn logout(mut self) -> io::Result<()> {
        self.write(&ClientMsg::Logout)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Some(m) = self.read_one(deadline)? {
            if matches!(m, ServerMsg::Logout { .. }) {
                return Ok(());
            }
        }
        Err(io::Error::new(
            ErrorKind::TimedOut,
            "no logout acknowledgement",
        ))
    }
}
