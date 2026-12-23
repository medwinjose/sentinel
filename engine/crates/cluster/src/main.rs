//! The whole exchange on one machine, as processes of its own that talk over
//! loopback ports, taken through a scripted scenario and checked. See
//! `docs/cluster.md`.
//!
//! ```text
//! sentinel-cluster [--events N] [--seed N] [--dir DIR]
//! sentinel-cluster byzantine [--behaviour NAME] [--requests N] [--seed N] [--dir DIR]
//! ```
//!
//! It starts three nodes of the replicated sequencer, three replicas of the
//! exchange, an observer (market-data feed and divergence checks) and a
//! trader (the simulation's agents), kills nodes on the way, gives one
//! replica a wrong record, and exits with 0 only if every check holds. The
//! other commands (`node`, `replica`, `observer`, `trader`) are the
//! processes it starts; each ends when its standard input closes.

mod byzantine;
mod parts;
mod scenario;

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::process::ExitCode;
use std::str::FromStr;

/// `--name value` pairs.
pub struct Options(BTreeMap<String, String>);

impl Options {
    fn parse(args: &[String], known: &[&str]) -> Result<Self, String> {
        let mut all = BTreeMap::new();
        for pair in args.chunks(2) {
            let name = pair[0].strip_prefix("--").unwrap_or_default();
            if !known.contains(&name) {
                return Err(format!("unknown option {}", pair[0]));
            }
            let value = pair.get(1).ok_or(format!("{} needs a value", pair[0]))?;
            all.insert(name.to_string(), value.clone());
        }
        Ok(Self(all))
    }

    fn maybe<T: FromStr>(&self, name: &str) -> Result<Option<T>, String> {
        let bad = |v: &String| format!("--{name}: {v}");
        self.0
            .get(name)
            .map(|v| v.parse().map_err(|_| bad(v)))
            .transpose()
    }

    fn get<T: FromStr>(&self, name: &str) -> Result<T, String> {
        self.maybe(name)?.ok_or(format!("--{name} is missing"))
    }

    /// Ports separated by commas.
    fn ports(&self, name: &str) -> Result<Vec<u16>, String> {
        let list: String = self.get(name)?;
        let ports: Result<Vec<u16>, _> = list.split(',').map(str::parse).collect();
        ports.map_err(|_| format!("--{name}: {list}"))
    }
}

pub fn local(port: u16) -> SocketAddr {
    (Ipv4Addr::LOCALHOST, port).into()
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let part = args.first().filter(|a| !a.starts_with("--")).cloned();
    let rest = &args[usize::from(part.is_some())..];
    let options = |known: &[&str]| Options::parse(rest, known);
    let done = match part.as_deref() {
        None => options(&["events", "seed", "dir"]).and_then(|o| scenario::run(&o)),
        Some("node") => options(&["id", "peers", "clients", "tails", "metrics", "dir"])
            .and_then(|o| parts::node(&o)),
        Some("replica") => {
            options(&["port", "hash-every", "fault"]).and_then(|o| parts::replica(&o))
        }
        Some("observer") => {
            options(&["tails", "feed", "replicas"]).and_then(|o| parts::observer(&o))
        }
        Some("trader") => {
            options(&["clients", "feed", "seed", "events", "out"]).and_then(|o| parts::trader(&o))
        }
        Some("byzantine") => {
            options(&["behaviour", "requests", "seed", "dir"]).and_then(|o| byzantine::run(&o))
        }
        Some("bft-replica") => options(&["id", "ports", "keys", "dir", "behaviour"])
            .and_then(|o| byzantine::replica(&o)),
        Some("bft-client") => options(&["id", "ports", "keys", "requests", "seed", "out"])
            .and_then(|o| byzantine::client(&o)),
        Some("judge") => options(&["keys", "proof"]).and_then(|o| byzantine::judge(&o)),
        Some(c) => Err(format!("unknown command {c}")),
    };
    match done {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(2),
        Err(e) => {
            eprintln!("sentinel-cluster {}: {e}", part.unwrap_or_default());
            ExitCode::FAILURE
        }
    }
}
