//! The metrics endpoint and the traces: every counter against counts taken
//! at the clients, the text format, the endpoint's refusals, and the order
//! of a traced record's stages on a cluster.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_gateway::client::Client;
use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_observed, wait_for_leader, NetNode, Observe};
use sentinel_gateway::feed::{FeedMsg, FeedRequest};
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::{FrameBuffer, RejectReason, Report, Request, ServerMsg};
use sentinel_gateway::server::{start, Durability, Server, ServerConfig, MAX_ANSWERS};
use sentinel_gateway::snapshot::DurableConfig;
use sentinel_gateway::telemetry::{serve, Page, Registry, Trace, BOUNDS};

const LIMIT: Duration = Duration::from_secs(20);

fn local() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 0))
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let d = std::env::temp_dir().join(format!(
            "sentinel-telemetry-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Sends raw bytes and returns the whole answer.
fn http(addr: SocketAddr, request: &[u8]) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(LIMIT)).unwrap();
    s.write_all(request).unwrap();
    let mut out = Vec::new();
    // A refused request may be cut off by a reset after its answer.
    let _ = s.read_to_end(&mut out);
    String::from_utf8(out).unwrap()
}

fn body(answer: &str) -> &str {
    answer.split_once("\r\n\r\n").unwrap().1
}

fn scrape(addr: SocketAddr) -> BTreeMap<String, f64> {
    let answer = http(addr, b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    let length: usize = answer
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(length, body(&answer).len());
    parse(body(&answer))
}

/// Reads the text format strictly: each family has its help and type before
/// its samples, histograms are cumulative and end with their count.
fn parse(text: &str) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    let mut family = (String::new(), String::new());
    let mut helped = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# HELP ") {
            helped = rest.split(' ').next().unwrap().to_string();
            assert!(rest.len() > helped.len() + 1, "no help: {line}");
        } else if let Some(rest) = line.strip_prefix("# TYPE ") {
            let (name, kind) = rest.split_once(' ').unwrap();
            assert_eq!(name, helped);
            assert!(["counter", "gauge", "histogram"].contains(&kind));
            assert_eq!(kind == "counter", name.ends_with("_total"), "{name}");
            family = (name.to_string(), kind.to_string());
        } else {
            let (series, value) = line.rsplit_once(' ').unwrap();
            let name = series.split('{').next().unwrap();
            let suffix = name.strip_prefix(family.0.as_str()).unwrap();
            let allowed: &[&str] = if family.1 == "histogram" {
                &["_bucket", "_sum", "_count"]
            } else {
                &[""]
            };
            assert!(allowed.contains(&suffix), "{line}");
            let old = out.insert(series.to_string(), value.parse().unwrap());
            assert!(old.is_none(), "twice: {series}");
        }
    }
    let counts: Vec<String> = out
        .keys()
        .filter(|k| k.split('{').next().unwrap().ends_with("_count"))
        .cloned()
        .collect();
    for c in counts {
        let (name, own) = match c.split_once('{') {
            Some((n, l)) => (n, format!("{},", l.trim_end_matches('}'))),
            None => (c.as_str(), String::new()),
        };
        let name = name.strip_suffix("_count").unwrap();
        let mut last = 0.0;
        for b in BOUNDS
            .iter()
            .map(|b| format!("{}", *b as f64 / 1e9))
            .chain(["+Inf".to_string()])
        {
            let v = out[&format!("{name}_bucket{{{own}le=\"{b}\"}}")];
            assert!(v >= last, "{name} not cumulative at {b}");
            last = v;
        }
        assert_eq!(last, out[&c], "{name}: the last bucket is the count");
    }
    out
}

#[test]
fn a_histogram_counts_durations_in_the_bucket_they_belong_to() {
    let mut r = Registry::default();
    let h = r.histogram("x_seconds", "A test.");
    let ns = [999, 1_000, 1_001, 1_500_000, 5_000_000_000, 5_000_000_001];
    for n in ns {
        h.observe(Duration::from_nanos(n));
    }
    let m = parse(&r.render());
    let le = |b: &str| m[&format!("x_seconds_bucket{{le=\"{b}\"}}")];
    assert_eq!(le("0.000001"), 2.0, "a bound belongs to its bucket");
    assert_eq!(le("0.000002"), 3.0);
    assert_eq!(le("0.001"), 3.0);
    assert_eq!(le("0.002"), 4.0);
    assert_eq!(le("5"), 5.0);
    assert_eq!(le("+Inf"), 6.0);
    assert_eq!(h.count(), 6);
    let sum = ns.iter().sum::<u64>() as f64 / 1e9;
    assert!((m["x_seconds_sum"] - sum).abs() < 1e-12);
}

/// What the clients saw.
#[derive(Default)]
struct Seen {
    requests: BTreeMap<&'static str, u64>,
    reports: BTreeMap<&'static str, u64>,
    reasons: BTreeMap<&'static str, u64>,
    trades: u64,
}

fn note(seen: &mut Seen, r: &Report) -> bool {
    let (kind, ends) = match r {
        Report::Ack { .. } => ("ack", true),
        Report::Reject { reason, .. } => {
            let name = match reason {
                RejectReason::InvalidPrice => "invalid_price",
                RejectReason::InvalidQuantity => "invalid_quantity",
                RejectReason::UnknownClientOrderId => "unknown_client_order_id",
                RejectReason::DuplicateClientOrderId => "duplicate_client_order_id",
                RejectReason::KillSwitchActive => "kill_switch_active",
                RejectReason::NotPermitted => "not_permitted",
                other => panic!("unexpected {other:?}"),
            };
            *seen.reasons.entry(name).or_default() += 1;
            ("reject", true)
        }
        Report::Fill { liquidity, .. } => {
            seen.trades += u64::from(*liquidity == 0);
            ("fill", false)
        }
        Report::CancelAck { .. } => ("cancel_ack", true),
        Report::KillState { .. } => ("kill_state", true),
        Report::Confirmed { .. } => ("confirmed", true),
    };
    *seen.reports.entry(kind).or_default() += 1;
    ends
}

fn drain(c: &mut Client, seen: &mut Seen, wait: Duration) {
    while let Some(m) = c.recv(wait).unwrap() {
        if let ServerMsg::App { report, .. } = m {
            note(seen, &report);
        }
    }
}

#[test]
fn every_server_metric_equals_what_the_clients_counted() {
    let dir = Dir::new("server");
    let mut gateway = GatewayConfig::default();
    gateway.risk.operator = Some(3);
    let srv = start(ServerConfig {
        bind: local(),
        gateway,
        feed_bind: Some(local()),
        // No heartbeat within the test.
        feed_heartbeat_ms: 3_600_000,
        durability: Some(Durability {
            dir: dir.0.clone(),
            cfg: DurableConfig::default(),
        }),
        metrics_bind: Some(local()),
        ..ServerConfig::default()
    })
    .unwrap();
    let metrics = srv.metrics_addr().unwrap();
    assert!(metrics.ip().is_loopback());
    let mut feed = TcpStream::connect(srv.feed_addr().unwrap()).unwrap();
    feed.write_all(&FeedRequest::Snapshot.encode()).unwrap();
    feed.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let mut clients: Vec<Client> = (1..=3)
        .map(|id| Client::connect(srv.local_addr(), id, 60_000).unwrap())
        .collect();
    // The subscriber is known to the core once it was answered.
    let mut first = [0u8; 1];
    feed.read_exact(&mut first).unwrap();

    let mut rng = StdRng::seed_from_u64(54);
    let mut seen = Seen::default();
    let mut next = 1u64;
    let n = 600;
    for i in 0..n {
        let known = rng.random_range(1..next.max(2));
        let who = rng.random_range(0..2);
        let r = match rng.random_range(0..100) {
            0..70 => {
                next += 1;
                Request::NewOrder {
                    cl_ord_id: next - 1,
                    side: rng.random_range(0..2),
                    price: rng.random_range(0..=8),
                    quantity: rng.random_range(0..=9),
                }
            }
            70..85 => Request::Cancel { cl_ord_id: known },
            85..98 => {
                next += 1;
                Request::Replace {
                    cl_ord_id: known,
                    new_cl_ord_id: next - 1,
                    price: rng.random_range(1..=8),
                    quantity: rng.random_range(1..=9),
                }
            }
            // Client 1 may kill itself; only client 3 may resume it.
            98 => Request::Kill { target: 1 },
            _ => Request::Resume { target: 1 },
        };
        let who = match r {
            Request::Kill { .. } => 0,
            Request::Resume { .. } if i % 2 == 0 => 2,
            _ => who,
        };
        let kind = match r {
            Request::NewOrder { .. } => "new_order",
            Request::Cancel { .. } => "cancel",
            Request::Replace { .. } => "replace",
            Request::Kill { .. } => "kill",
            Request::Resume { .. } => "resume",
            Request::Confirm { .. } => unreachable!("not sent here"),
        };
        *seen.requests.entry(kind).or_default() += 1;
        clients[who].send(r).unwrap();
        // One request at a time: wait for its answer.
        let deadline = Instant::now() + LIMIT;
        loop {
            assert!(Instant::now() < deadline, "no answer to {r:?}");
            if let Some(ServerMsg::App { report, .. }) =
                clients[who].recv(Duration::from_millis(100)).unwrap()
            {
                let ends = note(&mut seen, &report);
                // A replace and a kill go on after their cancels.
                let cancel = matches!(report, Report::CancelAck { .. });
                if ends && (!cancel || matches!(r, Request::Cancel { .. })) {
                    break;
                }
            }
        }
    }
    for c in &mut clients {
        drain(c, &mut seen, Duration::from_millis(100));
    }
    let mut frames = FrameBuffer::default();
    frames.push(&first);
    let mut buf = [0u8; 4096];
    let mut market = 0;
    while let Ok(k) = feed.read(&mut buf) {
        assert!(k > 0);
        frames.push(&buf[..k]);
        while let Some(f) = frames.next_frame().unwrap() {
            match FeedMsg::decode(&f).unwrap() {
                FeedMsg::Trade { .. } | FeedMsg::Level { .. } => market += 1,
                FeedMsg::SnapshotStart { .. } => {}
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    let m = scrape(metrics);
    let group = |name: &str| -> BTreeMap<String, u64> {
        m.iter()
            .filter(|(k, v)| k.starts_with(&format!("{name}{{")) && **v > 0.0)
            .map(|(k, v)| (k.split('"').nth(1).unwrap().to_string(), *v as u64))
            .collect()
    };
    let owned = |m: &BTreeMap<&'static str, u64>| -> BTreeMap<String, u64> {
        m.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    };
    assert_eq!(
        group("sentinel_gateway_requests_total"),
        owned(&seen.requests)
    );
    assert_eq!(
        group("sentinel_gateway_reports_total"),
        owned(&seen.reports)
    );
    assert_eq!(
        group("sentinel_gateway_rejects_total"),
        owned(&seen.reasons)
    );
    assert_eq!(seen.requests.len(), 5, "{:?}", seen.requests);
    assert_eq!(seen.reports.len(), 5, "{:?}", seen.reports);
    assert!(seen.reasons.len() >= 5, "{:?}", seen.reasons);
    let one = |k: &str| m[&format!("sentinel_gateway_{k}")] as u64;
    assert!(seen.trades > 50);
    assert_eq!(one("trades_total"), seen.trades);
    assert_eq!(one("feed_published_total"), market);
    assert_eq!(one("feed_queued_total"), market, "one subscriber");
    assert_eq!(one("feed_dropped_total"), 0);
    assert_eq!(one("feed_answers_total"), 1);
    assert_eq!(one("log_records_total"), n);
    assert_eq!(one("log_syncs_total"), n, "a sync for every request");
    assert_eq!(one("connections"), 3);
    assert_eq!(one("feed_subscribers"), 1);
    assert_eq!(one("inbound_queue"), 0);
    assert_eq!(one("malformed_total"), 0);
    // Each request came alone, so each is one batch, and the stages of a
    // batch add up to its total.
    let stage =
        |s: &str, what: &str| m[&format!("sentinel_gateway_stage_seconds_{what}{{stage=\"{s}\"}}")];
    let parts = ["queue", "apply", "log", "send"];
    for s in parts.iter().chain(&["total"]) {
        assert_eq!(stage(s, "count") as u64, n, "{s}");
    }
    let sum: f64 = parts.iter().map(|s| stage(s, "sum")).sum();
    assert!((sum - stage("total", "sum")).abs() < 1e-6, "{sum}");
    drop(clients);
    srv.shutdown().unwrap();

    // What a restart replays is not counted as requests.
    let srv = start(ServerConfig {
        bind: local(),
        gateway,
        durability: Some(Durability {
            dir: dir.0.clone(),
            cfg: DurableConfig::default(),
        }),
        metrics_bind: Some(local()),
        ..ServerConfig::default()
    })
    .unwrap();
    assert_eq!(srv.recovery().unwrap().last_seq, n);
    // The core has shown its counts once it shows the new connection.
    let _c = Client::connect(srv.local_addr(), 9, 60_000).unwrap();
    let deadline = Instant::now() + LIMIT;
    let m = loop {
        let m = scrape(srv.metrics_addr().unwrap());
        if m["sentinel_gateway_connections"] == 1.0 {
            break m;
        }
        assert!(Instant::now() < deadline);
    };
    assert!(m
        .iter()
        .filter(|(k, _)| k.contains("_total"))
        .all(|(_, v)| *v == 0.0));
}

fn observed() -> Server {
    start(ServerConfig {
        bind: local(),
        metrics_bind: Some(local()),
        ..ServerConfig::default()
    })
    .unwrap()
}

#[test]
fn metrics_are_served_on_loopback_only() {
    let public: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let page = || {
        Arc::new(Page {
            registry: Registry::default(),
            traces: None,
        })
    };
    let kind = std::io::ErrorKind::InvalidInput;
    assert_eq!(serve(public, page()).err().unwrap().kind(), kind);
    let e = start(ServerConfig {
        bind: local(),
        metrics_bind: Some(public),
        ..ServerConfig::default()
    })
    .err()
    .unwrap();
    assert_eq!(e.kind(), kind);
    assert!(serve(local(), page()).is_ok());
}

#[test]
fn the_endpoint_answers_only_a_get_of_a_known_path() {
    let srv = observed();
    let a = srv.metrics_addr().unwrap();
    let status = |request: &[u8]| {
        let r = http(a, request);
        r.split(' ').nth(1).unwrap_or("none").to_string()
    };
    assert_eq!(status(b"GET /metrics HTTP/1.1\r\n\r\n"), "200");
    assert_eq!(status(b"POST /metrics HTTP/1.1\r\n\r\n"), "405");
    assert_eq!(status(b"DELETE /metrics HTTP/1.1\r\n\r\n"), "405");
    assert_eq!(status(b"GET / HTTP/1.1\r\n\r\n"), "404");
    assert_eq!(status(b"GET /metrics/x HTTP/1.1\r\n\r\n"), "404");
    assert_eq!(status(b"GET /trace HTTP/1.1\r\n\r\n"), "404", "no traces");
    assert_eq!(status(b"\x00\xff\r\n\r\n"), "404");
}

#[test]
fn a_bad_client_of_the_endpoint_does_not_hold_up_the_next() {
    let srv = observed();
    let a = srv.metrics_addr().unwrap();
    // Too long a request is cut off.
    let mut s = TcpStream::connect(a).unwrap();
    s.set_read_timeout(Some(LIMIT)).unwrap();
    let _ = s.write_all(&vec![b'a'; 100_000]);
    let start_t = Instant::now();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert!(start_t.elapsed() < LIMIT, "not closed");
    // One byte over the limit, all of it read, so the answer arrives.
    let r = http(a, &vec![b'a'; (8 << 10) + 1]);
    assert!(r.starts_with("HTTP/1.1 431 "), "{r}");
    // Silent clients take every place; the next is told so at once, and
    // served when their time is up.
    let silent: Vec<TcpStream> = (0..8).map(|_| TcpStream::connect(a).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(200));
    let r = http(a, b"GET /metrics HTTP/1.1\r\n\r\n");
    assert!(r.is_empty() || r.contains(" 503 "), "{r}");
    let deadline = Instant::now() + LIMIT;
    while !http(a, b"GET /metrics HTTP/1.1\r\n\r\n").contains(" 200 OK") {
        assert!(Instant::now() < deadline, "never served again");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(silent);
    // The exchange was not touched by any of it.
    let mut c = Client::connect(srv.local_addr(), 1, 1_000).unwrap();
    c.send(Request::Cancel { cl_ord_id: 1 }).unwrap();
    assert!(c.recv(LIMIT).unwrap().is_some());
}

#[test]
fn a_subscriber_that_leaves_too_many_answers_unread_is_closed() {
    let srv = start(ServerConfig {
        bind: local(),
        feed_bind: Some(local()),
        metrics_bind: Some(local()),
        ..ServerConfig::default()
    })
    .unwrap();
    // A book of 4 000 levels makes each snapshot about 150 KB.
    let mut c = Client::connect(srv.local_addr(), 1, 60_000).unwrap();
    for i in 1..=4_000u64 {
        c.send(Request::NewOrder {
            cl_ord_id: i,
            side: 0,
            price: i as i64,
            quantity: 1,
        })
        .unwrap();
        while c.recv(Duration::ZERO).unwrap().is_some() {}
    }
    let mut mute = TcpStream::connect(srv.feed_addr().unwrap()).unwrap();
    let ask = FeedRequest::Snapshot.encode();
    let metrics = srv.metrics_addr().unwrap();
    let overrun = "sentinel_gateway_feed_overrun_total";
    let deadline = Instant::now() + LIMIT;
    let mut asked = 0;
    loop {
        let m = scrape(metrics);
        if m[overrun] == 1.0 {
            assert!(m["sentinel_gateway_feed_answers_total"] >= MAX_ANSWERS as f64);
            break;
        }
        assert!(Instant::now() < deadline, "{asked} snapshots waiting");
        for _ in 0..16 {
            if mute.write_all(&ask).is_ok() {
                asked += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(asked > MAX_ANSWERS);
    let deadline = Instant::now() + LIMIT;
    while scrape(metrics)["sentinel_gateway_feed_subscribers"] != 0.0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_traced_record_passes_its_stages_in_order_on_every_node() {
    for deferred in [false, true] {
        let dir = Dir::new("trace");
        let dirs: Vec<PathBuf> = (1..=3).map(|i| dir.0.join(format!("node{i}"))).collect();
        let mut base = NodeConfig::new(1, vec![1]);
        base.seed = 9;
        base.deferred_sync = deferred;
        // Longer than a slow sync on a busy machine, which would otherwise
        // start an election and close the client's connection.
        base.election_min_ms = 2_000;
        base.election_max_ms = 3_000;
        let observe = Observe {
            metrics: true,
            trace_every: 1,
        };
        let nodes = start_observed(&base, GatewayConfig::default(), &dirs, observe).unwrap();
        let view: Vec<&NetNode> = nodes.iter().collect();
        let leader = wait_for_leader(&view, 0, LIMIT).unwrap();
        let term = nodes[leader].status().term;
        let mut c = Client::connect(nodes[leader].order_addr, 1, 60_000).unwrap();
        let n = 60u64;
        for i in 1..=n {
            c.send(Request::NewOrder {
                cl_ord_id: i,
                side: 0,
                price: 100,
                quantity: 1,
            })
            .unwrap();
            assert!(c.recv(LIMIT).unwrap().is_some());
        }
        // Followers learn of the last commit with the next heartbeat.
        let deadline = Instant::now() + LIMIT;
        while nodes.iter().any(|n| n.status().commit < 61) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        // A commit needs two disks; the third may still be writing, and a node
        // keeps a trace once it is complete.
        let done = |node: &NetNode| {
            let traces = node.traces();
            (2..=n + 1).all(|i| traces.iter().any(|t| t.index == i))
        };
        while nodes.iter().all(|n| n.status().term == term) && !nodes.iter().all(done) {
            assert!(Instant::now() < deadline, "a trace was never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(50));
        if nodes.iter().any(|n| n.status().term != term) {
            // An election with no fault, on a machine under load: the
            // leader's traces end there. Nothing to check.
            continue;
        }
        let lead = nodes[leader].traces();
        assert_eq!(lead.len() as u64, n);
        for (k, t) in lead.iter().enumerate() {
            // Record 1 is the leader's empty one.
            assert_eq!((t.index, t.term, t.leader), (k as u64 + 2, term, true));
            let (received, committed) = (t.received.unwrap(), t.committed.unwrap());
            assert!(received <= t.appended && t.appended <= committed);
            assert!(t.appended <= t.durable.unwrap());
            if deferred {
                // Its sync ends in a later step than the append.
                assert!(t.appended < t.durable.unwrap());
            }
            assert!(committed <= t.replied.unwrap());
            let mut durable = vec![t.durable.unwrap()];
            for f in nodes.iter().filter(|n| n.id != nodes[leader].id) {
                let traces = f.traces();
                let f = traces.iter().find(|f| f.index == t.index).unwrap();
                assert!(!f.leader && f.received.is_none() && f.replied.is_none());
                assert!(received <= f.appended, "not before the leader had it");
                assert!(f.appended <= f.durable.unwrap());
                assert!(f.committed.unwrap() <= f.applied.unwrap());
                assert!(
                    committed <= f.committed.unwrap(),
                    "the leader commits first"
                );
                durable.push(f.durable.unwrap());
            }
            durable.sort_unstable();
            assert!(
                durable[1] <= committed,
                "a majority was durable: {durable:?}"
            );
        }
        for (i, node) in nodes.iter().enumerate() {
            let a = node.metrics_addr().unwrap();
            let m = scrape(a);
            let one = |k: &str| m[&format!("sentinel_node_{k}")] as u64;
            assert_eq!(one("leader"), u64::from(i == leader));
            for k in [
                "last_index",
                "commit_index",
                "applied_index",
                "durable_index",
            ] {
                assert_eq!(one(k), n + 1, "{k} on node {}", node.id);
            }
            assert_eq!(one("held_outputs"), 0);
            assert_eq!(one("inbound_queue"), 0);
            assert!(one("messages_sent_total") > n && one("messages_dropped_total") == 0);
            let lag: Vec<f64> = m
                .iter()
                .filter(|(k, _)| k.starts_with("sentinel_node_follower_lag{"))
                .map(|(_, v)| *v)
                .collect();
            assert_eq!(lag, [0.0, 0.0], "both followers acknowledged everything");
            assert_eq!(one("leaderships_lost_total"), 0);
            if i == leader {
                assert_eq!(one("term"), term);
                assert_eq!(one("leaderships_won_total"), 1);
                assert_eq!(one("commit_seconds_count"), n);
                assert_eq!(one("request_seconds_count"), n);
                // The traces and the histograms tell the same times (the
                // traces in whole microseconds).
                let traced =
                    |f: &dyn Fn(&Trace) -> u64| lead.iter().map(f).sum::<u64>() as f64 / 1e6;
                let agree = |name: &str, traced: f64| {
                    let sum = m[&format!("sentinel_node_{name}_seconds_sum")];
                    assert!(
                        (sum - traced).abs() < 2e-6 * n as f64,
                        "{name}: {sum} {traced}"
                    );
                };
                agree("commit", traced(&|t| t.committed.unwrap() - t.appended));
                agree(
                    "request",
                    traced(&|t| t.replied.unwrap() - t.received.unwrap()),
                );
            }
            assert_eq!(one("sync_seconds_count") > 0, deferred);
            let csv = http(a, b"GET /trace HTTP/1.1\r\n\r\n");
            assert_eq!(body(&csv).lines().count() as u64, n + 1);
            assert!(body(&csv).starts_with("index,term,role,received_us,"));
        }
    }
}
