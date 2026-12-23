//! A blocking client of the gateway. It numbers its requests, keeps them
//! until the server says it has applied them, drops report numbers it
//! already has, and after a reconnect resends what the server did not apply
//! and receives what it missed. Every [`CONFIRM_EVERY`] reports it confirms
//! those the caller has taken, so that the server can forget them.

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use crate::feed::{FeedClient, FeedConfig, FeedMsg, FeedRequest};
use crate::machine::Wire;
use crate::protocol::{ClientMessage, FrameBuffer, LogoutReason, Report, Request, ServerMessage};

/// A client of the exchange.
pub type Client = SessionClient<Request, Report>;

/// Reports a client takes between two confirmations.
pub const CONFIRM_EVERY: u64 = 1_000;

pub struct SessionClient<Q, R> {
    addr: SocketAddr,
    client_id: u32,
    heartbeat_ms: u32,
    stream: TcpStream,
    frames: FrameBuffer,
    next_seq: u64,
    last_received: u64,
    /// The last report confirmed, and after how many more the next
    /// confirmation goes out by itself (0: never).
    confirmed: u64,
    confirm_every: u64,
    confirm_first: bool,
    /// The oldest report the server has, if it refused the last logon for
    /// having forgotten what was asked for.
    oldest_kept: Option<u64>,
    /// Requests sent and not yet known to be applied (from a logon
    /// acknowledgement or the answer to a confirmation), by number.
    sent: BTreeMap<u64, Q>,
    inbox: VecDeque<ServerMessage<R>>,
    last_tx: Instant,
}

fn protocol_error(what: String) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, what)
}

/// Opens a connection whose reads and writes do not block. The clients wait
/// by polling instead of with a read timeout: on Windows a receive that
/// times out leaves the socket in an undefined state (it was seen to fail
/// with "overlapped I/O operation is in progress").
fn open(addr: SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// How long a client sleeps between two reads that found nothing.
const POLL: Duration = Duration::from_micros(200);

/// Reads what has arrived, waiting up to `wait`; `None` if nothing came.
pub(crate) fn read_within(
    stream: &mut TcpStream,
    buf: &mut [u8],
    wait: Duration,
) -> io::Result<Option<usize>> {
    let deadline = Instant::now() + wait;
    loop {
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::ConnectionAborted,
                    "server closed the connection",
                ))
            }
            Ok(n) => return Ok(Some(n)),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                thread::sleep(POLL);
            }
            Err(e) => return Err(e),
        }
    }
}

/// Writes all of `bytes` to a non-blocking stream.
fn write_all(stream: &mut TcpStream, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                thread::sleep(POLL);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Puts `request` ahead of the requests the server has not applied, which
/// begin at `next`; those get the numbers after it. Returns the number after
/// the last one.
pub(crate) fn put_first<Q>(sent: &mut BTreeMap<u64, Q>, next: u64, request: Q) -> u64 {
    let rest = std::mem::take(sent).into_values();
    sent.extend((next..).zip(std::iter::once(request).chain(rest)));
    next + sent.len() as u64
}

impl<Q: Wire, R: Wire> SessionClient<Q, R> {
    /// Connects and logs on as `client_id`.
    pub fn connect(addr: SocketAddr, client_id: u32, heartbeat_ms: u32) -> io::Result<Self> {
        let stream = open(addr)?;
        let mut c = Self {
            addr,
            client_id,
            heartbeat_ms,
            stream,
            frames: FrameBuffer::default(),
            next_seq: 1,
            last_received: 0,
            confirmed: 0,
            confirm_every: CONFIRM_EVERY,
            confirm_first: false,
            oldest_kept: None,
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

    /// Requests kept to be sent again after a reconnect.
    pub fn unapplied(&self) -> usize {
        self.sent.len()
    }

    /// After how many reports the client confirms by itself; 0: only when
    /// [`confirm`](Self::confirm) is called, for a caller that must store
    /// the reports first.
    pub fn confirm_every(&mut self, reports: u64) {
        self.confirm_every = reports;
    }

    /// Confirms every report returned so far: the server forgets them.
    pub fn confirm(&mut self) -> io::Result<()> {
        if let Some(request) = Q::confirm(self.last_received) {
            self.confirmed = self.last_received;
            self.send(request)?;
        }
        Ok(())
    }

    /// For a client the server stopped because it had confirmed too little:
    /// the next [`reconnect`](Self::reconnect) confirms every report
    /// returned so far ahead of the requests to be sent again. A client that
    /// confirms by itself does this without being asked.
    pub fn confirm_when_reconnected(&mut self) {
        self.confirm_first = true;
    }

    /// After a logon refused because the server has forgotten reports this
    /// client never received: gives them up, so that the next
    /// [`reconnect`](Self::reconnect) goes on from the oldest one kept.
    /// Returns how many are lost.
    pub fn give_up_forgotten(&mut self) -> u64 {
        let Some(first) = self.oldest_kept.take() else {
            return 0;
        };
        let lost = (first - 1).saturating_sub(self.last_received);
        self.last_received += lost;
        self.confirmed = self.last_received;
        lost
    }

    fn write(&mut self, msg: &ClientMessage<Q>) -> io::Result<()> {
        write_all(&mut self.stream, &msg.encode())?;
        self.last_tx = Instant::now();
        Ok(())
    }

    fn logon(&mut self) -> io::Result<()> {
        self.write(&ClientMessage::Logon {
            client_id: self.client_id,
            next_seq: self.next_seq,
            last_received: self.last_received,
            heartbeat_ms: self.heartbeat_ms,
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match self.read_one(deadline)? {
                Some(ServerMessage::LogonAck { next_expected, .. }) => {
                    // Everything below next_expected was applied.
                    self.sent = self.sent.split_off(&next_expected);
                    if std::mem::take(&mut self.confirm_first) {
                        if let Some(request) = Q::confirm(self.last_received) {
                            self.confirmed = self.last_received;
                            self.next_seq = put_first(&mut self.sent, next_expected, request);
                        }
                    }
                    let resend: Vec<(u64, Q)> = self.sent.iter().map(|(&s, &r)| (s, r)).collect();
                    for (seq, request) in resend {
                        self.write(&ClientMessage::App { seq, request })?;
                    }
                    return Ok(());
                }
                Some(ServerMessage::Logout {
                    reason,
                    first_report,
                    ..
                }) => {
                    self.oldest_kept = (first_report > 0).then_some(first_report);
                    let kept = self.oldest_kept.map(|n| format!(", oldest report {n}"));
                    let kept = kept.unwrap_or_default();
                    return Err(protocol_error(format!("logon refused: {reason:?}{kept}")));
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
    pub fn send(&mut self, request: Q) -> io::Result<u64> {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.sent.insert(seq, request);
        self.write(&ClientMessage::App { seq, request })?;
        Ok(seq)
    }

    /// Sends a request with a chosen number, without recording it (tests of
    /// the server's sequence checks).
    pub fn send_raw(&mut self, msg: &ClientMessage<Q>) -> io::Result<()> {
        self.write(msg)
    }

    /// The next message from the server, waiting up to `timeout` (zero: only
    /// what has already arrived). Reports
    /// already received are dropped; heartbeats are answered and not
    /// returned, nor are the answers to confirmations.
    pub fn recv(&mut self, timeout: Duration) -> io::Result<Option<ServerMessage<R>>> {
        let deadline = Instant::now() + timeout;
        if self.confirm_every > 0 && self.last_received >= self.confirmed + self.confirm_every {
            self.confirm()?;
        }
        loop {
            let msg = match self.inbox.pop_front() {
                Some(m) => Some(m),
                None => self.read_one(deadline)?,
            };
            match msg {
                None => return Ok(None),
                Some(ServerMessage::Heartbeat) => {}
                Some(ServerMessage::App { seq, .. }) if seq <= self.last_received => {}
                Some(m @ ServerMessage::App { seq, report }) => {
                    self.last_received = seq;
                    if let Some((_, request)) = report.as_confirmed() {
                        self.sent = self.sent.split_off(&(request + 1));
                    } else {
                        return Ok(Some(m));
                    }
                }
                Some(m) => {
                    if let ServerMessage::Logout { reason, .. } = m {
                        self.confirm_first |=
                            reason == LogoutReason::Unconfirmed && self.confirm_every > 0;
                    }
                    return Ok(Some(m));
                }
            }
        }
    }

    /// Reads until one message is complete or the deadline passes; sends a
    /// heartbeat when the client has been quiet for half the interval.
    fn read_one(&mut self, deadline: Instant) -> io::Result<Option<ServerMessage<R>>> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(content) = self
                .frames
                .next_frame()
                .map_err(|e| protocol_error(e.to_string()))?
            {
                return ServerMessage::decode(&content)
                    .map(Some)
                    .map_err(|e| protocol_error(e.to_string()));
            }
            let now = Instant::now();
            if now.duration_since(self.last_tx)
                >= Duration::from_millis(u64::from(self.heartbeat_ms) / 2)
            {
                self.write(&ClientMessage::Heartbeat)?;
            }
            let wait = deadline.saturating_duration_since(now).min(
                Duration::from_millis(u64::from(self.heartbeat_ms) / 4)
                    .max(Duration::from_millis(1)),
            );
            match read_within(&mut self.stream, &mut buf, wait)? {
                Some(n) => self.frames.push(&buf[..n]),
                // The socket was read at least once, also with no time to
                // wait: what had arrived is not missed.
                None if Instant::now() >= deadline => return Ok(None),
                None => {}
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
        self.stream = open(self.addr)?;
        self.logon()
    }

    /// As [`reconnect`](Self::reconnect), to another address (a restarted
    /// server).
    pub fn reconnect_to(&mut self, addr: SocketAddr) -> io::Result<()> {
        self.addr = addr;
        self.reconnect()
    }

    /// Logs out and waits for the server's logout.
    pub fn logout(mut self) -> io::Result<()> {
        self.write(&ClientMessage::Logout)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Some(m) = self.read_one(deadline)? {
            if matches!(m, ServerMessage::Logout { .. }) {
                return Ok(());
            }
        }
        Err(io::Error::new(
            ErrorKind::TimedOut,
            "no logout acknowledgement",
        ))
    }
}

/// A blocking subscriber of the market-data feed: reads the feed, rebuilds
/// the book with a [`FeedClient`], and sends its requests for missing
/// messages and snapshots.
pub struct FeedSubscriber {
    stream: TcpStream,
    frames: FrameBuffer,
    client: FeedClient,
    started: Instant,
}

impl FeedSubscriber {
    pub fn connect(addr: SocketAddr, cfg: FeedConfig) -> io::Result<Self> {
        let stream = open(addr)?;
        let mut s = Self {
            stream,
            frames: FrameBuffer::default(),
            client: FeedClient::new(cfg),
            started: Instant::now(),
        };
        let first = s.client.start(0);
        s.send(&first)?;
        Ok(s)
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn send(&mut self, reqs: &[FeedRequest]) -> io::Result<()> {
        for r in reqs {
            write_all(&mut self.stream, &r.encode())?;
        }
        Ok(())
    }

    /// Handles what arrives within `timeout`, then the
    /// client's timers. An error means the connection is unusable.
    pub fn poll(&mut self, timeout: Duration) -> io::Result<()> {
        self.poll_messages(timeout).map(drop)
    }

    /// As [`poll`](Self::poll); returns every message that arrived.
    pub fn poll_messages(&mut self, timeout: Duration) -> io::Result<Vec<FeedMsg>> {
        let mut seen = Vec::new();
        let mut buf = [0u8; 8192];
        if let Some(n) = read_within(&mut self.stream, &mut buf, timeout)? {
            self.frames.push(&buf[..n]);
        }
        while let Some(frame) = self
            .frames
            .next_frame()
            .map_err(|e| protocol_error(e.to_string()))?
        {
            let msg = FeedMsg::decode(&frame).map_err(|e| protocol_error(e.to_string()))?;
            seen.push(msg);
            let now = self.now_ms();
            let reqs = self.client.on_msg(msg, now);
            self.send(&reqs)?;
        }
        let now = self.now_ms();
        let reqs = self.client.on_tick(now);
        self.send(&reqs)?;
        Ok(seen)
    }

    pub fn client(&self) -> &FeedClient {
        &self.client
    }
}
