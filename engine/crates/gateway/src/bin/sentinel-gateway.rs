//! Runs the order-entry gateway on a loopback address until the process is
//! stopped.
//!
//! sentinel-gateway [--bind 127.0.0.1:7001] [--feed 127.0.0.1:7002]
//!                  [--wal DIR [--fsync always|never|every:N] [--snapshot-every N]]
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
    "[--wal DIR [--fsync always|never|every:N] [--snapshot-every N]]"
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
            }
            println!("listening on {}", server.local_addr());
            if let Some(f) = server.feed_addr() {
                println!("market-data feed on {f}");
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
