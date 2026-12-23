//! Runs the ways of reading displayed depth beside each other on the same
//! seeds and writes one CSV row per run and, on request, one per order.
//!
//! ```text
//! depth-trust --out RUNS.csv [--orders ORDERS.csv] [--arms A,B,...]
//!     [--first-seed N] [--seeds N] [--steps N] [--threads N]
//!     [--prior K] [--memory TAU] [--following]
//!     [--layer-orders N] [--layer-size X] [--layer-distance D] [--spoofer-rate X]
//!     [--theta X] [--psi X] [--no-spoofer] [--signal SIGNAL.csv]
//!     [--informed-quotes X]
//! ```
//!
//! Arms: `ignore` (ψ = 0), `unweighted`, `widening` (unweighted depth, the
//! spread widened by the market-wide trust score, s = 10), `anonymous`,
//! `no-quantity`, `owner`. Each runs with and without the spoofer. The orders
//! file holds, for the first arm given that uses a score, what each of the
//! three scores said about every order displayed within 5 ticks of the best
//! price ([`sentinel_agents::depth_trust::OrderTrace`]).
//!
//! `--layer-size` and `--spoofer-rate` multiply the standard layer's size and
//! the spoofer's base arrival rate; `--layer-distance` is in ticks behind the
//! best price. `--theta` is how strongly the noise trader's crossing orders lean
//! with the imbalance, `--psi` the market maker's response to it in ticks (0 in
//! the arm `ignore` whatever it says). `--following` uses the configuration whose noise trader follows the price
//! in place of the standard one, with its spoofer unchanged. `--informed-quotes` is how many resting orders per second
//! people who observe the value place besides the noise trader's. `--no-spoofer`
//! leaves out the runs with the spoofer. The signal file holds, for every run and
//! whole second, the order imbalance and the direction of the mid's next change
//! ([`sentinel_agents::depth_signal`]). Money is in ticks × lots. Simulated; no
//! test statistic is computed here.

use sentinel_agents::depth_trust::{
    DepthTrustSetup, DepthWeights, MEMORY_SECONDS, PRIOR_SECONDS, SCORES,
};
use sentinel_agents::sim::{run, SimConfig, SimResult, DEFAULT_MARKOUT_HORIZON};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::process::ExitCode;

const ARMS: [&str; 6] = [
    "ignore",
    "unweighted",
    "widening",
    "anonymous",
    "no-quantity",
    "owner",
];

struct Options {
    out: String,
    orders: Option<String>,
    arms: Vec<String>,
    first_seed: u64,
    seeds: u64,
    steps: usize,
    threads: usize,
    prior: f64,
    memory: f64,
    layer_orders: u64,
    layer_size: f64,
    layer_distance: Option<i64>,
    spoofer_rate: f64,
    theta: Option<f64>,
    psi: Option<f64>,
    following: bool,
    no_spoofer: bool,
    signal: Option<String>,
    informed_quotes: Option<f64>,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        out: String::new(),
        orders: None,
        arms: ARMS.iter().map(|a| a.to_string()).collect(),
        first_seed: 100,
        seeds: 20,
        steps: 5000,
        threads: std::thread::available_parallelism().map_or(1, |n| n.get()),
        prior: PRIOR_SECONDS,
        memory: MEMORY_SECONDS,
        layer_orders: 1,
        layer_size: 1.0,
        layer_distance: None,
        spoofer_rate: 1.0,
        theta: None,
        psi: None,
        following: false,
        no_spoofer: false,
        signal: None,
        informed_quotes: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if flag == "--following" {
            o.following = true;
            continue;
        }
        if flag == "--no-spoofer" {
            o.no_spoofer = true;
            continue;
        }
        let v = it
            .next()
            .ok_or_else(|| format!("missing value after {flag}"))?;
        let bad = |e: &dyn std::fmt::Display| format!("invalid value for {flag}: {v} ({e})");
        match flag.as_str() {
            "--out" => o.out = v.clone(),
            "--orders" => o.orders = Some(v.clone()),
            "--signal" => o.signal = Some(v.clone()),
            "--arms" => o.arms = v.split(',').map(str::to_string).collect(),
            "--first-seed" => o.first_seed = v.parse().map_err(|e| bad(&e))?,
            "--seeds" => o.seeds = v.parse().map_err(|e| bad(&e))?,
            "--steps" => o.steps = v.parse().map_err(|e| bad(&e))?,
            "--threads" => o.threads = v.parse().map_err(|e| bad(&e))?,
            "--prior" => o.prior = v.parse().map_err(|e| bad(&e))?,
            "--memory" => o.memory = v.parse().map_err(|e| bad(&e))?,
            "--layer-orders" => o.layer_orders = v.parse().map_err(|e| bad(&e))?,
            "--layer-size" => o.layer_size = v.parse().map_err(|e| bad(&e))?,
            "--layer-distance" => o.layer_distance = Some(v.parse().map_err(|e| bad(&e))?),
            "--spoofer-rate" => o.spoofer_rate = v.parse().map_err(|e| bad(&e))?,
            "--theta" => o.theta = Some(v.parse().map_err(|e| bad(&e))?),
            "--informed-quotes" => o.informed_quotes = Some(v.parse().map_err(|e| bad(&e))?),
            "--psi" => o.psi = Some(v.parse().map_err(|e| bad(&e))?),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if o.out.is_empty() {
        return Err("--out FILE is required".to_string());
    }
    if let Some(a) = o.arms.iter().find(|a| !ARMS.contains(&a.as_str())) {
        return Err(format!("unknown arm {a}; one of {}", ARMS.join(", ")));
    }
    for (name, x) in [
        ("--prior", o.prior),
        ("--memory", o.memory),
        ("--layer-size", o.layer_size),
        ("--spoofer-rate", o.spoofer_rate),
    ] {
        if !(x.is_finite() && x > 0.0) {
            return Err(format!("{name} must be positive"));
        }
    }
    if o.layer_distance.is_some_and(|d| d < 0) {
        return Err("--layer-distance must be 0 or more".to_string());
    }
    if o.theta.is_some_and(|x| !(0.0..=1.0).contains(&x)) {
        return Err("--theta must be between 0 and 1".to_string());
    }
    if o.informed_quotes
        .is_some_and(|x| !(x.is_finite() && x >= 0.0))
    {
        return Err("--informed-quotes must be 0 or more".to_string());
    }
    if o.psi.is_some_and(|x| !(x.is_finite() && x >= 0.0)) {
        return Err("--psi must be 0 or more".to_string());
    }
    o.threads = o.threads.max(1);
    Ok(o)
}

/// The score an arm weights depth by, if any.
fn weights(arm: &str) -> Option<DepthWeights> {
    match arm {
        "anonymous" => Some(DepthWeights::Anonymous),
        "no-quantity" => Some(DepthWeights::AnonymousNoQuantity),
        "owner" => Some(DepthWeights::Owner),
        _ => None,
    }
}

fn config(o: &Options, arm: &str, seed: u64, spoofer: bool, record: bool) -> SimConfig {
    let mut cfg = if o.following {
        SimConfig::following(seed, o.steps)
    } else {
        SimConfig::standard(seed, o.steps)
    };
    match cfg.spoofer.as_mut() {
        Some(s) if spoofer => {
            let scaled = |q: u64| ((q as f64 * o.layer_size).round() as u64).max(1);
            s.layer_orders = o.layer_orders;
            s.layer_min_qty = scaled(s.layer_min_qty);
            s.layer_max_qty = scaled(s.layer_max_qty);
            s.layer_distance = o.layer_distance.unwrap_or(s.layer_distance);
            s.hawkes.mu *= o.spoofer_rate;
        }
        _ => cfg.spoofer = None,
    }
    cfg.depth_trust = weights(arm).map(|weights| DepthTrustSetup {
        weights,
        horizon: DEFAULT_MARKOUT_HORIZON,
        prior_seconds: o.prior,
        memory_seconds: o.memory,
        record,
    });
    cfg.record_signal = o.signal.is_some();
    if let (Some(noise), Some(theta)) = (cfg.noise.as_mut(), o.theta) {
        noise.imbalance_reaction = theta;
    }
    if let (Some(noise), Some(rate)) = (cfg.noise.as_mut(), o.informed_quotes) {
        noise.informed_quote_rate = rate;
    }
    if let Some(mm) = cfg.mm.as_mut() {
        mm.imbalance_weight = o.psi.unwrap_or(mm.imbalance_weight);
        match arm {
            "ignore" => mm.imbalance_weight = 0.0,
            "widening" => mm.trust_modifier_strength = 10.0,
            _ => {}
        }
    }
    cfg
}

struct Job {
    seed: u64,
    spoofer: bool,
    arm: String,
    record: bool,
}

/// Runs every job, results in the order of the jobs.
fn run_all(o: &Options, jobs: &[Job]) -> Result<Vec<SimResult>, String> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut done: Vec<(usize, SimResult)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..o.threads.min(jobs.len().max(1)))
            .map(|_| {
                scope.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(j) = jobs.get(i) else {
                            return out;
                        };
                        out.push((i, run(&config(o, &j.arm, j.seed, j.spoofer, j.record))));
                    }
                })
            })
            .collect();
        let mut all = Vec::with_capacity(jobs.len());
        for w in workers {
            all.extend(w.join().map_err(|_| "a worker thread panicked")?);
        }
        Ok::<_, String>(all)
    })?;
    done.sort_by_key(|(i, _)| *i);
    Ok(done.into_iter().map(|(_, r)| r).collect())
}

fn create(path: &str) -> Result<BufWriter<File>, String> {
    File::create(path)
        .map(BufWriter::new)
        .map_err(|e| format!("cannot create {path}: {e}"))
}

fn write_runs(path: &str, jobs: &[Job], results: &[SimResult]) -> Result<(), String> {
    let io = |e: std::io::Error| format!("write failed: {e}");
    let mut w = create(path)?;
    writeln!(
        w,
        "seed,spoofer,arm,adverse_selection,effective_spread,realised_spread,pnl,fills,matured_fills,inventory_variance,max_abs_inventory,mean_abs_mid_value_gap,events"
    )
    .map_err(io)?;
    for (j, r) in jobs.iter().zip(results) {
        let mm = r.mm.as_ref().ok_or("configuration has no market maker")?;
        let k = &mm.markout;
        writeln!(
            w,
            "{},{},{},{},{},{},{},{},{},{},{},{},{}",
            j.seed,
            u8::from(j.spoofer),
            j.arm,
            k.adverse_selection,
            k.effective_spread,
            k.realised_spread,
            mm.pnl,
            k.fills,
            k.matured_fills,
            mm.inventory_risk.variance,
            mm.inventory_risk.max_abs,
            r.price_discovery.mean_abs_gap,
            r.stats.events
        )
        .map_err(io)?;
    }
    w.flush().map_err(io)
}

fn write_orders(path: &str, jobs: &[Job], results: &[SimResult]) -> Result<(), String> {
    let io = |e: std::io::Error| format!("write failed: {e}");
    let mut w = create(path)?;
    let per_score = |prefix: &str| {
        ["anonymous", "no_quantity", "owner"]
            .map(|s| format!("{prefix}_{s}"))
            .join(",")
    };
    writeln!(
        w,
        "seed,spoofer,owner,quantity,distance,placed_us,first_us,samples,quantity_sum,{},{},{}",
        per_score("first"),
        per_score("mean"),
        per_score("weighted")
    )
    .map_err(io)?;
    let list = |x: [f64; SCORES]| x.map(|v| format!("{v}")).join(",");
    for (j, r) in jobs.iter().zip(results).filter(|(j, _)| j.record) {
        for t in &r.order_traces {
            let n = t.samples as f64;
            writeln!(
                w,
                "{},{},{},{},{},{},{},{},{},{},{},{}",
                j.seed,
                u8::from(j.spoofer),
                t.owner,
                t.quantity,
                t.distance,
                t.placed_us,
                t.first_us,
                t.samples,
                t.quantity_sum,
                list(t.first_weight),
                list(t.weight_sum.map(|s| s / n)),
                list(t.weighted_quantity_sum)
            )
            .map_err(io)?;
        }
    }
    w.flush().map_err(io)
}

fn write_signal(path: &str, jobs: &[Job], results: &[SimResult]) -> Result<(), String> {
    let io = |e: std::io::Error| format!("write failed: {e}");
    let mut w = create(path)?;
    writeln!(
        w,
        "seed,spoofer,arm,second,mid,value,touch,touch_others,near_others,next_move"
    )
    .map_err(io)?;
    // An imbalance that a one-sided book does not have is left empty.
    let cell = |x: Option<f64>| x.map_or(String::new(), |v| v.to_string());
    for (j, r) in jobs.iter().zip(results) {
        for s in &r.depth_signal {
            writeln!(
                w,
                "{},{},{},{},{},{},{},{},{},{}",
                j.seed,
                u8::from(j.spoofer),
                j.arm,
                s.second,
                s.mid,
                s.value,
                cell(s.touch),
                cell(s.touch_others),
                cell(s.near_others),
                s.next_move
            )
            .map_err(io)?;
        }
    }
    w.flush().map_err(io)
}

fn main_with(args: &[String]) -> Result<(), String> {
    let o = parse(args)?;
    let recorded = o.arms.iter().find(|a| weights(a).is_some());
    if o.orders.is_some() && recorded.is_none() {
        return Err("--orders needs an arm that uses a score".to_string());
    }
    let mut jobs = Vec::new();
    for seed in o.first_seed..o.first_seed + o.seeds {
        for spoofer in [true, false] {
            if spoofer && o.no_spoofer {
                continue;
            }
            for arm in &o.arms {
                jobs.push(Job {
                    seed,
                    spoofer,
                    arm: arm.clone(),
                    record: o.orders.is_some() && recorded == Some(arm),
                });
            }
        }
    }
    let results = run_all(&o, &jobs)?;
    write_runs(&o.out, &jobs, &results)?;
    if let Some(path) = &o.orders {
        write_orders(path, &jobs, &results)?;
    }
    if let Some(path) = &o.signal {
        write_signal(path, &jobs, &results)?;
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match main_with(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spoofer(options: &str) -> Result<sentinel_agents::sim::SpooferSetup, String> {
        let args = format!("--out runs.csv {options}");
        let args: Vec<String> = args.split_whitespace().map(String::from).collect();
        let o = parse(&args)?;
        let cfg = config(&o, "anonymous", 1, true, false);
        cfg.spoofer.ok_or_else(|| "no spoofer".to_string())
    }

    #[test]
    fn the_options_change_the_spoofer_and_nothing_else_of_it() {
        let standard = spoofer("").unwrap();
        assert_eq!(Some(standard), SimConfig::standard(1, 5_000).spoofer);
        let mut want = standard;
        want.layer_min_qty = standard.layer_min_qty / 5;
        want.layer_max_qty = standard.layer_max_qty / 5;
        assert_eq!(spoofer("--layer-size 0.2").unwrap(), want);
        want = standard;
        want.layer_distance = 0;
        assert_eq!(spoofer("--layer-distance 0").unwrap(), want);
        want = standard;
        want.hawkes.mu = standard.hawkes.mu * 4.0;
        assert_eq!(spoofer("--spoofer-rate 4").unwrap(), want);
        want = standard;
        want.layer_orders = 25;
        assert_eq!(spoofer("--layer-orders 25").unwrap(), want);
        // An order never shrinks to nothing.
        assert_eq!(spoofer("--layer-size 0.000001").unwrap().layer_min_qty, 1);
        for bad in ["--layer-size 0", "--spoofer-rate -1", "--layer-distance -1"] {
            assert!(spoofer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn theta_and_psi_reach_the_noise_trader_and_the_market_maker() {
        let cfg = |arm: &str, options: &str| {
            let args = format!("--out runs.csv {options}");
            let args: Vec<String> = args.split_whitespace().map(String::from).collect();
            parse(&args).map(|o| config(&o, arm, 1, true, false))
        };
        let read = |c: SimConfig| {
            let theta = c.noise.unwrap().imbalance_reaction;
            (theta, c.mm.unwrap().imbalance_weight)
        };
        assert_eq!(read(cfg("anonymous", "").unwrap()), (0.5, 2.0));
        assert_eq!(read(cfg("anonymous", "--theta 0.25").unwrap()), (0.25, 2.0));
        assert_eq!(read(cfg("unweighted", "--psi 4").unwrap()), (0.5, 4.0));
        assert_eq!(read(cfg("ignore", "--psi 4").unwrap()), (0.5, 0.0));
        for bad in ["--theta 1.5", "--theta NaN", "--psi -1", "--psi inf"] {
            assert!(cfg("anonymous", bad).is_err(), "{bad}");
        }
    }
}
