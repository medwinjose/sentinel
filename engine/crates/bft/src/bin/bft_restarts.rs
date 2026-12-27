//! Stops correct replicas at every write of seeded simulations and starts
//! them again from their files; prints a summary per behaviour:
//!
//! bft_restarts [--n N] [--seeds S] [--from SEED] [--behaviour NAME|all]
//!              [--requests R] [--pipeline P] [--workers W]
//!
//! For each seed and behaviour one run without a stop counts the writes.
//! Then, for each of them, the replica that writes is stopped with the
//! write lost, with it kept and nothing said, and with it kept and said;
//! and all correct replicas at once with it kept. A run fails if a replica
//! contradicts what it signed before, or for any reason a run of
//! `bft_campaign` fails. Exit status 1 if any run failed.

use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use sentinel_bft::sim::{run, Behaviour, Crash, Crashes, SimConfig};

struct Args {
    n: u32,
    seeds: u64,
    from: u64,
    behaviours: Vec<Behaviour>,
    requests: u64,
    /// Batches on their way at once; replicas that run as processes have 1.
    pipeline: u64,
    workers: usize,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        n: 4,
        seeds: 1,
        from: 1,
        behaviours: Behaviour::ALL.to_vec(),
        requests: 20,
        pipeline: 4,
        workers: thread::available_parallelism().map_or(4, |n| n.get()),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        let bad = |e: std::num::ParseIntError| format!("{flag}: {e}");
        match flag.as_str() {
            "--n" => a.n = v.parse().map_err(bad)?,
            "--seeds" => a.seeds = v.parse().map_err(bad)?,
            "--from" => a.from = v.parse().map_err(bad)?,
            "--requests" => a.requests = v.parse().map_err(bad)?,
            "--pipeline" => a.pipeline = v.parse().map_err(bad)?,
            "--workers" => a.workers = v.parse().map_err(bad)?,
            "--behaviour" if v == "all" => {}
            "--behaviour" => {
                a.behaviours = vec![Behaviour::parse(&v).ok_or(format!("unknown behaviour {v}"))?];
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.n < 4 {
        return Err("--n must be at least 4".into());
    }
    Ok(a)
}

/// The results of `f` over `items`, computed by `workers` threads.
fn over<T: Sync, R: Send>(items: &[T], workers: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let work = || {
        let take = || items.get(next.fetch_add(1, Ordering::Relaxed));
        std::iter::from_fn(take).map(&f).collect::<Vec<R>>()
    };
    thread::scope(|s| {
        let all: Vec<_> = (0..workers.max(1)).map(|_| s.spawn(work)).collect();
        all.into_iter()
            .flat_map(|t| t.join().unwrap_or_default())
            .collect()
    })
}

fn main() -> ExitCode {
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    let mut plain = Vec::new();
    for &b in &a.behaviours {
        for seed in a.from..a.from + a.seeds {
            let mut cfg = SimConfig::short(seed, a.n, b);
            cfg.requests_per_client = a.requests;
            cfg.pipeline = a.pipeline;
            cfg.durable = true;
            plain.push(cfg);
        }
    }
    let writes = over(&plain, a.workers, |cfg| (cfg.clone(), run(cfg.clone())));
    let mut stops = Vec::new();
    let mut failed = 0u64;
    for (cfg, r) in &writes {
        if !r.passed() {
            failed += 1;
            eprintln!(
                "{} seed {} without a stop: {:?}",
                r.behaviour, r.seed, r.violations
            );
        }
        for at_write in 1..=r.writes {
            for (what, all) in [
                (Crash::Lost, false),
                (Crash::Kept, false),
                (Crash::Said, false),
                (Crash::Kept, true),
            ] {
                let crashes = Crashes {
                    at_write,
                    what,
                    all,
                    down_ms: 150,
                };
                stops.push(cfg.clone().crashing(crashes));
            }
        }
    }
    let runs = over(&stops, a.workers, |cfg| {
        let r = run(cfg.clone());
        (cfg.behaviour, cfg.crashes, r)
    });
    println!(
        "behaviour,n,runs,writes_stopped_at,restarts,exclusions,failed,ended_behind,slowest_ms"
    );
    for &b in &a.behaviours {
        let mine: Vec<_> = runs.iter().filter(|(x, ..)| *x == b).collect();
        let bad: Vec<_> = mine
            .iter()
            .filter(|(_, _, r)| !r.passed() || r.restarts == 0)
            .collect();
        for (_, c, r) in bad.iter().take(5) {
            eprintln!("{} seed {} {c:?}: {:?}", r.behaviour, r.seed, r.violations);
        }
        failed += bad.len() as u64;
        println!(
            "{},{},{},{},{},{},{},{},{}",
            b.name(),
            a.n,
            mine.len(),
            mine.len() / 4,
            mine.iter().map(|(_, _, r)| r.restarts).sum::<u64>(),
            mine.iter()
                .map(|(_, _, r)| r.exclusions.len())
                .sum::<usize>(),
            bad.len(),
            mine.iter().filter(|(_, _, r)| r.behind > 0).count(),
            mine.iter()
                .filter_map(|(_, _, r)| r.done_after_ms)
                .max()
                .unwrap_or(0)
        );
    }
    eprintln!("total runs={} failed={failed}", runs.len() + writes.len());
    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
