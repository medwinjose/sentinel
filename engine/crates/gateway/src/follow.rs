//! A client that follows the leader of a cluster, without I/O ([`Session`])
//! and over TCP ([`Link`]). It numbers its requests, resends what a new
//! leader has not applied, drops reports it has, and keeps the connection
//! alive. A process that starts again under the same client id does not know
//! its next request number: it asks for it with its first logon and is sent
//! every report again that it had not confirmed. The session confirms what
//! earlier calls returned, every [`CONFIRM_EVERY`] reports.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read, Write};
use std::marker::PhantomData;
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use crate::client::{put_first, CONFIRM_EVERY};
use crate::machine::Wire;
use crate::protocol::{ClientMessage, FrameBuffer, LogoutReason, ServerMessage};
use crate::snapshot::MAX_COUNTER;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event<R> {
    /// Logged on: requests are sent from now on.
    Up,
    Report(R),
    /// The connection is of no use; close it. The leader's port, if the
    /// node named one.
    Down(Option<u16>),
}

pub struct Session<Q, R> {
    id: u32,
    heartbeat_ms: u32,
    /// The number of the next request; `None` until the first logon is
    /// answered.
    next_seq: Option<u64>,
    last_received: u64,
    /// The last report confirmed, and after how many more the next
    /// confirmation goes out by itself (0: never).
    confirmed: u64,
    pub confirm_every: u64,
    /// The server stopped this client because it had confirmed too little:
    /// the next logon confirms what earlier calls returned, ahead of the
    /// requests to be sent again.
    pub confirm_first: bool,
    /// Reports the server had forgotten before this client asked for them.
    pub missed: u64,
    /// Requests not known to be applied.
    sent: BTreeMap<u64, Q>,
    /// Requests made before the next number was known.
    early: Vec<Q>,
    frames: FrameBuffer,
    up: bool,
    last_tx: u64,
    last_rx: u64,
    reports: PhantomData<R>,
}

impl<Q: Wire, R: Wire> Session<Q, R> {
    pub fn new(id: u32, heartbeat_ms: u32) -> Self {
        Self {
            id,
            heartbeat_ms,
            next_seq: None,
            last_received: 0,
            confirmed: 0,
            confirm_every: CONFIRM_EVERY,
            confirm_first: false,
            missed: 0,
            sent: BTreeMap::new(),
            early: Vec::new(),
            frames: FrameBuffer::default(),
            up: false,
            last_tx: 0,
            last_rx: 0,
            reports: PhantomData,
        }
    }

    pub fn up(&self) -> bool {
        self.up
    }

    /// A connection opened: the bytes to send first.
    pub fn open(&mut self, now: u64) -> Vec<u8> {
        self.frames = FrameBuffer::default();
        self.up = false;
        self.last_tx = now;
        self.last_rx = now;
        ClientMessage::<Q>::Logon {
            client_id: self.id,
            // The server takes any number from the one it expects up.
            next_seq: self.next_seq.unwrap_or(MAX_COUNTER),
            last_received: self.last_received,
            heartbeat_ms: self.heartbeat_ms,
        }
        .encode()
    }

    /// The connection closed.
    pub fn closed(&mut self) {
        self.up = false;
    }

    /// Makes a request; the bytes to send now (none while not logged on:
    /// the request goes out after the next logon).
    pub fn send(&mut self, request: Q, now: u64) -> Vec<u8> {
        let Some(seq) = self.next_seq.as_mut() else {
            self.early.push(request);
            return Vec::new();
        };
        let msg = ClientMessage::App { seq: *seq, request };
        self.sent.insert(*seq, request);
        *seq += 1;
        if !self.up {
            return Vec::new();
        }
        self.last_tx = now;
        msg.encode()
    }

    /// Bytes from the server: what they say, and the bytes to answer with.
    pub fn on_data(&mut self, bytes: &[u8], now: u64) -> (Vec<Event<R>>, Vec<u8>) {
        self.frames.push(bytes);
        self.last_rx = now;
        let (mut events, mut out) = (Vec::new(), Vec::new());
        // What earlier calls returned.
        let taken = self.last_received;
        loop {
            let msg = match self.frames.next_frame() {
                Ok(Some(c)) => ServerMessage::<R>::decode(&c),
                Ok(None) => break,
                Err(e) => Err(e),
            };
            match msg {
                Ok(ServerMessage::LogonAck { next_expected, .. }) => {
                    self.sent = self.sent.split_off(&next_expected);
                    self.next_seq.get_or_insert(next_expected);
                    if std::mem::take(&mut self.confirm_first) {
                        if let Some(request) = Q::confirm(taken) {
                            self.confirmed = taken;
                            let next = put_first(&mut self.sent, next_expected, request);
                            self.next_seq = Some(next);
                        }
                    }
                    self.up = true;
                    for (&seq, &request) in &self.sent {
                        out.extend(ClientMessage::App { seq, request }.encode());
                    }
                    for request in std::mem::take(&mut self.early) {
                        out.extend(self.send(request, now));
                    }
                    self.last_tx = now;
                    events.push(Event::Up);
                }
                Ok(ServerMessage::App { seq, report }) => {
                    if seq == self.last_received + 1 {
                        self.last_received = seq;
                        match report.as_confirmed() {
                            Some((_, n)) => self.sent = self.sent.split_off(&(n + 1)),
                            None => events.push(Event::Report(report)),
                        }
                    }
                }
                Ok(ServerMessage::Heartbeat) => {}
                Ok(ServerMessage::Logout {
                    reason,
                    leader_port,
                    first_report,
                }) => {
                    self.up = false;
                    self.confirm_first |=
                        reason == LogoutReason::Unconfirmed && self.confirm_every > 0;
                    if first_report > self.last_received + 1 {
                        self.missed += first_report - 1 - self.last_received;
                        self.last_received = first_report - 1;
                        self.confirmed = self.last_received;
                    }
                    events.push(Event::Down((leader_port > 0).then_some(leader_port)));
                    break;
                }
                Err(_) => {
                    self.up = false;
                    events.push(Event::Down(None));
                    break;
                }
            }
        }
        if self.up && self.confirm_every > 0 && taken >= self.confirmed + self.confirm_every {
            if let Some(request) = Q::confirm(taken) {
                self.confirmed = taken;
                out.extend(self.send(request, now));
            }
        }
        (events, out)
    }

    /// Call it regularly while connected: a heartbeat when one is due, or
    /// `None` if the server has been silent for too long.
    pub fn on_tick(&mut self, now: u64) -> Option<Vec<u8>> {
        let beat = u64::from(self.heartbeat_ms);
        if now.saturating_sub(self.last_rx) > 2 * beat {
            self.up = false;
            return None;
        }
        if self.up && now.saturating_sub(self.last_tx) >= beat / 2 {
            self.last_tx = now;
            return Some(ClientMessage::<Q>::Heartbeat.encode());
        }
        Some(Vec::new())
    }
}

const CONNECT: Duration = Duration::from_millis(200);
/// Between two attempts to connect.
const RETRY_MS: u64 = 50;
/// Between two looks at a quiet connection.
const PAUSE: Duration = Duration::from_millis(1);

/// A session over TCP. One thread; the caller polls.
pub struct Link<Q, R> {
    session: Session<Q, R>,
    nodes: Vec<SocketAddr>,
    target: usize,
    stream: Option<TcpStream>,
    /// Bytes the socket would not take yet.
    unsent: Vec<u8>,
    retry_at: u64,
    started: Instant,
    /// The connection has been logged on.
    was_up: bool,
    /// Times a connection was lost after it had been logged on.
    pub losses: u64,
}

impl<Q: Wire, R: Wire> Link<Q, R> {
    pub fn new(id: u32, heartbeat_ms: u32, nodes: Vec<SocketAddr>) -> Self {
        Self {
            session: Session::new(id, heartbeat_ms),
            nodes,
            target: 0,
            stream: None,
            unsent: Vec::new(),
            retry_at: 0,
            started: Instant::now(),
            was_up: false,
            losses: 0,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Logged on to the leader.
    pub fn up(&self) -> bool {
        self.session.up()
    }

    /// The node this client is logged on to: the leader.
    pub fn leader(&self) -> Option<SocketAddr> {
        let s = self.stream.as_ref().filter(|_| self.up())?;
        s.peer_addr().ok()
    }

    pub fn send(&mut self, request: Q) {
        let bytes = self.session.send(request, self.now_ms());
        self.write(&bytes);
    }

    fn lose(&mut self) {
        self.stream = None;
        self.unsent.clear();
        self.session.closed();
        self.losses += u64::from(std::mem::take(&mut self.was_up));
        self.retry_at = self.now_ms() + RETRY_MS;
    }

    fn write(&mut self, bytes: &[u8]) {
        self.unsent.extend_from_slice(bytes);
        while !self.unsent.is_empty() {
            let Some(s) = self.stream.as_mut() else {
                self.unsent.clear();
                return;
            };
            match s.write(&self.unsent) {
                Ok(n) if n > 0 => {
                    self.unsent.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => return,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                _ => return self.lose(),
            }
        }
    }

    fn connect(&mut self) {
        let now = self.now_ms();
        if now < self.retry_at || self.nodes.is_empty() {
            return;
        }
        self.retry_at = now + RETRY_MS;
        let addr = self.nodes[self.target % self.nodes.len()];
        // Unless a node names the leader, the next attempt tries the next
        // one.
        self.target = (self.target + 1) % self.nodes.len();
        let open = TcpStream::connect_timeout(&addr, CONNECT).and_then(|s| {
            s.set_nodelay(true)?;
            s.set_nonblocking(true)?;
            Ok(s)
        });
        if let Ok(s) = open {
            self.stream = Some(s);
            let hello = self.session.open(self.now_ms());
            self.write(&hello);
        }
    }

    /// Keeps the session going and returns the reports that arrived, after
    /// at most about `wait` if none did.
    pub fn poll(&mut self, wait: Duration) -> Vec<R> {
        let deadline = Instant::now() + wait;
        let mut buf = [0u8; 16 * 1024];
        loop {
            let mut reports = Vec::new();
            if self.stream.is_none() {
                self.connect();
            }
            match self.session.on_tick(self.now_ms()) {
                Some(b) => self.write(&b),
                None if self.stream.is_some() => self.lose(),
                None => {}
            }
            let read = self.stream.as_mut().map(|s| s.read(&mut buf));
            match read {
                Some(Ok(n)) if n > 0 => {
                    let (events, out) = self.session.on_data(&buf[..n], self.now_ms());
                    self.write(&out);
                    for e in events {
                        match e {
                            Event::Up => self.was_up = true,
                            Event::Report(r) => reports.push(r),
                            Event::Down(leader) => {
                                let named = |p: u16| self.nodes.iter().position(|a| a.port() == p);
                                if let Some(i) = leader.and_then(named) {
                                    self.target = i;
                                }
                                self.lose();
                            }
                        }
                    }
                }
                Some(Err(e))
                    if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Some(_) => self.lose(),
                None => {}
            }
            if !reports.is_empty() || Instant::now() >= deadline {
                return reports;
            }
            thread::sleep(PAUSE);
        }
    }
}
