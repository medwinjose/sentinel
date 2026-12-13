//! Runs seeded simulations of the replicated sequencer with faults
//! (`consensus_sim`) over a range of seeds, on several threads, and prints
//! one CSV line per run and a summary. Exits with failure if any run broke
//! a property.
//!
//! consensus_campaign [--nodes N] [--seeds FIRST..LAST] [--requests R]
//!                    [--policy always|every16|never] [--threads T]
//!
//! `--requests` is per client (four clients). Each run replays exactly from
//! its seed: a failing seed is re-run alone with the same arguments.

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use sentinel_gateway::consensus_sim::{run, SimConfig, SimReport};
use sentinel_gateway::wal::SyncPolicy;

struct Args {
    nodes: u32,
    first: u64,
    last: u64,
    requests: u64,
    policy: SyncPolicy,
    threads: usize,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        nodes: 3,
        first: 1,
        last: 200,
        requests: 500,
        policy: SyncPolicy::Always,
        threads: thread::available_parallelism().map_or(1, |n| n.get()),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().ok_or(format!("{flag} needs a value"))?;
        let number = |v: &str| v.parse::<u64>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--nodes" => a.nodes = number(&value)? as u32,
            "--requests" => a.requests = number(&value)?,
            "--threads" => a.threads = number(&value)?.max(1) as usize,
            "--seeds" => {
                let (lo, hi) = value
                    .split_once("..")
                    .ok_or("--seeds takes FIRST..LAST".to_string())?;
                a.first = number(lo)?;
                a.last = number(hi)?;
            }
            "--policy" => {
                a.policy = match value.as_str() {
                    "always" => SyncPolicy::Always,
                    "every16" => SyncPolicy::EveryN(16),
                    "never" => SyncPolicy::Never,
                    other => return Err(format!("unknown policy {other}")),
                }
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    if a.nodes == 0 || a.first > a.last {
        return Err("need at least one node and FIRST <= LAST".into());
    }
    Ok(a)
}

fn line(r: &SimReport) -> String {
    let f = &r.faults;
    let opt = |v: Option<u64>| v.map_or("none".to_string(), |t| t.to_string());
    format!(
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:016x},{}",
        r.seed,
        r.nodes,
        r.requests,
        r.answered,
        r.committed,
        f.leader_crashes[0],
        f.leader_crashes[1],
        f.leader_crashes[2],
        f.leader_crashes[3],
        f.follower_crashes,
        f.partitions,
        f.lost,
        f.duplicated,
        r.installs,
        r.leader_terms,
        r.faults_end_ms,
        opt(r.leader_after_ms),
        opt(r.pending_after_ms),
        r.end_ms,
        r.events,
        r.outputs,
        r.history_hash,
        r.violations.join(" | ").replace(',', ";"),
    )
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("consensus_campaign: {e}");
            return ExitCode::FAILURE;
        }
    };
    let next = AtomicU64::new(args.first);
    let results: Mutex<Vec<SimReport>> = Mutex::new(Vec::new());
    thread::scope(|s| {
        for _ in 0..args.threads {
            s.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed > args.last {
                    break;
                }
                let mut cfg = SimConfig::new(seed, args.nodes);
                cfg.requests_per_client = args.requests;
                cfg.policy = args.policy;
                let r = run(cfg);
                if let Ok(mut v) = results.lock() {
                    v.push(r);
                }
            });
        }
    });
    let mut results = match results.into_inner() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("consensus_campaign: a worker failed");
            return ExitCode::FAILURE;
        }
    };
    results.sort_by_key(|r| r.seed);
    println!(
        "seed,nodes,requests,answered,committed,crash_before_append,crash_after_append,\
         crash_majority_unknown,crash_after_commit,follower_crashes,partitions,lost,duplicated,\
         installs,leader_terms,faults_end_ms,leader_after_ms,pending_after_ms,end_ms,events,outputs,\
         history_hash,violations"
    );
    for r in &results {
        println!("{}", line(r));
    }
    let failed: Vec<u64> = results
        .iter()
        .filter(|r| !r.passed())
        .map(|r| r.seed)
        .collect();
    let sum = |f: &dyn Fn(&SimReport) -> u64| results.iter().map(f).sum::<u64>();
    let worst = |f: &dyn Fn(&SimReport) -> Option<u64>| results.iter().filter_map(f).max();
    let mut crashes = [0u64; 4];
    for r in &results {
        for (c, n) in crashes.iter_mut().zip(r.faults.leader_crashes) {
            *c += n;
        }
    }
    eprintln!(
        "runs {}, failed {} {:?}; requests {}, answered {}; leader crashes {:?}, \
         follower crashes {}, partitions {}, lost {}, duplicated {}, installs {}; \
         runs without a leader crash of each kind {}; \
         slowest leader after faults {:?} ms, slowest pending answered {:?} ms, \
         most events {:?}",
        results.len(),
        failed.len(),
        failed,
        sum(&|r| r.requests),
        sum(&|r| r.answered),
        crashes,
        sum(&|r| r.faults.follower_crashes),
        sum(&|r| r.faults.partitions),
        sum(&|r| r.faults.lost),
        sum(&|r| r.faults.duplicated),
        sum(&|r| r.installs),
        results
            .iter()
            .filter(|r| r.faults.leader_crashes.contains(&0))
            .count(),
        worst(&|r| r.leader_after_ms),
        worst(&|r| r.pending_after_ms),
        results.iter().map(|r| r.events).max(),
    );
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
