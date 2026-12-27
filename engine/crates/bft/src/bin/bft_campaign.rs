//! Runs seeded simulations of the Byzantine-fault-tolerant ordering and
//! prints one CSV line per run and a summary per behaviour:
//!
//! bft_campaign [--n N] [--seeds S] [--from SEED] [--behaviour NAME|all]
//!              [--requests R] [--confirm-every K] [--remember N]
//!              [--pipeline P] [--twice]
//!
//! `--twice` runs every seed a second time and fails the run if the two
//! history hashes differ. `--remember` lets each replica remember about N
//! signatures that held, which must change no history. `--pipeline` sets how
//! many batches are on their way at once, 4 unless given; replicas that run
//! as processes have 1. Exit status 1 if any run failed.

use std::process::ExitCode;

use sentinel_bft::sim::{run, Behaviour, SimConfig};

struct Args {
    n: u32,
    seeds: u64,
    from: u64,
    behaviours: Vec<Behaviour>,
    requests: u64,
    confirm_every: u64,
    remember: usize,
    pipeline: u64,
    twice: bool,
}

fn parse() -> Result<Args, String> {
    let mut a = Args {
        n: 4,
        seeds: 20,
        from: 1,
        behaviours: Behaviour::ALL.to_vec(),
        requests: 150,
        confirm_every: 0,
        remember: 0,
        pipeline: 4,
        twice: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--n" => a.n = value()?.parse().map_err(|e| format!("--n: {e}"))?,
            "--seeds" => a.seeds = value()?.parse().map_err(|e| format!("--seeds: {e}"))?,
            "--from" => a.from = value()?.parse().map_err(|e| format!("--from: {e}"))?,
            "--requests" => {
                a.requests = value()?.parse().map_err(|e| format!("--requests: {e}"))?;
            }
            "--confirm-every" => {
                a.confirm_every = value()?
                    .parse()
                    .map_err(|e| format!("--confirm-every: {e}"))?;
            }
            "--remember" => {
                a.remember = value()?.parse().map_err(|e| format!("--remember: {e}"))?;
            }
            "--pipeline" => {
                a.pipeline = value()?.parse().map_err(|e| format!("--pipeline: {e}"))?;
            }
            "--behaviour" => {
                let v = value()?;
                if v != "all" {
                    a.behaviours =
                        vec![Behaviour::parse(&v).ok_or(format!("unknown behaviour {v}"))?];
                }
            }
            "--twice" => a.twice = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if a.n < 4 {
        return Err("--n must be at least 4".into());
    }
    Ok(a)
}

fn main() -> ExitCode {
    let args = match parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    };
    println!(
        "behaviour,n,seed,passed,answered,requests,executed,max_view,view_changes,\
         state_transfers,provable_faults,exclusions,faults_end_ms,done_after_ms,end_ms,\
         events,history_hash,first_violation"
    );
    let mut failed = 0u64;
    let mut runs = 0u64;
    for &b in &args.behaviours {
        let mut ok = 0u64;
        let mut provable = 0u64;
        let mut worst_done = 0u64;
        for seed in args.from..args.from + args.seeds {
            let mut cfg = SimConfig::new(seed, args.n, b);
            cfg.requests_per_client = args.requests;
            cfg.confirm_every = args.confirm_every;
            cfg.remember = args.remember;
            cfg.pipeline = args.pipeline;
            let mut r = run(cfg.clone());
            if args.twice {
                let again = run(cfg);
                if again.history_hash != r.history_hash {
                    r.violations.push(format!(
                        "history hash differs between two runs ({:016x}, {:016x})",
                        r.history_hash, again.history_hash
                    ));
                }
            }
            runs += 1;
            if r.passed() {
                ok += 1;
            } else {
                failed += 1;
            }
            if !r.provable_faults.is_empty() {
                provable += 1;
            }
            worst_done = worst_done.max(r.done_after_ms.unwrap_or(u64::MAX));
            let exclusions: Vec<String> = r
                .exclusions
                .iter()
                .map(|(o, a, k)| format!("{o}>{a}:{k}"))
                .collect();
            let faults: Vec<String> = r.provable_faults.iter().map(u32::to_string).collect();
            println!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:016x},{}",
                b.name(),
                r.n,
                r.seed,
                r.passed(),
                r.answered,
                r.requests,
                r.executed,
                r.max_view,
                r.view_changes,
                r.state_transfers,
                faults.join(" "),
                exclusions.join(" "),
                r.faults_end_ms,
                r.done_after_ms.map_or("none".into(), |t| t.to_string()),
                r.end_ms,
                r.events,
                r.history_hash,
                r.violations
                    .first()
                    .map_or("", String::as_str)
                    .replace(',', ";"),
            );
        }
        eprintln!(
            "summary behaviour={} n={} runs={} passed={ok} with_provable_fault={provable} \
             max_done_after_ms={worst_done}",
            b.name(),
            args.n,
            args.seeds,
        );
    }
    eprintln!("total runs={runs} failed={failed}");
    if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
