//! Runs the order-entry gateway on a loopback address until the process is
//! stopped.
//!
//! sentinel-gateway [--bind 127.0.0.1:7001] [--feed 127.0.0.1:7002]

use std::net::SocketAddr;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use sentinel_gateway::server::{start, ServerConfig};

fn main() -> ExitCode {
    let mut cfg = ServerConfig::default();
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
            (other, _) => {
                eprintln!(
                    "unknown argument {other}; usage: sentinel-gateway                      [--bind 127.0.0.1:7001] [--feed 127.0.0.1:7002]"
                );
                return ExitCode::from(2);
            }
        }
        i += 2;
    }
    match start(cfg) {
        Ok(server) => {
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
