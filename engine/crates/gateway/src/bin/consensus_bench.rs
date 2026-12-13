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
//! Prints CSV with a header line.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use sentinel_gateway::client::Client;
use sentinel_gateway::consensus::NodeConfig;
use sentinel_gateway::consensus_net::{start_cluster, wait_for_leader, NetNode, Watch};
use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::{Report, Request, ServerMsg, SIDE_ASK, SIDE_BID};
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
}

fn parse() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mode = it.next().ok_or("give failover or throughput")?;
    let mut a = Args {
        mode,
        nodes: 3,
        runs: 50,
        policy: SyncPolicy::Always,
        clients: 4,
        window: 16,
        seconds: 10,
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

fn base(policy: SyncPolicy, seed: u64) -> NodeConfig {
    let mut c = NodeConfig::new(1, vec![1]);
    c.policy = policy;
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

fn failover(a: &Args) -> Result<(), String> {
    println!("nodes,run,old_term,new_term,failover_ms,client_ms");
    let mut times = Vec::new();
    for run in 1..=a.runs {
        let dirs = Dirs::new(&format!("f{run}"), a.nodes).map_err(|e| e.to_string())?;
        let mut nodes: Vec<Option<NetNode>> = start_cluster(
            &base(a.policy, u64::from(run)),
            GatewayConfig::default(),
            &dirs.0,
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
    let nodes = start_cluster(&base(a.policy, 1), GatewayConfig::default(), &dirs.0)
        .map_err(|e| e.to_string())?;
    let view: Vec<&NetNode> = nodes.iter().collect();
    let leader = wait_for_leader(&view, 0, LIMIT).ok_or("no leader")?;
    let addr = nodes[leader].order_addr;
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
            let mut c = Client::connect(addr, id, 1_000).map_err(|e| e.to_string())?;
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
                        c.reconnect_to(view[i].order_addr)
                            .map_err(|e| e.to_string())?;
                        reconnects.fetch_add(1, Ordering::Relaxed);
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
        "throughput" => throughput(&a),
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
