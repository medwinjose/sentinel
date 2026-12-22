//! What waits to be written to one client. The core only adds to it; a
//! writer thread per connection writes, so a client that does not read holds
//! up neither the core nor anyone else. While much is waiting, the
//! connection's reader takes no more input from that client.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// Bytes waiting for a client above which nothing more is read from it.
pub const PAUSE_ABOVE: usize = 256 * 1024;
/// A client with more than [`PAUSE_ABOVE`] waiting for this long is closed.
pub const SLOW_LIMIT: Duration = Duration::from_secs(10);
/// Bytes that can wait for a client. One that missed more than this gets it
/// in several logons: what waits is still written when it is closed.
pub const MAX_WAITING: usize = 16 * 1024 * 1024;
/// A write that moves nothing for this long closes the connection.
const WRITE_LIMIT: Duration = Duration::from_secs(1);
/// What waits when a connection is closed is written for at most this long.
const CLOSE_LIMIT: Duration = Duration::from_secs(5);
/// Bytes given to one write, at most.
const WRITE_SIZE: usize = 64 * 1024;

/// The bytes waiting for one connection, shared by the core, the
/// connection's reader and its writer thread.
#[derive(Clone)]
pub struct Outbox(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    stream: TcpStream,
    slow_limit: Duration,
}

#[derive(Default)]
struct State {
    waiting: VecDeque<Vec<u8>>,
    /// Bytes in `waiting` and in the write going on.
    bytes: usize,
    /// Since when `bytes` has been above [`PAUSE_ABOVE`].
    above_since: Option<Instant>,
    /// Nothing more is added; what waits is still written.
    closing: Option<Instant>,
    /// The writer has ended.
    done: bool,
}

impl State {
    fn note_size(&mut self) {
        if self.bytes <= PAUSE_ABOVE {
            self.above_since = None;
        } else if self.above_since.is_none() {
            self.above_since = Some(Instant::now());
        }
    }
}

impl Outbox {
    /// Starts the writer thread of `stream`.
    pub fn start(stream: TcpStream, name: String) -> io::Result<Outbox> {
        Self::start_with(stream, name, SLOW_LIMIT)
    }

    fn start_with(stream: TcpStream, name: String, slow_limit: Duration) -> io::Result<Outbox> {
        stream.set_write_timeout(Some(WRITE_LIMIT))?;
        let writer = stream.try_clone()?;
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            stream,
            slow_limit,
        });
        let for_writer = Arc::clone(&shared);
        thread::Builder::new()
            .name(name)
            .spawn(move || for_writer.write_all(writer))?;
        Ok(Outbox(shared))
    }

    /// Adds bytes; false if the connection has ended or its client has been
    /// too slow for too long or missed too much, which closes it.
    pub fn push(&self, bytes: Vec<u8>) -> bool {
        let mut s = self.0.lock();
        let slow = s
            .above_since
            .is_some_and(|t| t.elapsed() > self.0.slow_limit);
        let full = s.bytes + bytes.len() > MAX_WAITING;
        if slow || full {
            // Closed here, so that a client never misses bytes in between.
            s.closing.get_or_insert_with(Instant::now);
            self.0.changed.notify_all();
        }
        if s.done || s.closing.is_some() {
            return false;
        }
        s.bytes += bytes.len();
        s.waiting.push_back(bytes);
        s.note_size();
        self.0.changed.notify_all();
        true
    }

    /// Waits until the client has read enough for more of its input to be
    /// taken, or the connection has ended.
    pub fn wait_for_room(&self) {
        let mut s = self.0.lock();
        while s.bytes > PAUSE_ABOVE && !s.done && s.closing.is_none() {
            s = self.0.wait(s);
        }
    }

    /// Writes what waits, for a limited time, then ends the connection.
    pub fn close(&self) {
        let mut s = self.0.lock();
        s.closing.get_or_insert_with(Instant::now);
        self.0.changed.notify_all();
    }

    /// Waits until the writer has ended after [`close`](Self::close).
    pub fn wait_closed(&self) {
        let mut s = self.0.lock();
        while !s.done {
            s = self.0.wait(s);
        }
    }

    /// Ends the connection at once.
    pub fn abort(&self) {
        let _ = self.0.stream.shutdown(Shutdown::Both);
        self.close();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, s: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed.wait(s).unwrap_or_else(PoisonError::into_inner)
    }

    /// The writer thread.
    fn write_all(&self, mut stream: TcpStream) {
        while let Some(bytes) = self.next() {
            if self.write(&mut stream, &bytes).is_err() {
                break;
            }
        }
        let _ = stream.shutdown(Shutdown::Both);
        let mut s = self.lock();
        s.done = true;
        s.waiting.clear();
        self.changed.notify_all();
    }

    /// The next bytes to write; `None` when closing and nothing waits.
    fn next(&self) -> Option<Vec<u8>> {
        let mut s = self.lock();
        while s.waiting.is_empty() {
            if s.closing.is_some() {
                return None;
            }
            s = self.wait(s);
        }
        let mut out = s.waiting.pop_front()?;
        while let Some(next) = s.waiting.front() {
            if out.len() + next.len() > WRITE_SIZE {
                break;
            }
            out.extend_from_slice(next);
            s.waiting.pop_front();
        }
        Some(out)
    }

    fn write(&self, stream: &mut TcpStream, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            // In pieces: on Windows the time limit is for the whole call.
            let piece = &bytes[..bytes.len().min(WRITE_SIZE)];
            let n = match stream.write(piece) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            };
            bytes = &bytes[n..];
            let mut s = self.lock();
            s.bytes -= n;
            s.note_size();
            if s.closing.is_some_and(|t| t.elapsed() > CLOSE_LIMIT) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.changed.notify_all();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    const LIMIT: Duration = Duration::from_secs(20);

    fn pair(slow_limit: Duration) -> (Outbox, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(LIMIT)).unwrap();
        let (server, _) = l.accept().unwrap();
        let o = Outbox::start_with(server, "test".into(), slow_limit).unwrap();
        (o, client)
    }

    #[test]
    fn everything_added_before_closing_arrives_in_order() {
        let (o, mut client) = pair(SLOW_LIMIT);
        let mut expected = Vec::new();
        for i in 0..60_000u32 {
            expected.extend_from_slice(&i.to_le_bytes());
            assert!(o.push(i.to_le_bytes().to_vec()));
        }
        o.close();
        assert!(!o.push(vec![1]), "added after closing");
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap();
        assert!(got == expected, "{} of {}", got.len(), expected.len());
        o.wait_closed();
    }

    #[test]
    fn a_client_that_reads_nothing_is_dropped_and_holds_up_nobody() {
        let (o, client) = pair(SLOW_LIMIT);
        let mut added = 0;
        // Never waits; ends when the limit is reached or the writer gives up.
        while o.push(vec![7; 32 * 1024]) {
            added += 32 * 1024;
            // What the sockets hold comes on top.
            assert!(added < 4 * MAX_WAITING, "no limit");
        }
        assert!(added > PAUSE_ABOVE);
        // The write in progress gives up by itself.
        o.wait_closed();
        o.wait_for_room();
        drop(client);
    }

    #[test]
    fn a_client_that_missed_too_much_gets_what_was_added_and_then_the_end() {
        let (o, mut client) = pair(SLOW_LIMIT);
        let mut added = 0;
        while o.push(vec![(added >> 16) as u8; 1 << 16]) {
            added += 1 << 16;
        }
        assert!(!o.push(vec![0]), "bytes added after some were refused");
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap();
        assert_eq!(got.len(), added);
        assert!(got.iter().zip(0..).all(|(b, i)| *b == (i >> 16) as u8));
    }

    #[test]
    fn input_waits_while_much_is_unread() {
        let (o, mut client) = pair(SLOW_LIMIT);
        // More than the sockets take without a reader.
        for _ in 0..(12 * 1024 * 1024 / PAUSE_ABOVE) {
            assert!(o.push(vec![1; PAUSE_ABOVE]));
        }
        assert!(o.0.lock().bytes > PAUSE_ABOVE);
        let reader = thread::spawn(move || {
            let mut buf = vec![0; 1 << 16];
            while client.read(&mut buf).unwrap() > 0 {}
        });
        o.wait_for_room();
        assert!(o.0.lock().bytes <= PAUSE_ABOVE);
        o.close();
        reader.join().unwrap();
    }

    #[test]
    fn a_client_that_reads_too_slowly_for_too_long_is_dropped() {
        let (o, mut client) = pair(Duration::from_millis(100));
        assert!(o.push(vec![1; 12 * 1024 * 1024]));
        thread::sleep(Duration::from_millis(50));
        let mut buf = vec![0; 1 << 16];
        let started = Instant::now();
        while o.push(vec![1]) {
            assert!(started.elapsed() < LIMIT, "still served");
            assert!(client.read(&mut buf).unwrap() > 0);
            thread::sleep(Duration::from_millis(5));
        }
        // It was closed for being slow, not because the writer gave up.
        assert!(!o.0.lock().done);
        o.abort();
        o.wait_closed();
    }
}
