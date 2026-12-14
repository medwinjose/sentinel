//! Measures the Byzantine-fault-tolerant ordering against the crash-fault
//! tolerant sequencer, both in their seeded simulations on one thread,
//! with no faults and a fixed network delay:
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
//! bft_bench crypto
//!     Ed25519 signing and verification and SHA-256 of 1 KiB, per call.
//!
//! Prints CSV with a header line. Build with --release.

use std::process::ExitCode;
use std::time::Instant;

use sentinel_bft::crypto::{sha256, Keypair};
use sentinel_bft::sim::{run, Behaviour, SimConfig};
use sentinel_gateway::consensus_sim;

struct Args {
    mode: String,
    n: u32,
    runs: u64,
    delay: u64,
}

fn parse() -> Result<Args, String> {
    let mut it = std::env::args().skip(1);
    let mode = it
        .next()
        .ok_or("mode: overhead, raft, view-change or crypto")?;
    let mut a = Args {
        mode,
        n: 4,
        runs: 10,
        delay: 5,
    };
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--n" => a.n = v.parse().map_err(|e| format!("--n: {e}"))?,
            "--runs" => a.runs = v.parse().map_err(|e| format!("--runs: {e}"))?,
            "--delay" => a.delay = v.parse().map_err(|e| format!("--delay: {e}"))?,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn median(v: &mut [u64]) -> u64 {
    v.sort_unstable();
    v.get(v.len() / 2).copied().unwrap_or(0)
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
