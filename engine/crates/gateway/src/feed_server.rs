//! The market-data feed on TCP: the publisher, a bounded queue and a writer
//! thread per subscriber, and the threads that accept subscribers and read
//! their requests. The gateway server runs one beside its order port;
//! [`FeedServer`] is one for a program that follows a replicated log.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sentinel_core::book::OrderBook;

use crate::exchange::MdTrade;
use crate::feed::{FeedRequest, Publisher, DEFAULT_RING};
use crate::gateway::ConnId;
use crate::instruments::ServerMetrics;
use crate::intake::{Intake, Slot, SLOTS};
use crate::protocol::FrameBuffer;

pub(crate) enum FeedEvent {
    Connected(ConnId, TcpStream),
    Request(ConnId, FeedRequest, Slot),
    Closed(ConnId),
}

/// Answers waiting for one subscriber, at most.
pub const MAX_ANSWERS: usize = 64;

#[derive(Default)]
struct FeedQueue {
    market: VecDeque<Vec<u8>>,
    answers: VecDeque<Vec<u8>>,
    closed: bool,
}

/// A subscriber's two queues, shared by the core and its writer thread.
struct FeedQueues {
    state: Mutex<FeedQueue>,
    ready: Condvar,
    /// Market-data messages held, at most.
    cap: usize,
}

/// What became of a message for a subscriber.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Offer {
    Queued,
    Dropped,
    /// The subscriber is gone, or must be closed.
    Gone,
}

impl FeedQueues {
    /// Queues a market-data message, or drops it if the queue is full.
    fn offer(&self, bytes: Vec<u8>) -> Offer {
        let Ok(mut q) = self.state.lock() else {
            return Offer::Gone;
        };
        if q.closed {
            return Offer::Gone;
        }
        if q.market.len() >= self.cap {
            return Offer::Dropped;
        }
        q.market.push_back(bytes);
        self.ready.notify_one();
        Offer::Queued
    }

    /// Queues an answer; never dropped, but a subscriber that leaves too
    /// many unread is to be closed.
    fn answer(&self, bytes: Vec<u8>) -> Offer {
        let Ok(mut q) = self.state.lock() else {
            return Offer::Gone;
        };
        if q.closed || q.answers.len() >= MAX_ANSWERS {
            return Offer::Gone;
        }
        q.answers.push_back(bytes);
        self.ready.notify_one();
        Offer::Queued
    }

    fn close(&self) {
        if let Ok(mut q) = self.state.lock() {
            q.closed = true;
        }
        self.ready.notify_all();
    }

    /// The next bytes to write, answers first; `None` once closed.
    fn next(&self) -> Option<Vec<u8>> {
        let mut q = self.state.lock().ok()?;
        loop {
            if q.closed {
                return None;
            }
            if let Some(b) = q.answers.pop_front() {
                return Some(b);
            }
            if let Some(b) = q.market.pop_front() {
                return Some(b);
            }
            q = self.ready.wait(q).ok()?;
        }
    }
}

/// A feed subscriber as the core sees it: its writer's queues and a handle
/// to close the connection.
struct Subscriber {
    queues: Arc<FeedQueues>,
    stream: TcpStream,
}

impl Drop for Subscriber {
    fn drop(&mut self) {
        self.queues.close();
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

/// Offers a market-data message to every subscriber and forgets those that
/// are gone.
fn broadcast(
    subs: &mut HashMap<ConnId, Subscriber>,
    bytes: &[u8],
    metrics: Option<&ServerMetrics>,
) {
    subs.retain(|_, s| {
        let o = s.queues.offer(bytes.to_vec());
        if let Some(m) = metrics {
            match o {
                Offer::Queued => m.feed_sent.add(1),
                Offer::Dropped => m.feed_dropped.add(1),
                Offer::Gone => {}
            }
        }
        o != Offer::Gone
    });
}

/// The publisher and its subscribers, owned by the thread that owns the
/// book.
pub(crate) struct Feed {
    publisher: Publisher,
    subs: HashMap<ConnId, Subscriber>,
    /// Market-data messages held per subscriber, at most.
    queue: usize,
    max_subscribers: usize,
    heartbeat_ms: u64,
    last_heartbeat: u64,
}

impl Feed {
    pub fn new(ring: usize, queue: usize, max_subscribers: usize, heartbeat_ms: u64) -> Self {
        Self {
            publisher: Publisher::new(ring),
            subs: HashMap::new(),
            queue: queue.max(1),
            max_subscribers,
            heartbeat_ms,
            last_heartbeat: 0,
        }
    }

    pub fn subscribers(&self) -> usize {
        self.subs.len()
    }

    pub fn on_event(&mut self, e: FeedEvent, book: &OrderBook, metrics: Option<&ServerMetrics>) {
        match e {
            FeedEvent::Connected(id, stream) => {
                if self.subs.len() < self.max_subscribers {
                    if let Some(s) = subscribe(id, stream, self.queue) {
                        self.subs.insert(id, s);
                    }
                } else {
                    let _ = stream.shutdown(Shutdown::Both);
                }
            }
            FeedEvent::Request(id, req, _slot) => {
                let answer: Vec<u8> = self
                    .publisher
                    .on_request(req, book)
                    .iter()
                    .flat_map(|m| m.encode())
                    .collect();
                if let Some(s) = self.subs.get(&id).filter(|_| !answer.is_empty()) {
                    let o = s.queues.answer(answer);
                    if o == Offer::Gone {
                        self.subs.remove(&id);
                    }
                    if let Some(m) = metrics {
                        match o {
                            Offer::Gone => m.feed_closed.add(1),
                            _ => m.feed_answers.add(1),
                        }
                    }
                }
            }
            FeedEvent::Closed(id) => {
                self.subs.remove(&id);
            }
        }
    }

    /// Publishes what one or more applied requests traded and changed.
    pub fn publish(
        &mut self,
        book: &OrderBook,
        trades: &[MdTrade],
        levels: &[(u8, i64)],
        metrics: Option<&ServerMetrics>,
    ) {
        if trades.is_empty() && levels.is_empty() {
            return;
        }
        let msgs = self.publisher.publish(book, trades, levels);
        if let Some(m) = metrics {
            m.feed_published.add(msgs.len() as u64);
        }
        for m in msgs {
            broadcast(&mut self.subs, &m.encode(), metrics);
        }
    }

    pub fn on_tick(&mut self, now_ms: u64, metrics: Option<&ServerMetrics>) {
        if now_ms >= self.last_heartbeat + self.heartbeat_ms {
            self.last_heartbeat = now_ms;
            let bytes = self.publisher.heartbeat().encode();
            broadcast(&mut self.subs, &bytes, metrics);
        }
    }
}

/// Starts a subscriber's writer thread; none if the stream cannot be
/// cloned or the thread cannot start (the connection is then closed).
fn subscribe(id: ConnId, stream: TcpStream, queue: usize) -> Option<Subscriber> {
    let queues = Arc::new(FeedQueues {
        state: Mutex::new(FeedQueue::default()),
        ready: Condvar::new(),
        cap: queue,
    });
    let for_writer = Arc::clone(&queues);
    let Ok(writer) = stream.try_clone() else {
        let _ = stream.shutdown(Shutdown::Both);
        return None;
    };
    let spawned = thread::Builder::new()
        .name(format!("feed-write-{id}"))
        .spawn(move || write_loop(writer, &for_writer));
    if spawned.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return None;
    }
    Some(Subscriber { queues, stream })
}

fn write_loop(mut stream: TcpStream, queues: &FeedQueues) {
    while let Some(bytes) = queues.next() {
        if stream.write_all(&bytes).is_err() {
            queues.close();
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
    }
}

/// Accepts subscribers until `stop` is set, each read by a thread of its
/// own. `send` passes an event on; false: nobody listens any more.
pub(crate) fn accept_subscribers(
    listener: &TcpListener,
    stop: &AtomicBool,
    send: impl Fn(FeedEvent) -> bool + Clone + Send + 'static,
) {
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
                if !send(FeedEvent::Connected(id, stream)) {
                    return;
                }
                let reader_send = send.clone();
                let spawned = thread::Builder::new()
                    .name(format!("feed-read-{id}"))
                    .spawn(move || feed_read_loop(id, reader, reader_send));
                if spawned.is_err() {
                    send(FeedEvent::Closed(id));
                }
            }
            Err(_) => thread::sleep(Duration::from_millis(2)),
        }
    }
}

/// Reads a subscriber's requests; a malformed frame closes the subscriber.
fn feed_read_loop(id: ConnId, mut stream: TcpStream, send: impl Fn(FeedEvent) -> bool) {
    let mut buf = [0u8; 1024];
    let intake = Intake::new(SLOTS);
    let mut frames = FrameBuffer::default();
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) | Err(_) => 0,
            Ok(n) => n,
        };
        if n == 0 {
            send(FeedEvent::Closed(id));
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
                    if !send(FeedEvent::Request(id, r, intake.slot())) {
                        return;
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    send(FeedEvent::Closed(id));
                    return;
                }
            }
        }
    }
}

/// A feed on a port of its own. The caller owns the book, calls
/// [`publish`](Self::publish) after every change and [`poll`](Self::poll)
/// often.
pub struct FeedServer {
    feed: Feed,
    events: Receiver<FeedEvent>,
    addr: SocketAddr,
    started: Instant,
    stop: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
}

impl FeedServer {
    /// Listens on `bind`, a loopback address.
    pub fn start(bind: SocketAddr) -> io::Result<Self> {
        if !bind.ip().is_loopback() {
            let what = "the feed listens on loopback addresses only";
            return Err(io::Error::new(ErrorKind::InvalidInput, what));
        }
        let listener = TcpListener::bind(bind)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, events) = mpsc::channel();
        let flag = Arc::clone(&stop);
        let acceptor = thread::Builder::new()
            .name("feed-accept".into())
            .spawn(move || accept_subscribers(&listener, &flag, move |e| tx.send(e).is_ok()))?;
        Ok(Self {
            feed: Feed::new(DEFAULT_RING, 4096, 64, 50),
            events,
            addr,
            started: Instant::now(),
            stop,
            acceptor: Some(acceptor),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn publish(&mut self, book: &OrderBook, trades: &[MdTrade], levels: &[(u8, i64)]) {
        self.feed.publish(book, trades, levels, None);
    }

    /// Answers the requests that have arrived and sends the heartbeat when
    /// it is due.
    pub fn poll(&mut self, book: &OrderBook) {
        while let Ok(e) = self.events.try_recv() {
            self.feed.on_event(e, book, None);
        }
        let now = self.started.elapsed().as_millis() as u64;
        self.feed.on_tick(now, None);
    }
}

impl Drop for FeedServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(a) = self.acceptor.take() {
            let _ = a.join();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::telemetry::Registry;

    fn queues(cap: usize) -> FeedQueues {
        FeedQueues {
            state: Mutex::new(FeedQueue::default()),
            ready: Condvar::new(),
            cap,
        }
    }

    #[test]
    fn answers_are_kept_at_a_full_queue_and_written_first() {
        let q = queues(2);
        assert_eq!(q.offer(vec![1]), Offer::Queued);
        assert_eq!(q.offer(vec![2]), Offer::Queued);
        assert_eq!(q.offer(vec![3]), Offer::Dropped);
        assert_eq!(q.answer(vec![9]), Offer::Queued);
        assert_eq!(q.next(), Some(vec![9]));
        assert_eq!(q.next(), Some(vec![1]));
        assert_eq!(q.offer(vec![4]), Offer::Queued);
        for i in 0..MAX_ANSWERS {
            assert_eq!(q.answer(vec![0]), Offer::Queued, "answer {i}");
        }
        assert_eq!(q.answer(vec![0]), Offer::Gone);
        q.close();
        assert_eq!(q.next(), None);
        assert_eq!(q.offer(vec![5]), Offer::Gone);
    }

    #[test]
    fn a_broadcast_counts_what_it_queued_and_what_it_dropped() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut registry = Registry::default();
        let m = ServerMetrics::new(&mut registry);
        // No writer thread, so nothing leaves the queues.
        let mut subs: HashMap<ConnId, Subscriber> = [2, 4, 0]
            .into_iter()
            .zip(1..)
            .map(|(cap, id)| {
                let stream = TcpStream::connect(l.local_addr().unwrap()).unwrap();
                let queues = Arc::new(queues(cap));
                (id, Subscriber { queues, stream })
            })
            .collect();
        subs[&3].queues.close();
        for _ in 0..5 {
            broadcast(&mut subs, b"x", Some(&m));
        }
        assert_eq!((m.feed_sent.get(), m.feed_dropped.get()), (6, 4));
        assert_eq!(subs.len(), 2, "a closed subscriber is forgotten");
    }
}
