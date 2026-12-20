//! Command-line runner for the simulation.
//!
//! ```text
//! sentinel-sim run [--seed N] [--steps N] [--strength S] [--adaptive] [--gamma X] [--no-spoofer]
//!     (--adaptive: the adaptive spoofer in place of the spoofer)
//! sentinel-sim sweep --out FILE [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! sentinel-sim phase-boundary --out FILE [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! sentinel-sim book-shape [--seed-list A,B,...] [--seeds N] [--first-seed N] [--steps N] [--strength S] [--threads N]
//! ```
//!
//! `book-shape` runs the standard configuration for each seed (the seeds of
//! `--seed-list`, or `--seeds` seeds from `--first-seed`) and prints the
//! book's depth profile and the statistics of 1 s mid changes, pooled over
//! the runs, with and without the spoofer for the depth profile.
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
    phase_grid, phase_grid_cell, regimes, run, MmSummary, SimConfig, SimResult, SHAPE_TICKS,
};
use sentinel_agents::stylised::{
    changes, excess_kurtosis, interval_sums, ols, pooled_autocorrelation, r_squared_with_square,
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
    seed_list: Option<Vec<u64>>,
    /// `run` only: replaces the market maker's γ.
    gamma: Option<f64>,
    /// `run` only: removes the spoofer.
    no_spoofer: bool,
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
        seed_list: None,
        gamma: None,
        no_spoofer: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--adaptive" {
            o.adaptive = true;
            continue;
        }
        if flag == "--no-spoofer" {
            o.no_spoofer = true;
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
            "--gamma" => {
                let g: f64 = value.parse().map_err(|e| bad(&e))?;
                if !(g.is_finite() && g > 0.0) {
                    return Err(format!("--gamma must be positive, got {value}"));
                }
                o.gamma = Some(g);
            }
            "--out" => o.out = Some(value.clone()),
            "--seed-list" => {
                let list: Result<Vec<u64>, _> = value.split(',').map(str::parse).collect();
                o.seed_list = Some(list.map_err(|e| bad(&e))?);
            }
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
    let mut base = if o.adaptive {
        SimConfig::adaptive(o.seed, o.steps)
    } else {
        SimConfig::standard(o.seed, o.steps)
    };
    if let (Some(g), Some(mm)) = (o.gamma, base.mm.as_mut()) {
        mm.gamma = g;
    }
    if o.no_spoofer {
        base.spoofer = None;
    }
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
    print_book_shape(&r);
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
        let a = &m.attribution;
        println!(
            "market maker: pnl attribution {:.2} = spread capture {:.2} - adverse selection {:.2} + revaluation {:.2} - fees {:.2} (ticks x lots, horizon {} s, {} censored at the final mid)",
            a.total.to_f64(),
            a.spread_capture.to_f64(),
            a.adverse_selection.to_f64(),
            a.inventory_revaluation.to_f64(),
            a.fees.to_f64(),
            m.horizon,
            a.censored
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

const USAGE: &str = "usage: sentinel-sim <run|sweep|phase-boundary|book-shape> [options]
  run             one seed, printed summary: --seed N --steps N --strength S --adaptive --gamma X --no-spoofer
  sweep           three regimes, two runs per seed: --out FILE --seeds N --first-seed N --steps N --strength S --threads N
  phase-boundary  30-cell grid, two runs per seed: same options as sweep
  book-shape      depth profile and 1 s mid statistics pooled over seeds: --seed-list A,B,... --seeds N --first-seed N --steps N --strength S --threads N";

/// Book shape and 1 s statistics of the mid (10 samples of V's 0.1 s grid).
fn print_book_shape(r: &SimResult) {
    let b = &r.book_shape;
    let depth: Vec<String> = b
        .bid_depth
        .iter()
        .zip(&b.ask_depth)
        .take(11)
        .map(|(x, y)| format!("{:.1}", (x + y) / 2.0))
        .collect();
    println!(
        "book: mean depth at 0..10 ticks from the best price, both sides averaged: {} lots",
        depth.join(" ")
    );
    let total: u64 = b.spread_counts.iter().sum();
    let mut seen = 0;
    let median = b
        .spread_counts
        .iter()
        .position(|&n| {
            seen += n;
            2 * seen >= total
        })
        .unwrap_or(0);
    println!(
        "book: next price level within 20 ticks in {} of {} side-samples, {:.2} ticks from the best on average; median spread {} ticks; {} one-sided samples",
        b.next_level_found, b.side_samples, b.mean_next_level_gap, median, b.one_sided_samples
    );
    let ret = changes(&b.mids, 10);
    let abs: Vec<f64> = ret.iter().map(|v| v.abs()).collect();
    let ofi = interval_sums(&b.ofi, 10);
    let r2 = ols(&ofi, &ret).map_or(f64::NAN, |(_, _, r2)| r2);
    println!(
        "mid 1 s changes: {} changes, excess kurtosis {:.2}, autocorrelation lag 1 {:.3}, of |change| lag 1 {:.3}; R^2 on order-flow imbalance {:.3}",
        ret.len(),
        excess_kurtosis(&ret),
        pooled_autocorrelation(std::slice::from_ref(&ret), 1),
        pooled_autocorrelation(std::slice::from_ref(&abs), 1),
        r2
    );
}

fn rounded(v: &[f64], scale: f64) -> String {
    v.iter()
        .map(|x| format!("{}", (x * scale).round() / scale))
        .collect::<Vec<_>>()
        .join(" ")
}

fn cmd_book_shape(o: &Options) -> Result<(), String> {
    let seeds: Vec<u64> = match &o.seed_list {
        Some(list) => list.clone(),
        None => (o.first_seed..o.first_seed + o.seeds).collect(),
    };
    if seeds.is_empty() {
        return Err("no seeds".to_string());
    }
    let cfg = |seed: u64| SimConfig::standard(seed, o.steps).with_trust_modifier(o.strength);
    let with = par_map(&seeds, o.threads, |s| run(&cfg(s)))?;
    let without = par_map(&seeds, o.threads, |s| {
        let mut c = cfg(s);
        c.spoofer = None;
        run(&c).book_shape
    })?;
    let n = seeds.len() as f64;
    let profile = |shapes: &mut dyn Iterator<Item = &sentinel_agents::sim::BookShape>| {
        let mut depth = vec![0.0; SHAPE_TICKS + 1];
        for b in shapes {
            for (k, d) in depth.iter_mut().enumerate() {
                *d += (b.bid_depth[k] + b.ask_depth[k]) / 2.0 / n;
            }
        }
        depth
    };
    let all = profile(&mut with.iter().map(|r| &r.book_shape));
    let honest = profile(&mut without.iter());
    let peak = |d: &[f64]| {
        (0..d.len())
            .max_by(|&a, &b| d[a].total_cmp(&d[b]))
            .unwrap_or(0)
    };
    println!(
        "seeds {:?} steps {} strength {} (simulation)",
        seeds, o.steps, o.strength
    );
    println!(
        "depth by ticks from the best price, both sides averaged, lots: {} (largest at {} ticks)",
        rounded(&all, 10.0),
        peak(&all)
    );
    println!(
        "same seeds without the spoofer: {} (largest at {} ticks)",
        rounded(&honest, 10.0),
        peak(&honest)
    );
    let (mut side, mut found, mut gap) = (0, 0, 0.0);
    let (mut rets, mut abs, mut pooled) = (Vec::new(), Vec::new(), Vec::new());
    let (mut positive, mut r2, mut r2_sq, mut fitted) = (0, 0.0, 0.0, 0);
    let (mut variance, mut step) = (0.0, 0.0f64);
    for r in &with {
        let b = &r.book_shape;
        side += b.side_samples;
        found += b.next_level_found;
        gap += b.mean_next_level_gap * b.next_level_found as f64;
        let ret = changes(&b.mids, 10);
        let ofi = interval_sums(&b.ofi, 10);
        if let Some((slope, _, fit)) = ols(&ofi, &ret) {
            fitted += 1;
            positive += usize::from(slope > 0.0);
            r2 += fit;
            r2_sq += r_squared_with_square(&ofi, &ret).unwrap_or(fit);
        }
        pooled.extend_from_slice(&ret);
        abs.push(ret.iter().map(|v| v.abs()).collect::<Vec<f64>>());
        rets.push(ret);
        variance += r.price_discovery.mid_variance_per_second / n;
        step = step.max(r.price_discovery.max_mid_step);
    }
    println!(
        "next price level within {} ticks of the best: in {} of {} side-samples, {:.3} ticks away on average",
        SHAPE_TICKS,
        found,
        side,
        gap / (found.max(1)) as f64
    );
    let acf = |x: &[Vec<f64>]| {
        (1..=10)
            .map(|k| pooled_autocorrelation(x, k))
            .collect::<Vec<f64>>()
    };
    println!(
        "1 s mid changes: {} pooled, excess kurtosis {:.2}",
        pooled.len(),
        excess_kurtosis(&pooled)
    );
    println!(
        "autocorrelation at lags 1..10 s: {}",
        rounded(&acf(&rets), 1000.0)
    );
    println!(
        "of |change| at lags 1..10 s: {}",
        rounded(&acf(&abs), 1000.0)
    );
    let fits = fitted.max(1) as f64;
    println!(
        "1 s mid change on 1 s order-flow imbalance: slope > 0 in {} of {} runs, mean R^2 {:.3}, with the squared imbalance {:.3}",
        positive,
        fitted,
        r2 / fits,
        r2_sq / fits
    );
    println!(
        "mid on the 0.1 s grid: mean realised variance {:.3} ticks^2/s, largest change {:.1} ticks",
        variance, step
    );
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => parse(&args[1..], 1).and_then(|o| cmd_run(&o)),
        Some("sweep") => parse(&args[1..], 500).and_then(|o| cmd_sweep(&o)),
        Some("phase-boundary") => parse(&args[1..], 1000).and_then(|o| cmd_phase(&o)),
        Some("book-shape") => parse(&args[1..], 20).and_then(|o| cmd_book_shape(&o)),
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
