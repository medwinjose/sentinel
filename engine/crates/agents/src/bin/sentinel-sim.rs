//! Command-line runner for the simulation.
//!
//! ```text
//! sentinel-sim run [--seed N] [--steps N] [--strength S] [--adaptive]
//!     (--adaptive: the adaptive spoofer in place of the spoofer)
//! sentinel-sim sweep --out FILE [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! sentinel-sim phase-boundary --out FILE [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! ```
//!
//! `sweep` runs every regime and `phase-boundary` every grid cell, each seed
//! twice: with the trust modifier off (s = 0, the baseline) and with
//! s = `--strength`. Both write one CSV row per seed and compute no test
//! statistic. Rows are written in seed order, so the output does not depend on
//! the number of threads.
//!
//! Units: P&L, effective spread (ES), realised spread (RS) and adverse
//! selection (AS) in ticks x lots, at a 5 s horizon for RS and AS (see
//! `sentinel_agents::mm_metrics`); inventory variance in lots squared,
//! time-weighted. `Diff_*` columns are the modified run minus the baseline.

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
        SimConfig::adaptive(o.seed, o.steps)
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
        if !a.cancel_lifetimes_us.is_empty() {
            let mut life = a.cancel_lifetimes_us.clone();
            life.sort_unstable();
            println!(
                "agent {}: cancelled orders lived {:.3} s at the median, {:.3} s at most",
                a.agent_id,
                life[(life.len() - 1) / 2] as f64 / 1e6,
                life[life.len() - 1] as f64 / 1e6
            );
        }
    }
    for (id, t) in &r.trust_scores {
        println!("trust agent {id}: {t:.4}");
    }
    for (id, m) in &r.agent_markouts {
        println!(
            "agent {id}: horizon markout {:.2} ticks x lots over {:.0} matured lots, {:.3} ticks per lot (horizon {} s)",
            m.realised_spread,
            m.matured_quantity,
            m.markout_per_lot(),
            m.horizon
        );
    }
    let d = &r.price_discovery;
    println!(
        "fundamental: final value {}, |mid - value| mean {:.2} max {:.1} ticks over {} samples, |value - initial value| mean {:.2} ticks",
        d.final_value, d.mean_abs_gap, d.max_abs_gap, d.samples, d.mean_abs_value_change
    );
    println!(
        "mid on the fundamental's grid: realised variance {:.3} ticks^2/s, largest change {:.1} ticks",
        d.mid_variance_per_second, d.max_mid_step
    );
    if let Some(mm) = &r.mm {
        let m = &mm.markout;
        println!(
            "market maker: pnl {:.2} ticks x lots, inventory {} lots, bid fills {}, ask fills {} (maker {}, taker {})",
            mm.pnl, mm.inventory, mm.bid_fills, mm.ask_fills, mm.maker_fills, mm.taker_fills
        );
        println!(
            "market maker: effective spread {:.2}, realised spread {:.2}, adverse selection {:.2} (ticks x lots, horizon {} s, {} of {} fills matured)",
            m.effective_spread, m.realised_spread, m.adverse_selection, m.horizon, m.matured_fills, m.fills
        );
        println!(
            "market maker: inventory time-weighted mean {:.3} lots, variance {:.3} lots^2, max |inventory| {} lots",
            mm.inventory_risk.mean, mm.inventory_risk.variance, mm.inventory_risk.max_abs
        );
        println!(
            "market maker: quotes {} (skipped {}, withheld at the inventory limit of {} lots {}), |quote - mid| max {:.1} median {} ticks, clamps spread {} shift {}, post-only adjustments {}",
            mm.quotes_placed,
            mm.quotes_skipped,
            mm.inventory_limit,
            mm.quotes_withheld,
            mm.max_quote_distance,
            mm.median_quote_distance,
            mm.spread_clamped,
            mm.shift_clamped,
            mm.post_only_adjusted
        );
        println!(
            "market maker: gamma {}, kappa {}, sigma^2 {} ticks^2/s, risk horizon {} s, imbalance weight {} ticks, mean effective gamma {:.4}",
            mm.gamma, mm.kappa, mm.sigma_sq, mm.risk_horizon, mm.imbalance_weight, mm.mean_effective_gamma
        );
        for (id, n) in &mm.fills_by_counterparty {
            println!("market maker fills against agent {id}: {n}");
        }
    }
    println!("final mid {:.1}", r.final_mid);
    Ok(())
}

/// Per-run columns of the sweep, in the order `values` writes them.
fn columns(prefix: &str) -> String {
    [
        "PnL",
        "ES",
        "RS",
        "AS",
        "Fills",
        "Matured",
        "Inv_Var",
        "Max_Abs_Inv",
    ]
    .iter()
    .map(|c| format!("{prefix}_{c}"))
    .collect::<Vec<_>>()
    .join(",")
}

fn values(mm: &MmSummary) -> String {
    let k = &mm.markout;
    format!(
        "{},{},{},{},{},{},{},{}",
        mm.pnl,
        k.effective_spread,
        k.realised_spread,
        k.adverse_selection,
        k.fills,
        k.matured_fills,
        mm.inventory_risk.variance,
        mm.inventory_risk.max_abs
    )
}

fn cmd_sweep(o: &Options) -> Result<(), String> {
    let mut w = open_out(o)?;
    writeln!(
        w,
        "Regime,Seed,{},{},Diff_PnL,Diff_RS,Diff_AS",
        columns("Base"),
        columns("Mod")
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
                "{},{},{},{},{},{},{}",
                regime.name,
                seed,
                values(b),
                values(m),
                m.pnl - b.pnl,
                m.markout.realised_spread - b.markout.realised_spread,
                m.markout.adverse_selection - b.markout.adverse_selection
            )
            .map_err(io)?;
        }
        eprintln!("{}: {} seeds done", regime.name, seeds.len());
    }
    w.flush().map_err(io)
}

fn cmd_phase(o: &Options) -> Result<(), String> {
    let mut w = open_out(o)?;
    writeln!(
        w,
        "spoofer_lambda0,noise_lambda0,seed,base_pnl,mod_pnl,base_rs,mod_rs,base_as,mod_as"
    )
    .map_err(io)?;
    let seeds: Vec<u64> = (o.first_seed..o.first_seed + o.seeds).collect();
    for (spoofer_mu, noise_mu) in phase_grid() {
        let cell = phase_grid_cell(spoofer_mu, noise_mu);
        let rows = par_map(&seeds, o.threads, |seed| {
            let base = run(&cell.config(seed, o.steps, 0.0));
            let modified = run(&cell.config(seed, o.steps, o.strength));
            (seed, base, modified)
        })?;
        for (seed, base, modified) in rows {
            let (b, m) = (mm_of(&base)?, mm_of(&modified)?);
            writeln!(
                w,
                "{:.1},{:.1},{},{},{},{},{},{},{}",
                spoofer_mu,
                noise_mu,
                seed,
                b.pnl,
                m.pnl,
                b.markout.realised_spread,
                m.markout.realised_spread,
                b.markout.adverse_selection,
                m.markout.adverse_selection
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
