//! Limits what one connection may have waiting for the thread that owns the
//! book. A reader takes a [`Slot`] for each piece of input it hands over and
//! waits when its connection has none left, so a client that sends faster
//! than it is served is slowed down by its own socket instead of filling
//! memory, and other connections keep their own slots.

use std::io::Read;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use crate::outbox::Outbox;

/// Pieces of input (one read of at most 4 KiB, or one feed request) that one
/// connection may have waiting.
pub const SLOTS: usize = 64;

/// The slots of one connection.
#[derive(Clone)]
pub struct Intake(Arc<State>);

struct State {
    free: Mutex<usize>,
    freed: Condvar,
}

/// One piece of input on its way; gives its slot back when dropped.
pub struct Slot(Arc<State>);

impl Intake {
    pub fn new(slots: usize) -> Self {
        Self(Arc::new(State {
            free: Mutex::new(slots.max(1)),
            freed: Condvar::new(),
        }))
    }

    /// Waits for a free slot. Input that is dropped unread, as when the core
    /// ends, frees its slots, so this does not wait for ever.
    pub fn slot(&self) -> Slot {
        let state = &self.0;
        let mut free = state.free.lock().unwrap_or_else(PoisonError::into_inner);
        while *free == 0 {
            free = state
                .freed
                .wait(free)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *free -= 1;
        Slot(Arc::clone(state))
    }

    /// Slots free now.
    pub fn free(&self) -> usize {
        *self.0.free.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(PoisonError::into_inner) += 1;
        self.0.freed.notify_one();
    }
}

/// Reads one client's bytes and hands them on until the connection ends
/// (true) or `forward` refuses (false). It waits before it reads, when the
/// client has too much input waiting for the core or too much output unread:
/// what is not read stays in the client's own socket.
pub fn read_client(
    mut stream: impl Read,
    outbox: &Outbox,
    mut forward: impl FnMut(Vec<u8>, Slot) -> bool,
) -> bool {
    let mut buf = [0u8; 4096];
    let intake = Intake::new(SLOTS);
    loop {
        outbox.wait_for_room();
        let slot = intake.slot();
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return true,
            Ok(n) => {
                if !forward(buf[..n].to_vec(), slot) {
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::outbox::PAUSE_ABOVE;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_connection_without_slots_waits_and_others_do_not() {
        let a = Intake::new(2);
        let held = [a.slot(), a.slot()];
        assert_eq!(a.free(), 0);
        drop(Intake::new(2).slot());
        let (tx, rx) = mpsc::channel();
        let waiting = a.clone();
        let t = thread::spawn(move || {
            let slot = waiting.slot();
            tx.send(()).unwrap();
            drop(slot);
        });
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(held);
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        t.join().unwrap();
        assert_eq!(a.free(), 2);
    }
    /// An outbox and the client's end of its connection.
    fn pair() -> (Outbox, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (server, _) = l.accept().unwrap();
        (Outbox::start(server, "test".into()).unwrap(), client)
    }

    #[test]
    fn a_reader_takes_a_limited_amount_that_nobody_has_handled() {
        let (outbox, _client) = pair();
        let mut held = Vec::new();
        let (tx, rx) = mpsc::channel();
        let t = thread::spawn(move || {
            // Input without end.
            read_client(std::io::repeat(1), &outbox, |bytes, slot| {
                tx.send((bytes, slot)).is_ok()
            })
        });
        for _ in 0..SLOTS {
            held.push(rx.recv_timeout(Duration::from_secs(10)).unwrap());
        }
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        held.pop();
        rx.recv_timeout(Duration::from_secs(10)).unwrap();
        drop((rx, held));
        assert!(!t.join().unwrap());
    }

    #[test]
    fn a_reader_waits_for_a_client_that_leaves_its_output_unread() {
        let (outbox, mut client) = pair();
        for _ in 0..(12 * 1024 * 1024 / PAUSE_ABOVE) {
            assert!(outbox.push(vec![1; PAUSE_ABOVE]));
        }
        let (tx, rx) = mpsc::channel();
        let t = thread::spawn(move || {
            read_client(&b"input"[..], &outbox, |bytes, _| tx.send(bytes).is_ok());
            outbox.close();
        });
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        let read = thread::spawn(move || {
            let mut buf = vec![0; 1 << 16];
            while client.read(&mut buf).is_ok_and(|n| n > 0) {}
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), b"input");
        t.join().unwrap();
        read.join().unwrap();
    }
}
