//! Counters, gauges and latency histograms of a running server or node, in
//! the Prometheus text format, and the small HTTP server that shows them.
//!
//! The endpoint serves `GET /metrics` and, on a node that traces, `GET
//! /trace`, on a loopback address only and without authentication: whoever
//! can run a process on the machine can read it, and nothing can be changed
//! through it. It never touches the core thread, which only stores numbers
//! in atomics.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// A number that only grows.
#[derive(Debug, Default)]
pub struct Counter(AtomicU64);

impl Counter {
    pub fn add(&self, n: u64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    /// Takes over a count kept elsewhere.
    pub fn set(&self, total: u64) {
        self.0.store(total, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A number that goes up and down.
#[derive(Debug, Default)]
pub struct Gauge(AtomicI64);

impl Gauge {
    pub fn add(&self, n: i64) {
        self.0.fetch_add(n, Ordering::Relaxed);
    }

    pub fn set(&self, v: u64) {
        self.0
            .store(i64::try_from(v).unwrap_or(i64::MAX), Ordering::Relaxed);
    }

    pub fn get(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

const US: u64 = 1_000;
const MS: u64 = 1_000 * US;
const S: u64 = 1_000 * MS;

/// Upper bounds of the histograms' buckets, in nanoseconds: 1, 2 and 5 times
/// each power of ten from 1 µs to 5 s.
pub const BOUNDS: [u64; 21] = [
    US,
    2 * US,
    5 * US,
    10 * US,
    20 * US,
    50 * US,
    100 * US,
    200 * US,
    500 * US,
    MS,
    2 * MS,
    5 * MS,
    10 * MS,
    20 * MS,
    50 * MS,
    100 * MS,
    200 * MS,
    500 * MS,
    S,
    2 * S,
    5 * S,
];

/// Durations counted in fixed buckets ([`BOUNDS`]; a bound belongs to its
/// bucket), with their sum.
#[derive(Debug, Default)]
pub struct Histogram {
    buckets: [AtomicU64; BOUNDS.len() + 1],
    sum_ns: AtomicU64,
}

impl Histogram {
    pub fn observe(&self, d: Duration) {
        let ns = u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
        let i = BOUNDS.partition_point(|b| *b < ns);
        if let Some(b) = self.buckets.get(i) {
            b.fetch_add(1, Ordering::Relaxed);
        }
        self.sum_ns.fetch_add(ns, Ordering::Relaxed);
    }

    pub fn count(&self) -> u64 {
        self.buckets.iter().map(|b| b.load(Ordering::Relaxed)).sum()
    }
}

enum Series {
    Counter(Arc<Counter>),
    Gauge(Arc<Gauge>),
    Histogram(Arc<Histogram>),
}

struct Family {
    name: &'static str,
    help: &'static str,
    kind: &'static str,
    label: &'static str,
    /// Label value (empty: no label) and the series.
    series: Vec<(String, Series)>,
}

/// The series of one endpoint, in the order they were added. Built once,
/// then only read.
#[derive(Default)]
pub struct Registry(Vec<Family>);

impl Registry {
    fn family(
        &mut self,
        name: &'static str,
        help: &'static str,
        kind: &'static str,
        label: &'static str,
        series: Vec<(String, Series)>,
    ) {
        self.0.push(Family {
            name,
            help,
            kind,
            label,
            series,
        });
    }

    pub fn counter(&mut self, name: &'static str, help: &'static str) -> Arc<Counter> {
        let c = Arc::new(Counter::default());
        let s = vec![(String::new(), Series::Counter(c.clone()))];
        self.family(name, help, "counter", "", s);
        c
    }

    /// One counter for each value of a label.
    pub fn counters<const N: usize>(
        &mut self,
        name: &'static str,
        help: &'static str,
        label: &'static str,
        values: [&str; N],
    ) -> [Arc<Counter>; N] {
        let all = std::array::from_fn(|_| Arc::new(Counter::default()));
        let s = values
            .iter()
            .zip(&all)
            .map(|(v, c)| (v.to_string(), Series::Counter(Arc::clone(c))))
            .collect();
        self.family(name, help, "counter", label, s);
        all
    }

    pub fn gauge(&mut self, name: &'static str, help: &'static str) -> Arc<Gauge> {
        let g = Arc::new(Gauge::default());
        let s = vec![(String::new(), Series::Gauge(g.clone()))];
        self.family(name, help, "gauge", "", s);
        g
    }

    /// One gauge for each value of a label.
    pub fn gauges(
        &mut self,
        name: &'static str,
        help: &'static str,
        label: &'static str,
        values: &[u32],
    ) -> Vec<(u32, Arc<Gauge>)> {
        let all: Vec<(u32, Arc<Gauge>)> = values.iter().map(|v| (*v, Arc::default())).collect();
        let s = all
            .iter()
            .map(|(v, g)| (v.to_string(), Series::Gauge(Arc::clone(g))))
            .collect();
        self.family(name, help, "gauge", label, s);
        all
    }

    pub fn histogram(&mut self, name: &'static str, help: &'static str) -> Arc<Histogram> {
        let h = Arc::new(Histogram::default());
        let s = vec![(String::new(), Series::Histogram(h.clone()))];
        self.family(name, help, "histogram", "", s);
        h
    }

    /// One histogram for each value of a label.
    pub fn histograms<const N: usize>(
        &mut self,
        name: &'static str,
        help: &'static str,
        label: &'static str,
        values: [&str; N],
    ) -> [Arc<Histogram>; N] {
        let all = std::array::from_fn(|_| Arc::new(Histogram::default()));
        let s = values
            .iter()
            .zip(&all)
            .map(|(v, h)| (v.to_string(), Series::Histogram(Arc::clone(h))))
            .collect();
        self.family(name, help, "histogram", label, s);
        all
    }

    /// The text format, version 0.0.4. Durations are in seconds. Label
    /// values are fixed in the code and need no escaping.
    pub fn render(&self) -> String {
        let mut out = String::new();
        // Writing to a string cannot fail.
        for f in &self.0 {
            let _ = writeln!(out, "# HELP {} {}", f.name, f.help);
            let _ = writeln!(out, "# TYPE {} {}", f.name, f.kind);
            for (value, series) in &f.series {
                let own = if value.is_empty() {
                    String::new()
                } else {
                    format!("{}=\"{value}\"", f.label)
                };
                let braces = |inner: &str| match inner {
                    "" => String::new(),
                    s => format!("{{{s}}}"),
                };
                match series {
                    Series::Counter(c) => {
                        let _ = writeln!(out, "{}{} {}", f.name, braces(&own), c.get());
                    }
                    Series::Gauge(g) => {
                        let _ = writeln!(out, "{}{} {}", f.name, braces(&own), g.get());
                    }
                    Series::Histogram(h) => {
                        let comma = if own.is_empty() { "" } else { "," };
                        let mut total = 0;
                        for (i, b) in h.buckets.iter().enumerate() {
                            total += b.load(Ordering::Relaxed);
                            let le = BOUNDS
                                .get(i)
                                .map_or("+Inf".to_string(), |b| format!("{}", *b as f64 / 1e9));
                            let labels = format!("{own}{comma}le=\"{le}\"");
                            let _ = writeln!(out, "{}_bucket{{{labels}}} {total}", f.name);
                        }
                        let sum = h.sum_ns.load(Ordering::Relaxed) as f64 / 1e9;
                        let _ = writeln!(out, "{}_sum{} {sum}", f.name, braces(&own));
                        // The same total as the last bucket, whatever is
                        // counted meanwhile.
                        let _ = writeln!(out, "{}_count{} {total}", f.name, braces(&own));
                    }
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------- trace

/// The times at which one record passed each stage of a node, in
/// microseconds on the clock the process's nodes share.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trace {
    pub index: u64,
    pub term: u64,
    pub leader: bool,
    /// The request's bytes reached the node (leader only).
    pub received: Option<u64>,
    pub appended: u64,
    pub durable: Option<u64>,
    pub committed: Option<u64>,
    pub applied: Option<u64>,
    /// The report was written to the client's connection (leader only).
    pub replied: Option<u64>,
}

/// The last traces of a node.
#[derive(Debug, Default)]
pub struct TraceRing(Mutex<VecDeque<Trace>>);

/// Traces kept per node.
const TRACES: usize = 1_024;

impl TraceRing {
    pub fn push(&self, t: Trace) {
        if let Ok(mut r) = self.0.lock() {
            if r.len() == TRACES {
                r.pop_front();
            }
            r.push_back(t);
        }
    }

    pub fn traces(&self) -> Vec<Trace> {
        self.0
            .lock()
            .map(|r| r.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn csv(&self) -> String {
        let mut out = String::from(
            "index,term,role,received_us,appended_us,durable_us,committed_us,applied_us,\
             replied_us\n",
        );
        let opt = |v: Option<u64>| v.map_or(String::new(), |t| t.to_string());
        for t in self.traces() {
            let _ = writeln!(
                out,
                "{},{},{},{},{},{},{},{},{}",
                t.index,
                t.term,
                if t.leader { "leader" } else { "follower" },
                opt(t.received),
                t.appended,
                opt(t.durable),
                opt(t.committed),
                opt(t.applied),
                opt(t.replied)
            );
        }
        out
    }
}

// ------------------------------------------------------------------- endpoint

/// What an endpoint shows.
pub struct Page {
    pub registry: Registry,
    pub traces: Option<Arc<TraceRing>>,
}

impl Page {
    /// The whole response to a request with this head.
    pub fn answer(&self, head: &[u8]) -> Vec<u8> {
        let line = head.split(|b| *b == b'\r').next().unwrap_or_default();
        let line = String::from_utf8_lossy(line);
        let mut words = line.split(' ');
        let (method, path) = (words.next(), words.next());
        let known = match (path, &self.traces) {
            (Some("/metrics"), _) => Some(self.registry.render()),
            (Some("/trace"), Some(t)) => Some(t.csv()),
            _ => None,
        };
        match (method, known) {
            (Some("GET"), Some(body)) => response("200 OK", "", &body),
            (_, Some(_)) => response("405 Method Not Allowed", "Allow: GET\r\n", "GET only\n"),
            (_, None) => response("404 Not Found", "", "try /metrics\n"),
        }
    }
}

/// Bytes of a request read, at most.
const MAX_REQUEST: usize = 8 << 10;
/// Time a client has to send its request and to take the answer.
const PATIENCE: Duration = Duration::from_secs(1);
/// Requests served at once, at most.
const MAX_SCRAPES: usize = 8;

/// A running endpoint; stops when dropped.
pub struct Endpoint {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Endpoint {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Serves the page on `bind`, which must be a loopback address (port 0: a
/// free one).
pub fn serve(bind: SocketAddr, page: Arc<Page>) -> io::Result<Endpoint> {
    if !bind.ip().is_loopback() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "metrics are served on loopback addresses only",
        ));
    }
    let listener = TcpListener::bind(bind)?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let stop = Arc::clone(&stop);
        thread::Builder::new()
            .name("metrics-accept".into())
            .spawn(move || accept(&listener, &page, &stop))?
    };
    Ok(Endpoint {
        addr,
        stop,
        thread: Some(thread),
    })
}

fn accept(listener: &TcpListener, page: &Arc<Page>, stop: &AtomicBool) {
    let busy = Arc::new(AtomicUsize::new(0));
    while !stop.load(Ordering::Relaxed) {
        let Ok((mut stream, _)) = listener.accept() else {
            thread::sleep(Duration::from_millis(5));
            continue;
        };
        if busy.load(Ordering::Relaxed) >= MAX_SCRAPES {
            let _ = stream.set_nonblocking(true);
            let _ = stream.write(&response("503 Service Unavailable", "", "busy\n"));
            continue;
        }
        busy.fetch_add(1, Ordering::Relaxed);
        let (page, done) = (Arc::clone(page), Arc::clone(&busy));
        let spawned = thread::Builder::new()
            .name("metrics-answer".into())
            .spawn(move || {
                answer(stream, &page);
                done.fetch_sub(1, Ordering::Relaxed);
            });
        if spawned.is_err() {
            busy.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn response(status: &str, extra: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\n\
         Content-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

/// Reads a request's head; `None` if it does not arrive whole in time.
/// `Some(Err)` if it is too long.
fn read_head(stream: &mut TcpStream) -> Option<Result<Vec<u8>, ()>> {
    let deadline = Instant::now() + PATIENCE;
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return None,
            Ok(n) => head.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(1)),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            return Some(Ok(head));
        }
        if head.len() > MAX_REQUEST {
            return Some(Err(()));
        }
        if Instant::now() >= deadline {
            return None;
        }
    }
}

fn answer(mut stream: TcpStream, page: &Page) {
    // Reads poll a non-blocking socket: a read that times out leaves a
    // Windows socket in an undefined state.
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    let bytes = match read_head(&mut stream) {
        None => {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        Some(Err(())) => response("431 Request Header Fields Too Large", "", "too large\n"),
        Some(Ok(head)) => page.answer(&head),
    };
    let deadline = Instant::now() + PATIENCE;
    let mut rest = bytes.as_slice();
    while !rest.is_empty() && Instant::now() < deadline {
        match stream.write(rest) {
            Ok(0) => return,
            Ok(n) => rest = &rest[n..],
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return,
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
}
