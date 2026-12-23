//! Measures the replicated sequencer on loopback TCP, each node with its
//! log in its own directory under the system's temporary directory
//! (removed afterwards):
//!
//! consensus_bench failover [--nodes N] [--runs R]
//!     time from killing the leader to the first commit of a new leader in
//!     its own term, one line per run;
//! consensus_bench throughput [--nodes N] [--policy always|every16|never]
//!                            [--clients C] [--window W] [--seconds S]
//!     requests answered per second by a cluster with C clients, each
//!     keeping W requests outstanding.
//!
//! consensus_bench latency [--nodes N] [--policy P] [--clients C]
//!                         [--rate R] [--seconds S] [--runs K]
//!                         [--quantiles FILE] [--series FILE]
//!     time from the moment each request was due to its answer, with C
//!     clients sending R requests per second between them on a schedule
//!     fixed in advance, so that a request held up by a slow answer still
//!     counts from when it was due; K runs, each with a fresh cluster.
//!     With `--nodes 0`, one gateway server without a log.
//!     `--quantiles` writes the pooled distribution as 1 000 equally likely
//!     values in microseconds, one per line; `--series` every request's time in
//!     the order they were due, one every 1/R s, the runs end to end.
//!
//! consensus_bench flood [--nodes N] [--policy P] [--clients C] [--seconds S]
//!                       [--runs K]
//!     C clients send orders and cancels without pause and read their
//!     reports, beside one that sends an order every 20 ms; per run the
//!     elections after the first leader (no fault is injected, so any is one
//!     too many), the longest step of a node's protocol thread, the records
//!     committed, the newest snapshot and its size, and the slowest answer to
//!     the other client.
//!
//! With `--metrics on` the nodes measure themselves and serve their
//! metrics; with `--trace E` they also trace every E-th record, and
//! `latency` prints the median time between the stages.
//!
//! With `--sync-thread off` the nodes sync their logs on the thread that
//! runs the protocol, instead of on one of their own (the default).
//!
//! Prints CSV with a header line.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sentinel_gateway::client::Client;
use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_observed, wait_for_leader, NetNode, Observe, Watch};
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::{ClientMsg, Report, Request, ServerMsg, SIDE_ASK, SIDE_BID};
use sentinel_gateway::server::{start, ServerConfig};
use sentinel_gateway::telemetry::Trace;
use sentinel_gateway::wal::SyncPolicy;

const LIMIT: Duration = Duration::from_secs(20);

struct Args {
    mode: String,
    nodes: u32,
    runs: u32,
    policy: SyncPolicy,
    clients: u32,
    window: u64,
    seconds: u64,
    sync_thread: bool,
    rate: u64,
    observe: Observe,
    quantiles: Option<PathBuf>,
    series: Option<PathBuf>,
}

fn parse() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mode = it
        .next()
        .ok_or("give failover, throughput, latency or flood")?;
    let mut a = Args {
        mode,
        nodes: 3,
        runs: 50,
        policy: SyncPolicy::Always,
        clients: 4,
        window: 16,
        seconds: 10,
        sync_thread: true,
        rate: 200,
        observe: Observe::default(),
        quantiles: None,
        series: None,
    };
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        let num = |v: &str| v.parse::<u64>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--nodes" => a.nodes = num(&v)? as u32,
            "--runs" => a.runs = num(&v)? as u32,
            "--clients" => a.clients = num(&v)? as u32,
            "--window" => a.window = num(&v)?,
            "--seconds" => a.seconds = num(&v)?,
            "--rate" => a.rate = num(&v)?.max(1),
            "--quantiles" => a.quantiles = Some(v.into()),
            "--series" => a.series = Some(v.into()),
            "--metrics" => a.observe.metrics = v == "on",
            "--trace" => {
                a.observe = Observe {
                    metrics: true,
                    trace_every: num(&v)?,
                }
            }
            "--sync-thread" => {
                a.sync_thread = match v.as_str() {
                    "on" => true,
                    "off" => false,
                    other => return Err(format!("--sync-thread takes on or off, not {other}")),
                }
            }
            "--policy" => {
                a.policy = match v.as_str() {
                    "always" => SyncPolicy::Always,
                    "every16" => SyncPolicy::EveryN(16),
                    "never" => SyncPolicy::Never,
                    other => return Err(format!("unknown policy {other}")),
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(a)
}

/// Fresh directories for one cluster, removed by `Dirs::drop`.
struct Dirs(Vec<PathBuf>);

impl Dirs {
    fn new(tag: &str, n: u32) -> std::io::Result<Self> {
        let base = std::env::temp_dir().join(format!(
            "sentinel-consensus-bench-{}-{tag}",
            std::process::id()
        ));
        let dirs: Vec<PathBuf> = (1..=n).map(|i| base.join(format!("node{i}"))).collect();
        for d in &dirs {
            let _ = std::fs::remove_dir_all(d);
            std::fs::create_dir_all(d)?;
        }
        Ok(Self(dirs))
    }
}

impl Drop for Dirs {
    fn drop(&mut self) {
        if let Some(parent) = self.0.first().and_then(|d| d.parent()) {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

fn base(a: &Args, seed: u64) -> NodeConfig {
    let mut c = NodeConfig::new(1, vec![1]);
    c.policy = a.policy;
    c.deferred_sync = a.sync_thread;
    c.seed = seed;
    c
}

fn order(i: u64) -> Request {
    Request::NewOrder {
        cl_ord_id: i,
        side: if i.is_multiple_of(2) {
            SIDE_BID
        } else {
            SIDE_ASK
        },
        price: 100 + (i % 5) as i64 - 2,
        quantity: 1 + i % 3,
    }
}

fn is_answer(m: &ServerMsg) -> bool {
    matches!(
        m,
        ServerMsg::App {
            report: Report::Ack { .. } | Report::Reject { .. } | Report::CancelAck { .. },
            ..
        }
    )
}

/// Sends `n` requests and waits for their answers.
fn exchange(c: &mut Client, first: u64, n: u64) -> Result<(), String> {
    for i in 0..n {
        c.send(order(first + i)).map_err(|e| e.to_string())?;
    }
    let mut answered = 0;
    let deadline = Instant::now() + LIMIT;
    while answered < n {
        if Instant::now() > deadline {
            return Err("answers did not arrive".into());
        }
        if let Some(m) = c
            .recv(Duration::from_millis(100))
            .map_err(|e| e.to_string())?
        {
            if is_answer(&m) {
                answered += 1;
            }
        }
    }
    Ok(())
}

/// Sends orders, each cancelled 200 orders later, as fast as the node takes
/// them, until told to stop or cut off; a second thread reads the reports.
/// It has no use for them and confirms whatever there is every 64 orders.
fn flood_client(addr: SocketAddr, id: u32, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    const REST: u64 = 200;
    let mut s = TcpStream::connect(addr)?;
    let mut reader = s.try_clone()?;
    let drain = thread::spawn(move || {
        let mut buf = vec![0u8; 1 << 16];
        while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
    });
    let logon = ClientMsg::Logon {
        client_id: id,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 60_000,
    };
    s.write_all(&logon.encode())?;
    let (mut seq, mut i) = (0, 0u64);
    while !stop.load(Ordering::Relaxed) {
        let mut bytes = Vec::new();
        for _ in 0..64 {
            i += 1;
            let bid = i.is_multiple_of(2);
            let level = 1 + (i % 50) as i64;
            let new = Request::NewOrder {
                cl_ord_id: i,
                side: if bid { SIDE_BID } else { SIDE_ASK },
                price: if bid { 1_000 - level } else { 1_000 + level },
                quantity: 1,
            };
            seq += 1;
            bytes.extend(ClientMsg::App { seq, request: new }.encode());
            if i > REST {
                let request = Request::Cancel {
                    cl_ord_id: i - REST,
                };
                seq += 1;
                bytes.extend(ClientMsg::App { seq, request }.encode());
            }
        }
        seq += 1;
        let request = Request::Confirm { through: u64::MAX };
        bytes.extend(ClientMsg::App { seq, request }.encode());
        if s.write_all(&bytes).is_err() {
            break;
        }
    }
    let _ = s.shutdown(Shutdown::Both);
    let _ = drain.join();
    Ok(())
}

/// The newest snapshot in a node's directory: the record it covers and its
/// size.
fn newest_snapshot(dir: &std::path::Path) -> (u64, u64) {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten();
    files
        .filter_map(|f| {
            let name = f.file_name().into_string().ok()?;
            let index = name.strip_prefix("snap-")?.strip_suffix(".bin")?;
            Some((index.parse().ok()?, f.metadata().ok()?.len()))
        })
        .max()
        .unwrap_or((0, 0))
}

fn flood(a: &Args) -> Result<(), String> {
    println!("nodes,run,elections,longest_step_ms,committed,snapshot,snapshot_bytes,early_bytes,slowest_answer_ms,cut_off,start_step_ms");
    let (mut lost, mut longest) = (0, 0);
    for run in 1..=a.runs {
        let dirs = Dirs::new(&format!("d{run}"), a.nodes).map_err(|e| e.to_string())?;
        let nodes = start_observed(
            &base(a, u64::from(run)),
            GatewayConfig::default(),
            &dirs.0,
            a.observe,
        )
        .map_err(|e| e.to_string())?;
        let view: Vec<&NetNode> = nodes.iter().collect();
        let leader = wait_for_leader(&view, 0, LIMIT).ok_or("no first leader")?;
        let term = view[leader].status().term;
        let addr = view[leader].order_addr;
        let mut other = Client::connect(addr, 1, 20_000).map_err(|e| e.to_string())?;
        // The first election and the first logon are no part of the flood.
        let start_step = view.iter().map(|n| n.take_longest_step()).max();
        let start_step = start_step.unwrap_or(0);
        let stop = Arc::new(AtomicBool::new(false));
        let floods: Vec<_> = (0..a.clients)
            .map(|c| {
                let stop = stop.clone();
                thread::spawn(move || flood_client(addr, 100 + c, stop))
            })
            .collect();
        let started = Instant::now();
        let (mut slowest, mut cut_off, mut id) = (Duration::ZERO, 0, 0);
        // The size of the newest snapshot a third into the run.
        let mut early = 0;
        while started.elapsed() < Duration::from_secs(a.seconds) {
            if early == 0 && started.elapsed() * 3 >= Duration::from_secs(a.seconds) {
                let sizes = dirs.0.iter().map(|d| newest_snapshot(d));
                early = sizes.max().map_or(0, |s| s.1);
            }
            id += 1;
            let sent = Instant::now();
            // An error is a lost connection: the node leads no more.
            if exchange(&mut other, id, 1).is_err() {
                cut_off = 1;
                break;
            }
            slowest = slowest.max(sent.elapsed());
            thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, Ordering::Relaxed);
        for f in floods {
            let _ = f.join();
        }
        let status: Vec<_> = view.iter().map(|n| n.status()).collect();
        if let Some(why) = status.iter().find_map(|s| s.failure.clone()) {
            return Err(format!("a node stopped: {why}"));
        }
        let now = status.iter().map(|s| s.term).max().unwrap_or(0);
        let step = status.iter().map(|s| s.longest_step_ms).max().unwrap_or(0);
        let commit = status.iter().map(|s| s.commit).max().unwrap_or(0);
        let steps: Vec<u64> = status.iter().map(|s| s.longest_step_ms).collect();
        let (index, bytes) = dirs
            .0
            .iter()
            .map(|d| newest_snapshot(d))
            .max()
            .unwrap_or((0, 0));
        println!(
            "{},{run},{},{step},{commit},{index},{bytes},{early},{:.1},{cut_off},{start_step}",
            a.nodes,
            now - term,
            slowest.as_secs_f64() * 1e3
        );
        eprintln!(
            "run {run}: leader {}, steps {steps:?} ms, {start_step} ms before the flood",
            leader + 1
        );
        lost += u32::from(now > term);
        longest = longest.max(step);
        drop(nodes);
    }
    eprintln!(
        "{lost} of {} runs with an election and no fault; longest step {longest} ms",
        a.runs
    );
    Ok(())
}

fn failover(a: &Args) -> Result<(), String> {
    println!("nodes,run,old_term,new_term,failover_ms,client_ms");
    let mut times = Vec::new();
    for run in 1..=a.runs {
        let dirs = Dirs::new(&format!("f{run}"), a.nodes).map_err(|e| e.to_string())?;
        let mut nodes: Vec<Option<NetNode>> = start_observed(
            &base(a, u64::from(run)),
            GatewayConfig::default(),
            &dirs.0,
            a.observe,
        )
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(Some)
        .collect();
        let view: Vec<&NetNode> = nodes.iter().flatten().collect();
        let leader = wait_for_leader(&view, 0, LIMIT).ok_or("no first leader")?;
        let old_term = view[leader].status().term;
        let mut client =
            Client::connect(view[leader].order_addr, 1, 1_000).map_err(|e| e.to_string())?;
        exchange(&mut client, 1, 20)?;
        // Kill the leader; time until another leader commits in its term.
        let t0 = Instant::now();
        if let Some(n) = nodes[leader].take() {
            n.kill();
        }
        let view: Vec<&NetNode> = nodes.iter().flatten().collect();
        let next = wait_for_leader(&view, old_term, LIMIT).ok_or("no leader after the kill")?;
        let failover = t0.elapsed();
        let new_term = view[next].status().term;
        // The client's view: reconnect to the new leader, one request answered.
        client
            .reconnect_to(view[next].order_addr)
            .map_err(|e| e.to_string())?;
        exchange(&mut client, 100, 1)?;
        let client_ms = t0.elapsed();
        println!(
            "{},{run},{old_term},{new_term},{:.3},{:.3}",
            a.nodes,
            failover.as_secs_f64() * 1e3,
            client_ms.as_secs_f64() * 1e3
        );
        times.push(failover.as_secs_f64() * 1e3);
        drop(client);
        drop(nodes);
    }
    times.sort_by(f64::total_cmp);
    let q = |p: f64| times[((times.len() - 1) as f64 * p).round() as usize];
    eprintln!(
        "failover over {} runs, {} nodes: min {:.1} ms, median {:.1}, p90 {:.1}, max {:.1}",
        times.len(),
        a.nodes,
        q(0.0),
        q(0.5),
        q(0.9),
        q(1.0)
    );
    Ok(())
}

fn throughput(a: &Args) -> Result<(), String> {
    let dirs = Dirs::new("t", a.nodes).map_err(|e| e.to_string())?;
    let nodes = start_observed(&base(a, 1), GatewayConfig::default(), &dirs.0, a.observe)
        .map_err(|e| e.to_string())?;
    let view: Vec<&NetNode> = nodes.iter().collect();
    let leader = wait_for_leader(&view, 0, LIMIT).ok_or("no leader")?;
    let first_term = nodes[leader].status().term;
    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(AtomicU64::new(0));
    let reconnects = Arc::new(AtomicU64::new(0));
    let watches: Vec<Watch> = nodes.iter().map(NetNode::watch).collect();
    let mut workers = Vec::new();
    let start = Instant::now();
    for id in 1..=a.clients {
        let (stop, answered) = (stop.clone(), answered.clone());
        let (reconnects, watches) = (reconnects.clone(), watches.clone());
        let window = a.window;
        workers.push(thread::spawn(move || -> Result<Vec<f64>, String> {
            let mut c = log_on(id, &watches)?;
            let mut sent: VecDeque<Instant> = VecDeque::new();
            let mut latencies = Vec::new();
            let mut next = 1u64;
            while !stop.load(Ordering::Relaxed) {
                let step = (|| -> std::io::Result<Option<ServerMsg>> {
                    while (sent.len() as u64) < window {
                        c.send(order(next))?;
                        next += 1;
                        sent.push_back(Instant::now());
                    }
                    c.recv(Duration::from_millis(50))
                })();
                let m = match step {
                    Ok(m) => m,
                    // The leader changed: log on to the new one, which
                    // resends what was not acknowledged.
                    Err(_) => {
                        let view: Vec<&Watch> = watches.iter().collect();
                        let i = wait_for_watch(&view).ok_or("no leader after a change")?;
                        // Refused if the leader changed again: once more.
                        if c.reconnect_to(view[i].order_addr).is_ok() {
                            reconnects.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                };
                if let Some(m) = m {
                    if is_answer(&m) {
                        if let Some(t) = sent.pop_front() {
                            latencies.push(t.elapsed().as_secs_f64() * 1e3);
                        }
                        answered.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Ok(latencies)
        }));
    }
    thread::sleep(Duration::from_secs(a.seconds));
    stop.store(true, Ordering::Relaxed);
    let elapsed = start.elapsed().as_secs_f64();
    let terms: Vec<u64> = nodes.iter().map(|n| n.status().term).collect();
    let steps: Vec<u64> = nodes.iter().map(|n| n.status().longest_step_ms).collect();
    eprintln!(
        "term at start {first_term}, terms at end {terms:?}, client reconnects {}, \
         longest core step per node {steps:?} ms",
        reconnects.load(Ordering::Relaxed)
    );
    let mut lat = Vec::new();
    for w in workers {
        lat.extend(w.join().map_err(|_| "a client failed")??);
    }
    lat.sort_by(f64::total_cmp);
    let q = |p: f64| {
        lat.get(((lat.len().max(1) - 1) as f64 * p).round() as usize)
            .copied()
    };
    let n = answered.load(Ordering::Relaxed);
    println!("nodes,policy,clients,window,seconds,answered,per_second,median_ms,p99_ms");
    println!(
        "{},{:?},{},{},{:.2},{n},{:.0},{:.3},{:.3}",
        a.nodes,
        a.policy,
        a.clients,
        a.window,
        elapsed,
        n as f64 / elapsed,
        q(0.5).unwrap_or(f64::NAN),
        q(0.99).unwrap_or(f64::NAN)
    );
    drop(nodes);
    Ok(())
}

/// A client logged on to the leader, also if it changes meanwhile.
fn log_on(id: u32, watches: &[Watch]) -> Result<Client, String> {
    let deadline = Instant::now() + LIMIT;
    loop {
        let view: Vec<&Watch> = watches.iter().collect();
        let i = wait_for_watch(&view).ok_or("no leader")?;
        match Client::connect(view[i].order_addr, id, 1_000) {
            Ok(c) => return Ok(c),
            Err(e) if Instant::now() > deadline => return Err(e.to_string()),
            Err(_) => {}
        }
    }
}

/// One client of a latency run: sends its requests when they are due and
/// returns each one's time to its answer (ms) and its reconnections. It
/// connects to `addr`, or to the leader of the cluster watched.
fn paced(
    id: u32,
    a: &Args,
    addr: Option<SocketAddr>,
    watches: &[Watch],
    start: Instant,
) -> Result<(Vec<f64>, u64), String> {
    let mut c = match addr {
        Some(a) => Client::connect(a, id, 1_000).map_err(|e| e.to_string())?,
        None => log_on(id, watches)?,
    };
    let n = a.rate * a.seconds / u64::from(a.clients);
    let gap = Duration::from_secs_f64(f64::from(a.clients) / a.rate as f64);
    let first = start + Duration::from_secs_f64(f64::from(id - 1) / a.rate as f64);
    let due = |i: u64| first + gap.mul_f64(i as f64);
    let (mut sent, mut answered, mut reconnects) = (0u64, 0u64, 0u64);
    let mut latencies = Vec::with_capacity(n as usize);
    let deadline = due(n) + LIMIT;
    while answered < n {
        let now = Instant::now();
        if now > deadline {
            return Err(format!("{} of {n} requests answered", answered));
        }
        let step = (|| -> std::io::Result<Option<ServerMsg>> {
            while sent < n && due(sent) <= now {
                sent += 1;
                c.send(order(sent))?;
            }
            // Returns at once: the thread polls, so that waking it up is
            // not part of the measurement.
            c.recv(Duration::ZERO)
        })();
        match step {
            Ok(Some(m)) if is_answer(&m) => {
                latencies.push(due(answered).elapsed().as_secs_f64() * 1e3);
                answered += 1;
            }
            Ok(Some(ServerMsg::Logout { .. })) | Err(_) if !watches.is_empty() => {
                let view: Vec<&Watch> = watches.iter().collect();
                let i = wait_for_watch(&view).ok_or("no leader after a change")?;
                if c.reconnect_to(view[i].order_addr).is_ok() {
                    reconnects += 1;
                }
            }
            Err(e) => return Err(e.to_string()),
            Ok(_) => thread::yield_now(),
        }
    }
    Ok((latencies, reconnects))
}

/// Medians over the traced records of the time from the arrival at the
/// leader to each later stage, in microseconds.
fn stages(nodes: &[NetNode]) -> String {
    let mut rows: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    let followers: Vec<Trace> = nodes
        .iter()
        .flat_map(NetNode::traces)
        .filter(|t| !t.leader)
        .collect();
    for t in nodes.iter().flat_map(NetNode::traces) {
        let Some(from) = t.received.filter(|_| t.leader) else {
            continue;
        };
        let mut add = |k, at: Option<u64>| {
            if let Some(at) = at {
                rows.entry(k).or_default().push(at.saturating_sub(from));
            }
        };
        add("1 appended", Some(t.appended));
        add("2 durable on the leader", t.durable);
        add("4 committed", t.committed);
        add("5 replied", t.replied);
        for f in followers
            .iter()
            .filter(|f| f.index == t.index && f.term == t.term)
        {
            add("3 appended on a follower", Some(f.appended));
            add("3 durable on a follower", f.durable);
            add("6 applied on a follower", f.applied);
        }
    }
    rows.iter_mut()
        .map(|(k, v)| {
            v.sort_unstable();
            format!("{k} {} (n {})", v[v.len() / 2], v.len())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn latency(a: &Args) -> Result<(), String> {
    println!(
        "nodes,policy,rate,run,requests,median_ms,p99_ms,p999_ms,max_ms,first_term,last_term,\
         reconnects,longest_step_ms"
    );
    let mut pooled = Vec::new();
    let mut series = Vec::new();
    for run in 1..=a.runs {
        let mut dirs = None;
        let mut nodes = Vec::new();
        let mut server = None;
        let addr = if a.nodes == 0 {
            let s = start(ServerConfig {
                bind: SocketAddr::from(([127, 0, 0, 1], 0)),
                metrics_bind: a
                    .observe
                    .metrics
                    .then(|| SocketAddr::from(([127, 0, 0, 1], 0))),
                ..ServerConfig::default()
            })
            .map_err(|e| e.to_string())?;
            let addr = s.local_addr();
            server = Some(s);
            Some(addr)
        } else {
            let d = Dirs::new(&format!("l{run}"), a.nodes).map_err(|e| e.to_string())?;
            nodes = start_observed(
                &base(a, u64::from(run)),
                GatewayConfig::default(),
                &d.0,
                a.observe,
            )
            .map_err(|e| e.to_string())?;
            dirs = Some(d);
            let view: Vec<&NetNode> = nodes.iter().collect();
            wait_for_leader(&view, 0, LIMIT).ok_or("no leader")?;
            None
        };
        let term = |nodes: &[NetNode]| nodes.iter().map(|n| n.status().term).max().unwrap_or(0);
        let first_term = term(&nodes);
        let watches: Vec<Watch> = nodes.iter().map(NetNode::watch).collect();
        let begin = Instant::now() + Duration::from_millis(100);
        let parts = thread::scope(|s| {
            let workers: Vec<_> = (1..=a.clients)
                .map(|id| {
                    let watches = &watches;
                    s.spawn(move || paced(id, a, addr, watches, begin))
                })
                .collect();
            workers
                .into_iter()
                .map(|w| w.join().map_err(|_| "a client failed".to_string())?)
                .collect::<Result<Vec<_>, String>>()
        })?;
        let reconnects: u64 = parts.iter().map(|p| p.1).sum();
        let by_client: Vec<Vec<f64>> = parts.into_iter().map(|p| p.0).collect();
        let mut lat = in_due_order(&by_client);
        series.extend(lat.iter().map(|ms| micros(*ms)));
        lat.sort_by(f64::total_cmp);
        let step = nodes.iter().map(|n| n.status().longest_step_ms).max();
        println!(
            "{},{:?},{},{run},{},{:.3},{:.3},{:.3},{:.3},{first_term},{},{reconnects},{}",
            a.nodes,
            a.policy,
            a.rate,
            lat.len(),
            quantile(&lat, 0.5),
            quantile(&lat, 0.99),
            quantile(&lat, 0.999),
            quantile(&lat, 1.0),
            term(&nodes),
            step.unwrap_or(0),
        );
        if a.observe.trace_every > 0 {
            eprintln!("run {run}, median us since the arrival: {}", stages(&nodes));
        }
        pooled.extend(lat);
        drop(nodes);
        drop(dirs);
        if let Some(s) = server {
            s.shutdown().map_err(|e| e.to_string())?;
        }
    }
    if let Some(path) = &a.series {
        let text: String = series.iter().map(|us| format!("{us}\n")).collect();
        std::fs::write(path, text).map_err(|e| e.to_string())?;
    }
    pooled.sort_by(f64::total_cmp);
    if let Some(path) = &a.quantiles {
        std::fs::write(path, quantile_table(&pooled)).map_err(|e| e.to_string())?;
    }
    eprintln!(
        "{} nodes, {:?}, {} requests/s, {} runs pooled, {} requests: median {:.3} ms, \
         p99 {:.3}, p99.9 {:.3}, max {:.3}",
        a.nodes,
        a.policy,
        a.rate,
        a.runs,
        pooled.len(),
        quantile(&pooled, 0.5),
        quantile(&pooled, 0.99),
        quantile(&pooled, 0.999),
        quantile(&pooled, 1.0)
    );
    Ok(())
}

/// One value of each client in turn: client k's i-th request is due i rounds
/// and k places after the first of all.
fn in_due_order(by_client: &[Vec<f64>]) -> Vec<f64> {
    let rounds = by_client.iter().map(Vec::len).max().unwrap_or(0);
    (0..rounds)
        .flat_map(|i| by_client.iter().filter_map(move |c| c.get(i).copied()))
        .collect()
}

fn micros(ms: f64) -> u64 {
    (ms * 1e3).round() as u64
}

/// The values at the middles of 1 000 equal parts of `sorted` (ms), in whole
/// microseconds, one per line.
fn quantile_table(sorted: &[f64]) -> String {
    (0..1_000)
        .map(|k| {
            let ms = quantile(sorted, (f64::from(k) + 0.5) / 1e3);
            format!("{}\n", micros(ms))
        })
        .collect()
}

fn quantile(sorted: &[f64], p: f64) -> f64 {
    let i = (sorted.len().saturating_sub(1) as f64 * p).round() as usize;
    sorted.get(i).copied().unwrap_or(f64::NAN)
}

fn wait_for_watch(nodes: &[&Watch]) -> Option<usize> {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        if let Some(i) = nodes.iter().position(|n| {
            let s = n.status();
            s.leader && s.commit_in_term
        }) {
            return Some(i);
        }
        thread::sleep(Duration::from_micros(200));
    }
    None
}

fn main() -> ExitCode {
    let r = parse().and_then(|a| match a.mode.as_str() {
        "failover" => failover(&a),
        "flood" => flood(&a),
        "throughput" => throughput(&a),
        "latency" => latency(&a),
        other => Err(format!("unknown mode {other}")),
    });
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("consensus_bench: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_listed_in_the_order_they_were_due() {
        let by_client = [vec![1.0, 3.0, 5.0], vec![2.0, 4.0]];
        assert_eq!(in_due_order(&by_client), [1.0, 2.0, 3.0, 4.0, 5.0]);
    }

    #[test]
    fn the_quantile_table_holds_equally_likely_values() {
        let ms: Vec<f64> = (0..=2_000).map(|k| f64::from(k) * 0.01).collect();
        let table: Vec<u64> = quantile_table(&ms)
            .lines()
            .map(|l| l.parse().unwrap())
            .collect();
        assert_eq!(table.len(), 1_000);
        assert_eq!((table[0], table[999]), (10, 19_990));
        assert!(table.windows(2).all(|w| w[1] == w[0] + 20));
        assert_eq!(quantile_table(&[1.5]).lines().next(), Some("1500"));
    }
}
