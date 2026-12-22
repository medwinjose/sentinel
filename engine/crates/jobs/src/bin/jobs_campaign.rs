//! Runs seeded simulations of the scheduler (`sim`) over a range of seeds on
//! several threads: one CSV line per run and a summary. Fails if a run broke
//! a rule. A run replays exactly from its seed and arguments.
//!
//! jobs_campaign [--nodes N] [--seeds FIRST..LAST] [--policy always|every16]
//!               [--workers W] [--liars L] [--repeated P] [--no-faults]
//!               [--twice] [--threads T]
//!
//! `--twice` runs every seed twice and compares the two.

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use sentinel_gateway::wal::SyncPolicy;
use sentinel_jobs::sim::{run, Report, SimConfig};

struct Args {
    first: u64,
    last: u64,
    base: SimConfig,
    twice: bool,
    threads: usize,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        first: 1,
        last: 100,
        base: SimConfig::new(0, 3),
        twice: false,
        threads: thread::available_parallelism().map_or(1, |n| n.get()),
    };
    let mut args = std::env::args().skip(1);
    while let Some(k) = args.next() {
        match k.as_str() {
            "--no-faults" => a.base.faults = false,
            "--twice" => a.twice = true,
            _ => {
                let v = args.next().ok_or(format!("{k} needs a value"))?;
                let bad = |_| format!("{k}: {v}");
                match k.as_str() {
                    "--nodes" => a.base.nodes = v.parse().map_err(bad)?,
                    "--workers" => a.base.workers = v.parse().map_err(bad)?,
                    "--liars" => a.base.liars = v.parse().map_err(bad)?,
                    "--threads" => a.threads = v.parse().map_err(bad)?,
                    "--repeated" => {
                        a.base.repeated = v.parse().map_err(|_| format!("{k}: {v}"))?;
                    }
                    "--policy" => {
                        a.base.policy = match v.as_str() {
                            "always" => SyncPolicy::Always,
                            "every16" => SyncPolicy::EveryN(16),
                            _ => return Err(format!("unknown policy {v}")),
                        }
                    }
                    "--seeds" => {
                        let (f, l) = v.split_once("..").ok_or("--seeds FIRST..LAST")?;
                        a.first = f.parse().map_err(bad)?;
                        a.last = l.parse().map_err(bad)?;
                    }
                    _ => return Err(format!("unknown option {k}")),
                }
            }
        }
    }
    Ok(a)
}

fn main() -> ExitCode {
    let a = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    let next = AtomicU64::new(a.first);
    let done: Mutex<Vec<Report>> = Mutex::new(Vec::new());
    thread::scope(|s| {
        for _ in 0..a.threads.max(1) {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed > a.last {
                    return;
                }
                let cfg = SimConfig { seed, ..a.base };
                let mut r = run(cfg);
                if a.twice && run(cfg) != r {
                    r.violations.push("a second run differs".into());
                }
                if let Ok(mut d) = done.lock() {
                    d.push(r);
                }
            });
        }
    });
    let mut runs = done.into_inner().unwrap_or_default();
    runs.sort_by_key(|r| r.seed);
    println!(
        "seed,end_ms,records,leases,accepted,reopened,expired,excluded,late,disputed,wrong,\
         liars_compared,liars_excluded,leader_crashes,follower_crashes,partitions,worker_crashes,\
         worker_stalls,driver_restarts,lost,duplicated,history,violations"
    );
    let mut total = [0u64; 19];
    for r in &runs {
        let (c, f) = (r.counts, r.faults);
        let n = [
            r.records,
            c.leases,
            c.accepted,
            c.reopened,
            c.expired,
            c.excluded,
            c.late,
            c.disputed,
            r.wrong,
            r.liars_compared,
            r.liars_excluded,
            f.leader_crashes,
            f.follower_crashes,
            f.partitions,
            f.worker_crashes,
            f.worker_stalls,
            f.driver_restarts,
            f.lost,
            f.duplicated,
        ];
        let text: Vec<String> = n.iter().map(u64::to_string).collect();
        println!(
            "{},{},{},{:016x},{}",
            r.seed,
            r.end_ms,
            text.join(","),
            r.history,
            r.violations.len()
        );
        for (t, v) in total.iter_mut().zip(n) {
            *t += v;
        }
        for v in &r.violations {
            eprintln!("seed {}: {v}", r.seed);
        }
    }
    let failed = runs.iter().filter(|r| !r.violations.is_empty()).count();
    println!("runs {}, failed {failed}; totals {total:?}", runs.len());
    if failed == 0 && !runs.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
