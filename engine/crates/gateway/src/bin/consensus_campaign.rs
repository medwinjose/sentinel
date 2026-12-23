//! Runs seeded simulations of the replicated sequencer with faults
//! (`consensus_sim`) over a range of seeds, on several threads, and prints
//! one CSV line per run and a summary. Exits with failure if any run broke
//! a property.
//!
//! consensus_campaign [--nodes N] [--seeds FIRST..LAST] [--requests R]
//!                    [--policy always|every16|never] [--threads T]
//!                    [--skew S] [--resend-all P] [--no-history-check]
//!                    [--confirm-every R]
//!                    [--deferred-sync]
//!                    [--subscribers F] [--replicas R] [--hash-every K]
//!
//! `--requests` is per client (four clients). `--skew` sets the nodes' clock
//! skew (rates in [1 − S, 1 + S]); `--resend-all` the share of logons after
//! which a client resends every unanswered request. Each run's client history is checked for
//! linearizability unless `--no-history-check` is given. With `--deferred-sync`
//! the nodes sync their logs beside their protocol work, on a simulated
//! disk with delays and stalls. `--subscribers` and
//! `--replicas` run a feed publisher with F subscribers and R
//! divergence-checking replicas on the committed log (checkpoint every K
//! records); each run then also checks their final state, and the summary
//! counts what they did. Each run replays exactly from
//! its seed: a failing seed is re-run alone with the same arguments.

use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::thread;

use sentinel_gateway::consensus_observers::ObserverReport;
use sentinel_gateway::consensus_sim::{run, SimConfig, SimReport};
use sentinel_gateway::wal::SyncPolicy;

struct Args {
    nodes: u32,
    first: u64,
    last: u64,
    requests: u64,
    policy: SyncPolicy,
    threads: usize,
    skew: f64,
    resend_all: f64,
    confirm_every: u64,
    check_history: bool,
    deferred_sync: bool,
    subscribers: u32,
    replicas: u32,
    hash_every: u64,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        nodes: 3,
        first: 1,
        last: 200,
        requests: 500,
        policy: SyncPolicy::Always,
        threads: thread::available_parallelism().map_or(1, |n| n.get()),
        skew: 0.0,
        resend_all: 0.0,
        confirm_every: 0,
        check_history: true,
        deferred_sync: false,
        subscribers: 0,
        replicas: 0,
        hash_every: 50,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        if flag == "--no-history-check" {
            a.check_history = false;
            continue;
        }
        if flag == "--deferred-sync" {
            a.deferred_sync = true;
            continue;
        }
        let value = it.next().ok_or(format!("{flag} needs a value"))?;
        let number = |v: &str| v.parse::<u64>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--nodes" => a.nodes = number(&value)? as u32,
            "--resend-all" => {
                a.resend_all = value
                    .parse::<f64>()
                    .ok()
                    .filter(|s| (0.0..=1.0).contains(s))
                    .ok_or(format!("--resend-all takes a share in [0, 1], not {value}"))?
            }
            "--skew" => {
                a.skew = value
                    .parse::<f64>()
                    .ok()
                    .filter(|s| (0.0..1.0).contains(s))
                    .ok_or(format!("--skew takes a number in [0, 1), not {value}"))?
            }
            "--requests" => a.requests = number(&value)?,
            "--confirm-every" => a.confirm_every = number(&value)?,
            "--subscribers" => a.subscribers = number(&value)? as u32,
            "--replicas" => a.replicas = number(&value)? as u32,
            "--hash-every" => a.hash_every = number(&value)?.max(1),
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
        "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:016x},{:016x},{},{},{}",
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
        r.history_digest,
        r.check_applied,
        r.check_backtracks,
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
                cfg.clock_skew = args.skew;
                cfg.resend_all = args.resend_all;
                cfg.confirm_every = args.confirm_every;
                cfg.check_history = args.check_history;
                cfg.deferred_sync = args.deferred_sync;
                cfg.observers.subscribers = args.subscribers;
                cfg.observers.replicas = args.replicas;
                cfg.observers.hash_every = args.hash_every;
                let mut r = run(cfg);
                // Keep memory flat over long campaigns.
                r.history = Default::default();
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
         history_hash,history_digest,check_applied,check_backtracks,violations"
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
         most events {:?}; history check: most operations applied {:?}, \
         most undone {:?}, slowest {:?} ms; duplicate resends {}",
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
        results.iter().map(|r| r.check_applied).max(),
        results.iter().map(|r| r.check_backtracks).max(),
        results.iter().map(|r| r.check_us / 1_000).max(),
        sum(&|r| r.duplicate_resends),
    );
    if args.deferred_sync {
        eprintln!(
            "deferred syncs: {} finished, {} snapshot files written; {} jobs stalled, {} void",
            sum(&|r| r.syncs),
            sum(&|r| r.snapshot_files),
            sum(&|r| r.sync_stalls),
            sum(&|r| r.syncs_void),
        );
    }
    let seen: Vec<_> = results
        .iter()
        .filter_map(|r| r.observers.as_ref())
        .collect();
    if !seen.is_empty() {
        let total = |f: &dyn Fn(&ObserverReport) -> u64| seen.iter().map(|o| f(o)).sum::<u64>();
        eprintln!(
            "observers in {} runs: records {}, feed messages {} (lost {}, duplicated {}), \
             requests {}, gaps {}, snapshots {}; checkpoints agreed {}, replicas flagged {}, \
             rebuilt {}; slowest settle {:?} ms",
            seen.len(),
            total(&|o| o.records),
            total(&|o| o.feed_sent),
            total(&|o| o.feed_lost),
            total(&|o| o.feed_duplicated),
            total(&|o| o.feed_requests),
            total(&|o| o.feed_gaps),
            total(&|o| o.snapshots),
            total(&|o| o.agreed),
            total(&|o| o.flagged.len() as u64),
            total(&|o| o.rebuilt),
            seen.iter().map(|o| o.settle_ms).max(),
        );
    }
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
