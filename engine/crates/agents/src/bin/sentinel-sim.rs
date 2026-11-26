//! Command-line runner for the simulation.
//!
//! ```text
//! sentinel-sim run [--seed N] [--steps N] [--strength S] [--adaptive]
//! sentinel-sim sweep --out FILE [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! sentinel-sim phase-boundary --out FILE [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! ```
//!
//! `sweep` runs every regime and `phase-boundary` every grid cell, each seed
//! twice: with the trust modifier off (s = 0) and with s = `--strength`. Both
//! write one CSV row per seed and compute no test statistic. Rows are written
//! in seed order, so the output does not depend on the number of threads.

use sentinel_agents::sim::{
    phase_grid, phase_grid_cell, regimes, run, MmSummary, SimConfig, SimResult,
};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::process::ExitCode;

struct Options {
    seed: u64,
    seeds: u64,
    first_seed: u64,
    steps: usize,
    strength: f64,
    threads: usize,
    out: Option<String>,
    adaptive: bool,
}

fn parse(args: &[String], default_seeds: u64) -> Result<Options, String> {
    let mut o = Options {
        seed: 42,
        seeds: default_seeds,
        first_seed: 100,
        steps: 5000,
        strength: 10.0,
        threads: std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1),
        out: None,
        adaptive: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--adaptive" {
            o.adaptive = true;
            continue;
        }
        let value = it
            .next()
            .ok_or_else(|| format!("missing value after {flag}"))?;
        let bad = |e: &dyn std::fmt::Display| format!("invalid value for {flag}: {value} ({e})");
        match flag.as_str() {
            "--seed" => o.seed = value.parse().map_err(|e| bad(&e))?,
            "--seeds" => o.seeds = value.parse().map_err(|e| bad(&e))?,
            "--first-seed" => o.first_seed = value.parse().map_err(|e| bad(&e))?,
            "--steps" => o.steps = value.parse().map_err(|e| bad(&e))?,
            "--strength" => o.strength = value.parse().map_err(|e| bad(&e))?,
            "--threads" => o.threads = value.parse().map_err(|e| bad(&e))?,
            "--out" => o.out = Some(value.clone()),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    o.threads = o.threads.max(1);
    Ok(o)
}

/// Applies `f` to each seed on up to `threads` threads; results keep seed order.
fn par_map<T, F>(seeds: &[u64], threads: usize, f: F) -> Result<Vec<T>, String>
where
    T: Send,
    F: Fn(u64) -> T + Sync,
{
    let chunk = seeds.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let handles: Vec<_> = seeds
            .chunks(chunk)
            .map(|part| scope.spawn(|| part.iter().map(|&s| f(s)).collect::<Vec<T>>()))
            .collect();
        let mut out = Vec::with_capacity(seeds.len());
        for h in handles {
            out.extend(
                h.join()
                    .map_err(|_| "a worker thread panicked".to_string())?,
            );
        }
        Ok(out)
    })
}

fn mm_of(r: &SimResult) -> Result<&MmSummary, String> {
    r.mm.as_ref()
        .ok_or_else(|| "configuration has no market maker".to_string())
}

fn open_out(o: &Options) -> Result<BufWriter<File>, String> {
    let path = o.out.as_deref().ok_or("--out FILE is required")?;
    File::create(path)
        .map(BufWriter::new)
        .map_err(|e| format!("cannot create {path}: {e}"))
}

fn io(e: std::io::Error) -> String {
    format!("write failed: {e}")
}

fn cmd_run(o: &Options) -> Result<(), String> {
    let base = if o.adaptive {
        SimConfig::adaptive_vs_mm(o.seed, o.steps)
    } else {
        SimConfig::standard(o.seed, o.steps)
    };
    let r = run(&base.with_trust_modifier(o.strength));
    println!(
        "seed {} steps {} strength {} (simulation)",
        o.seed, o.steps, o.strength
    );
    println!(
        "events {} trades {} rejected orders {}",
        r.stats.events,
        r.stats.trades,
        r.stats.total_rejected()
    );
    for a in &r.stats.agents {
        println!(
            "agent {}: events {} placed {} rejected {} cancels {} (not found {}) maker fills {} taker fills {} filled qty {}",
            a.agent_id,
            a.events,
            a.orders_placed,
            a.orders_rejected,
            a.cancels,
            a.cancels_not_found,
            a.maker_fills,
            a.taker_fills,
            a.filled_quantity
        );
    }
    for (id, t) in &r.trust_scores {
        println!("trust agent {id}: {t:.4}");
    }
    if let Some(mm) = &r.mm {
        println!(
            "market maker: pnl {:.2} ticks, inventory {}, markout at fill {:.2} ticks x qty, bid fills {}, ask fills {}, quotes {} (skipped {}), gamma {}, kappa {}, mean effective gamma {:.4}",
            mm.pnl,
            mm.inventory,
            mm.adverse_selection_cost,
            mm.bid_fills,
            mm.ask_fills,
            mm.quotes_placed,
            mm.quotes_skipped,
            mm.gamma,
            mm.kappa,
            mm.mean_effective_gamma
        );
        for (id, n) in &mm.fills_by_counterparty {
            println!("market maker fills against agent {id}: {n}");
        }
    }
    Ok(())
}

fn cmd_sweep(o: &Options) -> Result<(), String> {
    let mut w = open_out(o)?;
    writeln!(
        w,
        "Regime,Seed,Base_PnL,Base_AS_Cost,Base_Inv_Var,Mod_PnL,Mod_AS_Cost,Mod_Inv_Var,PnL_Diff,AS_Cost_Diff"
    )
    .map_err(io)?;
    let seeds: Vec<u64> = (o.first_seed..o.first_seed + o.seeds).collect();
    for regime in regimes() {
        let rows = par_map(&seeds, o.threads, |seed| {
            let base = run(&regime.config(seed, o.steps, 0.0));
            let modified = run(&regime.config(seed, o.steps, o.strength));
            (seed, base, modified)
        })?;
        for (seed, base, modified) in rows {
            let (b, m) = (mm_of(&base)?, mm_of(&modified)?);
            writeln!(
                w,
                "{},{},{},{},{},{},{},{},{},{}",
                regime.name,
                seed,
                b.pnl,
                b.adverse_selection_cost,
                b.inventory_variance,
                m.pnl,
                m.adverse_selection_cost,
                m.inventory_variance,
                b.pnl - m.pnl,
                b.adverse_selection_cost - m.adverse_selection_cost
            )
            .map_err(io)?;
        }
        eprintln!("{}: {} seeds done", regime.name, seeds.len());
    }
    w.flush().map_err(io)
}

fn cmd_phase(o: &Options) -> Result<(), String> {
    let mut w = open_out(o)?;
    writeln!(w, "spoofer_lambda0,noise_lambda0,seed,base_as,mod_as").map_err(io)?;
    let seeds: Vec<u64> = (o.first_seed..o.first_seed + o.seeds).collect();
    for (spoofer_mu, noise_mu) in phase_grid() {
        let cell = phase_grid_cell(spoofer_mu, noise_mu);
        let rows = par_map(&seeds, o.threads, |seed| {
            let base = run(&cell.config(seed, o.steps, 0.0));
            let modified = run(&cell.config(seed, o.steps, o.strength));
            (seed, base, modified)
        })?;
        for (seed, base, modified) in rows {
            writeln!(
                w,
                "{:.1},{:.1},{},{:.2},{:.2}",
                spoofer_mu,
                noise_mu,
                seed,
                mm_of(&base)?.adverse_selection_cost,
                mm_of(&modified)?.adverse_selection_cost
            )
            .map_err(io)?;
        }
        eprintln!("cell spoofer {spoofer_mu:.1} noise {noise_mu:.1} done");
    }
    w.flush().map_err(io)
}

const USAGE: &str = "usage: sentinel-sim <run|sweep|phase-boundary> [options]
  run             one seed, printed summary: --seed N --steps N --strength S --adaptive
  sweep           three regimes, two runs per seed: --out FILE --seeds N --first-seed N --steps N --strength S --threads N
  phase-boundary  30-cell grid, two runs per seed: same options as sweep";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => parse(&args[1..], 1).and_then(|o| cmd_run(&o)),
        Some("sweep") => parse(&args[1..], 500).and_then(|o| cmd_sweep(&o)),
        Some("phase-boundary") => parse(&args[1..], 1000).and_then(|o| cmd_phase(&o)),
        _ => Err(USAGE.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
