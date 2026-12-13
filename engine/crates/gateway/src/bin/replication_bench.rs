//! Measures replication on one machine: throughput of a sequencer shipping
//! its log to 1, 3 and 5 replicas (inline, on threads, over loopback TCP),
//! and the time to rebuild a restarted replica by state transfer and by
//! replay of the whole log, at several log lengths.
//!
//! replication_bench throughput [--requests N] [--batch B] [--every K]
//! replication_bench recovery [--every K]
//!
//! The sequencer's log is kept in memory (no disk sync), so the figures are
//! for the replication path alone. Prints CSV with a header line.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sentinel_gateway::gateway::GatewayConfig;
use sentinel_gateway::protocol::Request;
use sentinel_gateway::replica_net::{serve, wait_until, ReplicaServer, TcpLink, ThreadLink};
use sentinel_gateway::replication::{
    Cluster, Event, InlineLink, Rejoin, Replica, ReplicaLink, Sequencer,
};
use sentinel_gateway::snapshot::{recover, DurableConfig};
use sentinel_gateway::storage::MemStorage;
use sentinel_gateway::wal::SyncPolicy;

const LIMIT: Duration = Duration::from_secs(600);

/// SplitMix64: a small seeded generator (the crate has no dependency for
/// this outside its tests).
struct Mix(u64);

impl Mix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `lo..=hi` (the modulo bias is negligible here).
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Seeded valid requests of four clients: new orders around one price,
/// cancels and replaces of earlier orders.
fn workload(seed: u64, n: usize) -> Vec<(u32, u64, Request)> {
    let mut rng = Mix(seed);
    let mut next_cl = [1u64; 4];
    let mut next_seq = [1u64; 4];
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let c = rng.range(0, 3) as usize;
        let r = rng.unit();
        let known = rng.range(1, next_cl[c].max(2) - 1);
        let request = if r < 0.6 {
            next_cl[c] += 1;
            Request::NewOrder {
                cl_ord_id: next_cl[c] - 1,
                side: rng.range(0, 1) as u8,
                price: rng.range(95, 105) as i64,
                quantity: rng.range(1, 20),
            }
        } else if r < 0.85 {
            Request::Cancel { cl_ord_id: known }
        } else {
            next_cl[c] += 1;
            Request::Replace {
                cl_ord_id: known,
                new_cl_ord_id: next_cl[c] - 1,
                price: rng.range(95, 105) as i64,
                quantity: rng.range(1, 20),
            }
        };
        out.push((c as u32 + 1, next_seq[c], request));
        next_seq[c] += 1;
    }
    out
}

fn sequencer() -> Result<Sequencer<MemStorage>, String> {
    let cfg = DurableConfig {
        policy: SyncPolicy::Never,
        segment_bytes: 64 << 20,
        snapshot_every: 0,
    };
    let (gw, d, _) =
        recover(MemStorage::new(), cfg, GatewayConfig::default()).map_err(|e| e.to_string())?;
    Ok(Sequencer::new(gw, d))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Transport {
    Inline,
    Threads,
    Tcp,
}

type Links = BTreeMap<u32, Box<dyn ReplicaLink>>;

fn links(t: Transport, n: u32, every: u64) -> Result<(Links, Vec<ReplicaServer>), String> {
    let mut links: BTreeMap<u32, Box<dyn ReplicaLink>> = BTreeMap::new();
    let mut servers = Vec::new();
    for id in 1..=n {
        let r = Replica::new(GatewayConfig::default(), every);
        let link: Box<dyn ReplicaLink> = match t {
            Transport::Inline => Box::new(InlineLink::new(r)),
            Transport::Threads => Box::new(ThreadLink::spawn(r).map_err(|e| e.to_string())?),
            Transport::Tcp => {
                let srv = serve("127.0.0.1:0".parse().map_err(|_| "addr")?, r)
                    .map_err(|e| e.to_string())?;
                let l = TcpLink::connect(srv.local_addr()).map_err(|e| e.to_string())?;
                servers.push(srv);
                Box::new(l)
            }
        };
        links.insert(id, link);
    }
    Ok((links, servers))
}

fn throughput(requests: usize, batch: usize, every: u64) -> Result<(), String> {
    println!("transport,replicas,requests,batch,checkpoint_every,seconds,records_per_s");
    let msgs = workload(1, requests);
    let last = (requests as u64 / every) * every;
    for t in [Transport::Inline, Transport::Threads, Transport::Tcp] {
        for n in [1u32, 3, 5] {
            let (l, servers) = links(t, n, every)?;
            let mut c = Cluster::new(sequencer()?, l);
            let start = Instant::now();
            for chunk in msgs.chunks(batch) {
                c.submit(chunk).map_err(|e| e.to_string())?;
                c.pump();
            }
            let done = wait_until(LIMIT, || {
                c.pump();
                c.monitor.agreed(last).is_some()
            });
            let secs = start.elapsed().as_secs_f64();
            if !done {
                return Err(format!("{t:?} {n}: last checkpoint not agreed"));
            }
            if c.events.iter().any(|e| !matches!(e, Event::Agreed { .. })) {
                return Err(format!("{t:?} {n}: unexpected events"));
            }
            println!(
                "{t:?},{n},{requests},{batch},{every},{secs:.3},{:.0}",
                requests as f64 / secs
            );
            drop(c);
            drop(servers);
        }
    }
    Ok(())
}

fn recovery(every: u64) -> Result<(), String> {
    println!("log_records,rejoin,seconds,records_applied_by_the_restarted_replica");
    for len in [10_000usize, 50_000, 100_000] {
        let msgs = workload(2, len);
        for how in [Rejoin::StateTransfer, Rejoin::Replay] {
            let (l, _servers) = links(Transport::Threads, 3, every)?;
            let mut c = Cluster::new(sequencer()?, l);
            for chunk in msgs.chunks(64) {
                c.submit(chunk).map_err(|e| e.to_string())?;
                c.pump();
            }
            let last = (len as u64 / every) * every;
            if !wait_until(LIMIT, || {
                c.pump();
                c.monitor.agreed(last).is_some()
            }) {
                return Err("log not agreed".into());
            }
            c.crash(3);
            let fresh = ThreadLink::spawn(Replica::new(GatewayConfig::default(), every))
                .map_err(|e| e.to_string())?;
            let start = Instant::now();
            c.restart(3, Box::new(fresh), how);
            // Requests up to the next checkpoint follow the restart; the
            // replica has recovered once it has reported that checkpoint's
            // hash and votes again.
            let extra = workload_tail(&msgs, every as usize);
            c.submit(&extra).map_err(|e| e.to_string())?;
            let next = last + every;
            let ok = wait_until(LIMIT, || {
                c.pump();
                c.monitor.reported(3) >= Some(next)
                    && c.monitor.agreed(next).is_some()
                    && c.events
                        .iter()
                        .any(|e| matches!(e, Event::Rebuilt { replica: 3, .. }))
            });
            let secs = start.elapsed().as_secs_f64();
            if !ok {
                return Err(format!("{len} {how:?}: not rebuilt"));
            }
            let replayed = match how {
                Rejoin::StateTransfer => extra.len(),
                Rejoin::Replay => len + extra.len(),
            };
            println!("{len},{how:?},{secs:.4},{replayed}");
        }
    }
    Ok(())
}

/// `k` further requests continuing the clients' request numbers: cancels
/// of unknown ids (accepted as requests, rejected by the book).
fn workload_tail(msgs: &[(u32, u64, Request)], k: usize) -> Vec<(u32, u64, Request)> {
    let mut next = [0u64; 4];
    for (c, s, _) in msgs {
        next[*c as usize - 1] = *s;
    }
    (0..k)
        .map(|i| {
            next[0] += 1;
            (
                1,
                next[0],
                Request::Cancel {
                    cl_ord_id: u64::MAX - i as u64,
                },
            )
        })
        .collect()
}

fn arg(args: &[String], name: &str, default: u64) -> Result<u64, String> {
    match args.iter().position(|a| a == name) {
        Some(i) => args
            .get(i + 1)
            .and_then(|v| v.parse().ok())
            .filter(|&v| v > 0)
            .ok_or(format!("{name} needs a positive number")),
        None => Ok(default),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("throughput") => (|| {
            throughput(
                arg(&args, "--requests", 200_000)? as usize,
                arg(&args, "--batch", 16)? as usize,
                arg(&args, "--every", 1_000)?,
            )
        })(),
        Some("recovery") => (|| recovery(arg(&args, "--every", 1_000)?))(),
        _ => Err("usage: replication_bench throughput|recovery [options]".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
