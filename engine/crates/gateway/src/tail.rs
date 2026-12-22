//! Following a node's committed log from outside the cluster. A node with a
//! tail port sends each follower every committed record from the one it asks
//! for on, in order, as soon as it knows it is committed; the bytes are those
//! a replica takes ([`ToReplica::Records`]). Any node will do, leader or not:
//! what is committed is the same on all of them, but a follower of the leader
//! learns of it with the leader's next message, a heartbeat later at most. A
//! record that is gone from
//! the node's memory (it is in a snapshot) cannot be sent; the connection is
//! then closed.
//!
//! The follower sends one message, the number of its first record (8 bytes,
//! little-endian), and nothing after it.

use std::collections::BTreeMap;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::client::read_within;
use crate::consensus::Replicated;
use crate::gateway::ConnId;
use crate::machine::{Machine, Wire};
use crate::outbox::Outbox;
use crate::replication::{frame_len, ToReplica, FRAME_HEADER, MAX_BODY};
use crate::storage::Storage;
use crate::wal::{decode_log_record, encode_record, LogRecord};

/// Followers of one node at once, at most.
pub const MAX_FOLLOWERS: usize = 8;
/// Records in one message, at most; one message per step of the node.
const PER_MESSAGE: u64 = 1024;
/// A connection that has not said where to start for this long is closed.
const START_LIMIT: Duration = Duration::from_secs(5);
/// Between two attempts to connect.
const RETRY: Duration = Duration::from_millis(20);
const CONNECT: Duration = Duration::from_millis(200);

/// The followers of a node, as its core thread sees them.
#[derive(Default)]
pub(crate) struct Followers(BTreeMap<ConnId, (Outbox, u64)>);

impl Followers {
    pub fn add(&mut self, id: ConnId, to: Outbox, from: u64) {
        if self.0.len() < MAX_FOLLOWERS && from > 0 {
            self.0.insert(id, (to, from));
        } else {
            to.abort();
        }
    }

    pub fn remove(&mut self, id: ConnId) {
        if let Some((to, _)) = self.0.remove(&id) {
            to.close();
        }
    }

    /// Sends every follower what has been committed since its last message.
    pub fn advance<S: Storage, M: Machine>(&mut self, node: &Replicated<S, M>) {
        let commit = node.commit_index();
        self.0.retain(|_, (to, next)| {
            if *next > commit {
                return true;
            }
            let last = commit.min(*next + PER_MESSAGE - 1);
            let mut bytes = Vec::new();
            for i in *next..=last {
                match node.record(i) {
                    Some(r) => bytes.extend(encode_record(r)),
                    None => {
                        to.abort();
                        return false;
                    }
                }
            }
            *next = last + 1;
            to.push(ToReplica::Records(bytes).encode())
        });
    }
}

/// Reads a new follower's first record number, then waits until it closes
/// its connection. `start` passes the number on; false: nobody listens.
pub(crate) fn serve_follower(mut stream: TcpStream, start: impl FnOnce(u64) -> bool) {
    let mut from = [0u8; 8];
    let asked = stream
        .set_read_timeout(Some(START_LIMIT))
        .and_then(|()| stream.read_exact(&mut from))
        .and_then(|()| stream.set_read_timeout(None));
    if asked.is_ok() && start(u64::from_le_bytes(from)) {
        let mut rest = [0u8; 64];
        // Nothing more is expected; anything but the end closes it too.
        let _ = stream.read(&mut rest);
    }
    let _ = stream.shutdown(Shutdown::Both);
}

/// Follows the committed log from whichever of the nodes it can reach. When
/// a connection is lost it goes on at the next node, after the last record
/// it has.
pub struct Tail {
    nodes: Vec<SocketAddr>,
    at: usize,
    stream: Option<TcpStream>,
    buf: Vec<u8>,
    next: u64,
    retry: Instant,
    /// Connections lost after they had been made.
    pub losses: u64,
}

impl Tail {
    /// Follows from record `from` (1: from the start).
    pub fn new(nodes: Vec<SocketAddr>, from: u64) -> Self {
        Self {
            nodes,
            at: 0,
            stream: None,
            buf: Vec::new(),
            next: from,
            retry: Instant::now(),
            losses: 0,
        }
    }

    /// The node it is connected to, as an index of the list it was given.
    pub fn node(&self) -> Option<usize> {
        self.stream.as_ref().map(|_| self.at)
    }

    fn connect(&mut self) {
        if self.nodes.is_empty() || Instant::now() < self.retry {
            return;
        }
        let from = self.next.to_le_bytes();
        let made = TcpStream::connect_timeout(&self.nodes[self.at], CONNECT).and_then(|mut s| {
            s.write_all(&from)?;
            s.set_nonblocking(true)?;
            Ok(s)
        });
        match made {
            Ok(s) => self.stream = Some(s),
            Err(_) => self.turn(),
        }
    }

    /// To the next node, after a pause.
    fn turn(&mut self) {
        self.stream = None;
        self.buf.clear();
        self.at = (self.at + 1) % self.nodes.len().max(1);
        self.retry = Instant::now() + RETRY;
    }

    /// The records that arrive within `wait`, each once and in order.
    pub fn poll<Q: Wire>(&mut self, wait: Duration) -> Vec<LogRecord<Q>> {
        if self.stream.is_none() {
            self.connect();
        }
        let mut chunk = [0u8; 64 * 1024];
        let read = match self.stream.as_mut() {
            Some(s) => read_within(s, &mut chunk, wait),
            None => {
                std::thread::sleep(wait.min(RETRY));
                return Vec::new();
            }
        };
        let mut out = Vec::new();
        let taken = read.and_then(|n| {
            self.buf.extend_from_slice(&chunk[..n.unwrap_or(0)]);
            self.take(&mut out)
        });
        if taken.is_err() {
            self.losses += 1;
            self.turn();
        }
        out
    }

    /// Takes the whole messages off the front of what has arrived.
    fn take<Q: Wire>(&mut self, out: &mut Vec<LogRecord<Q>>) -> io::Result<()> {
        let bad = |what: &str| io::Error::new(ErrorKind::InvalidData, what.to_string());
        while let Some(len) = frame_len(&self.buf) {
            if !(FRAME_HEADER..=FRAME_HEADER + MAX_BODY).contains(&len) {
                return Err(bad("message length out of range"));
            }
            if self.buf.len() < len {
                break;
            }
            let frame: Vec<u8> = self.buf.drain(..len).collect();
            let ToReplica::Records(bytes) = ToReplica::decode(&frame).map_err(bad)? else {
                return Err(bad("not records"));
            };
            let mut at = 0;
            while at < bytes.len() {
                let (r, used) = decode_log_record::<Q>(&bytes[at..]).map_err(bad)?;
                at += used;
                if r.seq != self.next {
                    return Err(bad("a record is missing"));
                }
                self.next += 1;
                out.push(r);
            }
        }
        Ok(())
    }
}
