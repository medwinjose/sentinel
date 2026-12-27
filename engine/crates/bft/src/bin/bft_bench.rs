//! Measures the Byzantine-fault-tolerant ordering. The first three modes run
//! seeded simulations on one thread with no faults and a fixed network
//! delay, the second of them the crash-fault-tolerant sequencer:
//!
//! bft_bench overhead [--n N] [--runs R] [--delay MS]
//!     the BFT protocol: messages and bytes between replicas per request,
//!     wall time of the whole simulation per request, and the latency from
//!     a request's sending to its accepted result;
//! bft_bench raft [--n N] [--runs R] [--delay MS]
//!     the same for the Raft-style sequencer's simulation;
//! bft_bench view-change [--n N] [--runs R] [--delay MS]
//!     with a silent primary: the time from the first view change a correct
//!     replica starts to the time every correct replica is in a new view;
//! bft_bench network [--n N] [--runs R] [--clients C] [--window W] [--requests Q] [--pipeline P]
//!     replicas and clients over loopback TCP, every record on the disk
//!     before it is said: requests answered per second and the time from
//!     sending a request to its accepted result. The orders are those of
//!     `consensus_bench throughput`, for a comparison on one machine;
//! bft_bench crypto
//!     Ed25519 signing and verification and SHA-256 of 1 KiB, per call.
//!
//! Prints CSV with a header line. Build with --release.

use std::net::TcpListener;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sentinel_bft::crypto::{sha256, Keypair};
use sentinel_bft::keys;
use sentinel_bft::net::{run_client, ClientConfig, Node, NodeConfig};
use sentinel_bft::replica::ReplicaConfig;
use sentinel_bft::sim::{run, Behaviour, SimConfig};
use sentinel_gateway::consensus_sim;
use sentinel_gateway::protocol::{Request, SIDE_ASK, SIDE_BID};

struct Args {
    mode: String,
    n: u32,
    runs: u64,
    delay: u64,
    clients: u32,
    window: u64,
    pipeline: Option<u64>,
    requests: u64,
}

fn parse() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mode = it
        .next()
        .ok_or("mode: overhead, raft, view-change, network or crypto")?;
    let mut a = Args {
        mode,
        n: 4,
        runs: 10,
        delay: 5,
        clients: 4,
        window: 16,
        pipeline: None,
        requests: 5_000,
    };
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--n" => a.n = v.parse().map_err(|e| format!("--n: {e}"))?,
            "--runs" => a.runs = v.parse().map_err(|e| format!("--runs: {e}"))?,
            "--delay" => a.delay = v.parse().map_err(|e| format!("--delay: {e}"))?,
            "--clients" => a.clients = v.parse().map_err(|e| format!("--clients: {e}"))?,
            "--pipeline" => {
                a.pipeline = Some(v.parse().map_err(|e| format!("--pipeline: {e}"))?);
            }
            "--window" => a.window = v.parse().map_err(|e| format!("--window: {e}"))?,
            "--requests" => a.requests = v.parse().map_err(|e| format!("--requests: {e}"))?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn median(v: &mut [u64]) -> u64 {
    v.sort_unstable();
    v.get(v.len() / 2).copied().unwrap_or(0)
}

/// One run over loopback TCP; the line of the table.
fn network(a: &Args, run: u64) -> std::io::Result<String> {
    let dir = std::env::temp_dir().join(format!("sentinel-bft-bench-{}-{run}", std::process::id()));
    let of_keys = dir.join("keys");
    let verifier = keys::create(&of_keys, a.n, a.clients)?;
    let mut listeners = Vec::new();
    let mut addrs = Vec::new();
    for _ in 0..a.n {
        let l = TcpListener::bind("127.0.0.1:0")?;
        addrs.push(l.local_addr()?);
        listeners.push(l);
    }
    let mut nodes = Vec::new();
    for (id, l) in (0..).zip(listeners) {
        let mut replica = ReplicaConfig::for_processes(id, verifier.clone());
        replica.pipeline = a.pipeline.unwrap_or(replica.pipeline);
        replica.replies_kept = replica.replies_kept.max(a.window as usize);
        let cfg = NodeConfig {
            replica,
            key: keys::secret(&of_keys, "replica", id)?,
            addrs: addrs.clone(),
            dir: dir.join(format!("replica{id}")),
            audit: None,
            liar: None,
        };
        nodes.push(Node::start(cfg, Some(l))?);
    }
    let started = Instant::now();
    let mut clients = Vec::new();
    for id in 0..a.clients {
        let cfg = ClientConfig {
            id,
            key: keys::secret(&of_keys, "client", id)?,
            verifier: verifier.clone(),
            addrs: addrs.clone(),
            window: a.window,
            requests: a.requests,
            resend_ms: 1_000,
            limit: Duration::from_secs(600),
        };
        clients.push(std::thread::spawn(move || {
            let mut last = started.elapsed();
            let c = run_client(cfg, order, |_| last = started.elapsed())?;
            let times: Vec<u64> = c.accepted().values().map(|(_, ms)| *ms).collect();
            Ok::<_, std::io::Error>((times, last))
        }));
    }
    let mut times = Vec::new();
    let mut end = Duration::ZERO;
    for c in clients {
        let (t, last) = c
            .join()
            .map_err(|_| std::io::Error::other("a client failed"))??;
        times.extend(t);
        end = end.max(last);
    }
    let status = nodes.first().map(Node::status).unwrap_or_default();
    let backup = nodes.get(1).map(Node::status).unwrap_or_default();
    let spent: Vec<String> = [status.spent, backup.spent]
        .iter()
        .flat_map(|s| [s.idle, s.handling, s.disk, s.sending])
        .map(|d| d.as_millis().to_string())
        .collect();
    for n in nodes {
        n.stop()?;
    }
    std::fs::remove_dir_all(&dir)?;
    let mid = median(&mut times);
    let p99 = times.get(times.len() * 99 / 100).copied().unwrap_or(0);
    let n = times.len();
    Ok(format!(
        "{},{run},{},{},{n},{:.2},{:.0},{mid},{p99},{},{},{},{}",
        a.n,
        a.clients,
        a.window,
        end.as_secs_f64(),
        n as f64 / end.as_secs_f64(),
        status.executed,
        status.syncs + status.renewals,
        status.view,
        spent.join(","),
    ))
}

/// The orders of `consensus_bench`.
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

fn main() -> ExitCode {
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    match a.mode.as_str() {
        "overhead" => {
            println!(
                "protocol,n,seed,requests,wall_ms,wall_us_per_request,messages_per_request,\
                 bytes_per_request,client_messages_per_request,latency_median_ms,\
                 latency_median_delays,passed"
            );
            for seed in 1..=a.runs {
                let cfg = SimConfig::new(seed, a.n, Behaviour::None).quiet(a.delay);
                let t = Instant::now();
                let mut r = run(cfg);
                let wall = t.elapsed();
                let q = r.answered.max(1) as f64;
                let lat = median(&mut r.latency_ms);
                println!(
                    "bft,{},{seed},{},{:.1},{:.1},{:.2},{:.0},{:.2},{lat},{:.2},{}",
                    a.n,
                    r.answered,
                    wall.as_secs_f64() * 1e3,
                    wall.as_secs_f64() * 1e6 / q,
                    r.messages as f64 / q,
                    r.bytes as f64 / q,
                    r.client_messages as f64 / q,
                    lat as f64 / a.delay.max(1) as f64,
                    r.passed(),
                );
            }
        }
        "raft" => {
            println!(
                "protocol,n,seed,requests,wall_ms,wall_us_per_request,messages_per_request,\
                 bytes_per_request,latency_median_ms,latency_median_delays,passed"
            );
            for seed in 1..=a.runs {
                let mut cfg = consensus_sim::SimConfig::new(seed, a.n);
                cfg.fault_share = 0.0;
                cfg.delay_ms = (a.delay, a.delay);
                cfg.pace_ms = (0, 0);
                cfg.clients = 4;
                cfg.requests_per_client = 150;
                cfg.window = 4;
                cfg.tick_ms = 10;
                let t = Instant::now();
                let mut r = consensus_sim::run(cfg);
                let wall = t.elapsed();
                let q = r.answered.max(1) as f64;
                let lat = median(&mut r.latency_ms);
                println!(
                    "raft,{},{seed},{},{:.1},{:.1},{:.2},{:.0},{lat},{:.2},{}",
                    a.n,
                    r.answered,
                    wall.as_secs_f64() * 1e3,
                    wall.as_secs_f64() * 1e6 / q,
                    r.peer_messages as f64 / q,
                    r.peer_bytes as f64 / q,
                    lat as f64 / a.delay.max(1) as f64,
                    r.passed(),
                );
            }
        }
        "view-change" => {
            println!("n,seed,first_view_change_ms,all_in_new_view_ms,view_change_ms,passed");
            for seed in 1..=a.runs {
                let mut cfg = SimConfig::new(seed, a.n, Behaviour::Silent).quiet(a.delay);
                cfg.requests_per_client = 50;
                let r = run(cfg);
                let (Some(first), Some(all)) = (r.first_view_change_ms, r.all_new_view_ms) else {
                    println!("{},{seed},,,,{}", a.n, r.passed());
                    continue;
                };
                println!(
                    "{},{seed},{first},{all},{},{}",
                    a.n,
                    all.saturating_sub(first),
                    r.passed()
                );
            }
        }
        "network" => {
            println!(
                "n,run,clients,window,answered,seconds,per_second,median_ms,p99_ms,\
                 batches,disk_waits,view,\
                 primary_idle_ms,primary_handling_ms,primary_disk_ms,primary_sending_ms,\
                 backup_idle_ms,backup_handling_ms,backup_disk_ms,backup_sending_ms"
            );
            for r in 1..=a.runs {
                match network(&a, r) {
                    Ok(line) => println!("{line}"),
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
        }
        "crypto" => {
            let k = Keypair::derived("bench", 1, 0);
            let pk = k.public();
            let msg = [7u8; 128];
            let rounds = 20_000u32;
            let t = Instant::now();
            let mut sig = [0u8; 64];
            for i in 0..rounds {
                let mut m = msg;
                m[0] = i as u8;
                sig = k.sign(&m);
            }
            let sign = t.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
            let mut m = msg;
            m[0] = (rounds - 1) as u8;
            let t = Instant::now();
            let mut ok = 0u32;
            for _ in 0..rounds {
                ok += u32::from(pk.verify(&m, &sig));
            }
            let verify = t.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
            let block = [3u8; 1024];
            let t = Instant::now();
            let mut acc = 0u8;
            for _ in 0..rounds {
                acc ^= sha256(&[&block])[0];
            }
            let hash = t.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
            println!("operation,us_per_call,calls,check");
            println!("ed25519_sign_128B,{sign:.2},{rounds},");
            println!("ed25519_verify_128B,{verify:.2},{rounds},{ok}");
            println!("sha256_1KiB,{hash:.2},{rounds},{acc}");
        }
        other => {
            eprintln!("unknown mode {other}");
            return ExitCode::from(2);
        }
    }
    ExitCode::SUCCESS
}
