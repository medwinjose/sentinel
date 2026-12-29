//! Runs the order-entry gateway on a loopback address until the process is
//! stopped.
//!
//! sentinel-gateway [--bind 127.0.0.1:7001] [--feed 127.0.0.1:7002]
//!                  [--metrics 127.0.0.1:7003]
//!                  [--wal DIR [--fsync always|never|every:N] [--snapshot-every N]]
//!                  [--max-order-qty N] [--max-order-notional N] [--max-position N]
//!                  [--max-open-notional N] [--collar-bps N] [--reference PRICE]
//!                  [--rate ORDERS:WINDOW] [--operator CLIENT]
//!
//! The risk options switch on the checks of `docs/risk.md`; without them every
//! check is off. A restart must use the same options.
//!
//! With `--metrics`, counters and latency histograms are served in the
//! Prometheus text format at `/metrics` (docs/observability.md).
//!
//! With `--wal`, the state is recovered from DIR at start and every applied
//! request is logged there before its reports are sent.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use sentinel_gateway::server::{start, Durability, ServerConfig};
use sentinel_gateway::snapshot::DurableConfig;
use sentinel_gateway::wal::SyncPolicy;

const USAGE: &str = concat!(
    "usage: sentinel-gateway [--bind 127.0.0.1:7001] [--feed 127.0.0.1:7002] ",
    "[--metrics 127.0.0.1:7003] ",
    "[--wal DIR [--fsync always|never|every:N] [--snapshot-every N]] ",
    "[--max-order-qty N] [--max-order-notional N] [--max-position N] ",
    "[--max-open-notional N] [--collar-bps N] [--reference PRICE] ",
    "[--rate ORDERS:WINDOW] [--operator CLIENT]"
);

/// Parses `always`, `never` or `every:N` (N ≥ 1).
fn parse_policy(v: &str) -> Option<SyncPolicy> {
    match v {
        "always" => Some(SyncPolicy::Always),
        "never" => Some(SyncPolicy::Never),
        _ => v
            .strip_prefix("every:")
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|&n| n >= 1)
            .map(SyncPolicy::EveryN),
    }
}

/// Parses `ORDERS:WINDOW`, both at least 1.
fn parse_rate(v: &str) -> Option<(u32, u64)> {
    let (n, w) = v.split_once(':')?;
    let (n, w) = (n.parse::<u32>().ok()?, w.parse::<u64>().ok()?);
    (n >= 1 && w >= 1).then_some((n, w))
}

fn bad(option: &str, value: &str, why: &dyn std::fmt::Display) -> ExitCode {
    eprintln!("bad {option} {value}: {why}; {USAGE}");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let mut cfg = ServerConfig::default();
    let mut wal_dir = None;
    let mut durable = DurableConfig::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match (args[i].as_str(), args.get(i + 1)) {
            ("--bind", Some(v)) => match v.parse::<SocketAddr>() {
                Ok(a) => cfg.bind = a,
                Err(e) => {
                    eprintln!("bad --bind {v}: {e}");
                    return ExitCode::from(2);
                }
            },
            ("--feed", Some(v)) => match v.parse::<SocketAddr>() {
                Ok(a) => cfg.feed_bind = Some(a),
                Err(e) => {
                    eprintln!("bad --feed {v}: {e}");
                    return ExitCode::from(2);
                }
            },
            ("--metrics", Some(v)) => match v.parse::<SocketAddr>() {
                Ok(a) => cfg.metrics_bind = Some(a),
                Err(e) => return bad("--metrics", v, &e),
            },
            ("--wal", Some(v)) => wal_dir = Some(v.into()),
            ("--fsync", Some(v)) => match parse_policy(v) {
                Some(p) => durable.policy = p,
                None => {
                    eprintln!("bad --fsync {v}; {USAGE}");
                    return ExitCode::from(2);
                }
            },
            ("--snapshot-every", Some(v)) => match v.parse::<u64>() {
                Ok(n) => durable.snapshot_every = n,
                Err(e) => {
                    eprintln!("bad --snapshot-every {v}: {e}");
                    return ExitCode::from(2);
                }
            },
            ("--max-order-qty", Some(v)) => match v.parse::<u64>() {
                Ok(n) => cfg.gateway.risk.max_order_quantity = n,
                Err(e) => return bad("--max-order-qty", v, &e),
            },
            ("--max-order-notional", Some(v)) => match v.parse::<u128>() {
                Ok(n) => cfg.gateway.risk.max_order_notional = n,
                Err(e) => return bad("--max-order-notional", v, &e),
            },
            ("--max-position", Some(v)) => match v.parse::<u64>() {
                Ok(n) => cfg.gateway.risk.max_position = n,
                Err(e) => return bad("--max-position", v, &e),
            },
            ("--max-open-notional", Some(v)) => match v.parse::<u128>() {
                Ok(n) => cfg.gateway.risk.max_open_notional = n,
                Err(e) => return bad("--max-open-notional", v, &e),
            },
            ("--collar-bps", Some(v)) => match v.parse::<u32>() {
                Ok(n) => cfg.gateway.risk.collar_bps = Some(n),
                Err(e) => return bad("--collar-bps", v, &e),
            },
            ("--reference", Some(v)) => match v.parse::<i64>() {
                Ok(n) if n > 0 => cfg.gateway.risk.initial_reference = Some(n),
                _ => return bad("--reference", v, &"a price above zero"),
            },
            ("--rate", Some(v)) => match parse_rate(v) {
                Some(r) => cfg.gateway.risk.rate = Some(r),
                None => return bad("--rate", v, &"ORDERS:WINDOW, both at least 1"),
            },
            ("--operator", Some(v)) => match v.parse::<u32>() {
                Ok(n) => cfg.gateway.risk.operator = Some(n),
                Err(e) => return bad("--operator", v, &e),
            },
            (other, _) => {
                eprintln!("unknown argument {other}; {USAGE}");
                return ExitCode::from(2);
            }
        }
        i += 2;
    }
    if let Some(dir) = wal_dir {
        cfg.durability = Some(Durability { dir, cfg: durable });
    }
    match start(cfg) {
        Ok(server) => {
            if let Some(r) = server.recovery() {
                println!(
                    "recovered to record {} (snapshot {:?}, {} replayed{})",
                    r.last_seq,
                    r.snapshot,
                    r.replayed,
                    match &r.torn {
                        Some(t) =>
                            format!(", torn tail of {} bytes cut from {}", t.removed, t.file),
                        None => String::new(),
                    }
                );
                for (file, why) in &r.skipped_snapshots {
                    println!("skipped the snapshot {file}: {why}");
                }
            }
            println!("listening on {}", server.local_addr());
            if let Some(f) = server.feed_addr() {
                println!("market-data feed on {f}");
            }
            if let Some(m) = server.metrics_addr() {
                println!("metrics on http://{m}/metrics");
            }
            loop {
                thread::sleep(Duration::from_secs(3600));
            }
        }
        Err(e) => {
            eprintln!("cannot start: {e}");
            ExitCode::from(1)
        }
    }
}
