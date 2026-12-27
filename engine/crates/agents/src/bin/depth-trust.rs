//! Runs the ways of reading displayed depth beside each other on the same
//! seeds and writes one CSV row per run and, on request, one per order.
//!
//! ```text
//! depth-trust --out RUNS.csv [--orders ORDERS.csv] [--arms A,B,...]
//!     [--first-seed N] [--seeds N] [--steps N] [--threads N]
//!     [--prior K] [--memory TAU] [--following]
//!     [--layer-orders N] [--layer-size X] [--layer-distance D] [--spoofer-rate X]
//!     [--theta X] [--psi X] [--no-spoofer] [--signal SIGNAL.csv]
//!     [--informed-quotes X] [--informed-lifetime S] [--layer-seconds S]
//!     [--informed-edge N] [--informed-rate X] [--noise-rate X] [--lifetime S]
//!     [--touch-join Q] [--follow-rate X] [--seconds S] [--only-spoofer]
//!     [--adaptive profit|displacement|maker-loss] [--discount X] [--explore X] [--learn X]
//!     [--settings SETTINGS.txt] [--tables TABLES.csv]
//!     [--competitor TICKS] [--extra-width X] [--width-step ETA] [--width-fade PHI]
//!     [--width-open K] [--width-limit W] [--lean-memory S] [--lean-prior X] [--table-memory S]
//!     [--pause WORK,IDLE] [--take-size X]
//! depth-trust --train RUNS --settings SETTINGS.txt --out TABLES.csv ...
//! ```
//!
//! Arms: `ignore` (ψ = 0), `unweighted`, `widening` (unweighted depth, the
//! spread widened by the market-wide trust score, s = 10), `anonymous`,
//! `no-quantity`, `owner`; and, only when named, the market maker that learns
//! from trades ([`sentinel_agents::costly_evidence`]) or one part of it:
//! `evidence` (all three parts), `loss-width` and `spread-table` (each with
//! unweighted depth), `depth-lean`. Each runs with and without the spoofer. The orders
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
//!
//! `--layer-seconds` is the longest time a layer rests; `--informed-edge` the
//! informed trader's; `--informed-rate` and `--noise-rate` multiply the base
//! arrival rates of the informed and the noise trader, `--lifetime` is the
//! mean lifetime of the noise trader's orders and `--informed-lifetime` that of
//! the informed resting orders. `--seconds` runs for a time instead of a
//! number of events, `--only-spoofer` leaves out the runs without the spoofer.
//!
//! `--adaptive` puts the learning spoofer in the scripted one's place, with
//! the reward named and layers as the layer options say (`--layer-size` of 500
//! lots); `--discount`, `--explore` and `--learn` are its discount factor, its
//! share of random actions and its learning rate.
//!
//! `--competitor` adds a second market maker with 50 lots at that half-spread;
//! `--extra-width` widens every quote by so many ticks in any arm. The width
//! that follows the losses rises by ETA per tick lost, falls by PHI ticks a
//! second, allows K open fills a side and does not quote a side wider than W. `--pause` lets the scripted spoofer
//! work and rest for so many seconds in turn, `--take-size` multiplies the
//! orders with which either spoofer trades.
//!
//! `--settings` runs several settings at once. Each line of the file is a name
//! and options that are added to those of the command line; the rows then start
//! with the name and end with the distance of the market maker's quotes from
//! the value, the spoofer's profit, and what the market maker and others made
//! with their positions at the value. `--train` trains the learning spoofer
//! against every arm of every setting on RUNS seeds and writes the tables;
//! `--tables` gives them back to the settings and arms of the same names.

use sentinel_agents::adaptive_spoofer::{QTable, Reward};
use sentinel_agents::adaptive_training::{read_line, to_text, train};
use sentinel_agents::costly_evidence::{DepthLeanSetup, LossWidthSetup, SpreadTableSetup};
use sentinel_agents::depth_trust::{
    DepthTrustSetup, DepthWeights, MEMORY_SECONDS, PRIOR_SECONDS, SCORES,
};
use sentinel_agents::sim::{
    run, MmSetup, SimConfig, SimResult, ADAPTIVE_ID, COMPETITOR_ID, DEFAULT_ADAPTIVE,
    DEFAULT_COMPETITOR, DEFAULT_MARKOUT_HORIZON, EVIDENCE_HORIZON, MM_ID, NOISE_ID, SPOOFER_ID,
};
use std::collections::HashMap;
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

/// Arms that run only when named.
const LEARNING_ARMS: [&str; 4] = ["evidence", "loss-width", "depth-lean", "spread-table"];

#[derive(Clone)]
struct Options {
    name: String,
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
    informed_lifetime: f64,
    layer_seconds: Option<f64>,
    informed_edge: Option<i64>,
    informed_rate: f64,
    noise_rate: f64,
    lifetime: Option<f64>,
    touch_join: f64,
    follow_rate: f64,
    seconds: Option<f64>,
    only_spoofer: bool,
    adaptive: Option<Reward>,
    discount: f64,
    explore: f64,
    learn: f64,
    settings: Option<String>,
    tables: Option<String>,
    train: Option<u64>,
    competitor: Option<f64>,
    extra_width: f64,
    width_step: f64,
    width_fade: f64,
    width_open: usize,
    width_limit: f64,
    lean_memory: f64,
    lean_prior: f64,
    table_memory: f64,
    pause: Option<(f64, f64)>,
    take_size: f64,
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        name: String::new(),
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
        informed_lifetime: 0.0,
        layer_seconds: None,
        informed_edge: None,
        informed_rate: 1.0,
        noise_rate: 1.0,
        lifetime: None,
        touch_join: 0.0,
        follow_rate: 0.0,
        seconds: None,
        only_spoofer: false,
        adaptive: None,
        discount: DEFAULT_ADAPTIVE.discount_factor,
        explore: DEFAULT_ADAPTIVE.epsilon,
        learn: DEFAULT_ADAPTIVE.learning_rate,
        settings: None,
        tables: None,
        train: None,
        competitor: None,
        extra_width: 0.0,
        width_step: 0.3,
        width_fade: 0.02,
        width_open: 10,
        width_limit: 10.0,
        lean_memory: 60.0,
        lean_prior: 100.0,
        table_memory: 300.0,
        pause: None,
        take_size: 1.0,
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
        if flag == "--only-spoofer" {
            o.only_spoofer = true;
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
            "--informed-lifetime" => o.informed_lifetime = v.parse().map_err(|e| bad(&e))?,
            "--layer-seconds" => o.layer_seconds = Some(v.parse().map_err(|e| bad(&e))?),
            "--informed-edge" => o.informed_edge = Some(v.parse().map_err(|e| bad(&e))?),
            "--informed-rate" => o.informed_rate = v.parse().map_err(|e| bad(&e))?,
            "--noise-rate" => o.noise_rate = v.parse().map_err(|e| bad(&e))?,
            "--lifetime" => o.lifetime = Some(v.parse().map_err(|e| bad(&e))?),
            "--touch-join" => o.touch_join = v.parse().map_err(|e| bad(&e))?,
            "--follow-rate" => o.follow_rate = v.parse().map_err(|e| bad(&e))?,
            "--seconds" => o.seconds = Some(v.parse().map_err(|e| bad(&e))?),
            "--adaptive" => {
                o.adaptive = Some(match v.as_str() {
                    "profit" => Reward::Profit,
                    "displacement" => Reward::Displacement,
                    "maker-loss" => Reward::MakerLoss,
                    _ => return Err(bad(&"profit, displacement or maker-loss")),
                })
            }
            "--discount" => o.discount = v.parse().map_err(|e| bad(&e))?,
            "--explore" => o.explore = v.parse().map_err(|e| bad(&e))?,
            "--learn" => o.learn = v.parse().map_err(|e| bad(&e))?,
            "--settings" => o.settings = Some(v.clone()),
            "--tables" => o.tables = Some(v.clone()),
            "--train" => o.train = Some(v.parse().map_err(|e| bad(&e))?),
            "--competitor" => o.competitor = Some(v.parse().map_err(|e| bad(&e))?),
            "--extra-width" => o.extra_width = v.parse().map_err(|e| bad(&e))?,
            "--width-step" => o.width_step = v.parse().map_err(|e| bad(&e))?,
            "--width-fade" => o.width_fade = v.parse().map_err(|e| bad(&e))?,
            "--width-open" => o.width_open = v.parse().map_err(|e| bad(&e))?,
            "--width-limit" => o.width_limit = v.parse().map_err(|e| bad(&e))?,
            "--lean-memory" => o.lean_memory = v.parse().map_err(|e| bad(&e))?,
            "--lean-prior" => o.lean_prior = v.parse().map_err(|e| bad(&e))?,
            "--table-memory" => o.table_memory = v.parse().map_err(|e| bad(&e))?,
            "--take-size" => o.take_size = v.parse().map_err(|e| bad(&e))?,
            "--pause" => {
                let (work, idle) = v.split_once(',').ok_or_else(|| bad(&"WORK,IDLE"))?;
                let work: f64 = work.parse().map_err(|e| bad(&e))?;
                let idle: f64 = idle.parse().map_err(|e| bad(&e))?;
                if !(work.is_finite() && work > 0.0 && idle.is_finite() && idle >= 0.0) {
                    return Err(bad(&"seconds"));
                }
                o.pause = Some((work, idle));
            }
            "--psi" => o.psi = Some(v.parse().map_err(|e| bad(&e))?),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if o.out.is_empty() {
        return Err("--out FILE is required".to_string());
    }
    let known = |a: &str| ARMS.contains(&a) || LEARNING_ARMS.contains(&a);
    if let Some(a) = o.arms.iter().find(|a| !known(a)) {
        return Err(format!(
            "unknown arm {a}; one of {}, {}",
            ARMS.join(", "),
            LEARNING_ARMS.join(", ")
        ));
    }
    for (name, x) in [
        ("--prior", o.prior),
        ("--memory", o.memory),
        ("--layer-size", o.layer_size),
        ("--spoofer-rate", o.spoofer_rate),
        ("--informed-rate", o.informed_rate),
        ("--noise-rate", o.noise_rate),
        ("--lifetime", o.lifetime.unwrap_or(1.0)),
        ("--layer-seconds", o.layer_seconds.unwrap_or(1.0)),
        ("--seconds", o.seconds.unwrap_or(1.0)),
        ("--width-step", o.width_step),
        ("--lean-memory", o.lean_memory),
        ("--lean-prior", o.lean_prior),
        ("--table-memory", o.table_memory),
        ("--take-size", o.take_size),
        ("--competitor", o.competitor.unwrap_or(1.0)),
    ] {
        if !(x.is_finite() && x > 0.0) {
            return Err(format!("{name} must be positive"));
        }
    }
    if o.layer_distance.is_some_and(|d| d < 0) {
        return Err("--layer-distance must be 0 or more".to_string());
    }
    for (name, x) in [
        ("--touch-join", o.touch_join),
        ("--discount", o.discount),
        ("--explore", o.explore),
        ("--learn", o.learn),
    ] {
        if !(0.0..=1.0).contains(&x) {
            return Err(format!("{name} must be between 0 and 1"));
        }
    }
    for (name, x) in [
        ("--informed-lifetime", o.informed_lifetime),
        ("--follow-rate", o.follow_rate),
        ("--extra-width", o.extra_width),
        ("--width-fade", o.width_fade),
        ("--width-limit", o.width_limit),
    ] {
        if !(x.is_finite() && x >= 0.0) {
            return Err(format!("{name} must be 0 or more"));
        }
    }
    if o.informed_edge.is_some_and(|x| x < 0) {
        return Err("--informed-edge must be 0 or more".to_string());
    }
    if o.no_spoofer && o.only_spoofer {
        return Err("--no-spoofer and --only-spoofer leave nothing to run".to_string());
    }
    if o.train.is_some() && o.adaptive.is_none() && o.settings.is_none() {
        return Err("--train needs --adaptive".to_string());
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
    let scaled = |q: u64| ((q as f64 * o.layer_size).round() as u64).max(1);
    let taken = |q: u64| ((q as f64 * o.take_size).round() as u64).max(1);
    match cfg.spoofer.as_mut() {
        Some(_) if spoofer && o.adaptive.is_some() => {
            cfg.spoofer = None;
            let mut a = DEFAULT_ADAPTIVE;
            a.reward = o.adaptive.unwrap_or(a.reward);
            a.layer_orders = o.layer_orders;
            a.layer_qty = scaled(a.layer_qty);
            a.take_qty = taken(a.take_qty);
            a.layer_distance = o.layer_distance.unwrap_or(a.layer_distance);
            a.hawkes.mu *= o.spoofer_rate;
            a.discount_factor = o.discount;
            a.epsilon = o.explore;
            a.learning_rate = o.learn;
            cfg.adaptive = Some(a);
        }
        Some(s) if spoofer => {
            s.layer_orders = o.layer_orders;
            s.layer_min_qty = scaled(s.layer_min_qty);
            s.layer_max_qty = scaled(s.layer_max_qty);
            s.trade_min_qty = taken(s.trade_min_qty);
            s.trade_max_qty = taken(s.trade_max_qty);
            s.pause = o.pause;
            s.layer_distance = o.layer_distance.unwrap_or(s.layer_distance);
            s.hawkes.mu *= o.spoofer_rate;
            s.max_layer_seconds = o.layer_seconds.unwrap_or(s.max_layer_seconds);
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
    if let Some(noise) = cfg.noise.as_mut() {
        noise.hawkes.mu *= o.noise_rate;
        noise.mean_lifetime = o.lifetime.unwrap_or(noise.mean_lifetime);
        noise.informed_quote_lifetime = o.informed_lifetime;
        if o.touch_join > 0.0 {
            noise.touch_join = o.touch_join;
        }
        if o.follow_rate > 0.0 {
            noise.follow_rate = o.follow_rate;
            noise.follow_fraction = 0.5;
        }
    }
    if let Some(informed) = cfg.informed.as_mut() {
        informed.hawkes.mu *= o.informed_rate;
        informed.edge = o.informed_edge.unwrap_or(informed.edge);
    }
    if let Some(mm) = cfg.mm.as_mut() {
        mm.imbalance_weight = o.psi.unwrap_or(mm.imbalance_weight);
        match arm {
            "ignore" => mm.imbalance_weight = 0.0,
            "widening" => mm.trust_modifier_strength = 10.0,
            _ => {}
        }
        let refreshes = |seconds: f64| seconds / mm.refresh_interval;
        let evidence = arm == "evidence";
        mm.extra_width = o.extra_width;
        mm.loss_width = (evidence || arm == "loss-width").then_some(LossWidthSetup {
            step: o.width_step,
            target: 0.0,
            fade: o.width_fade * mm.refresh_interval,
            max_open: o.width_open,
            widest: o.width_limit,
            horizon: EVIDENCE_HORIZON,
        });
        mm.depth_lean = (evidence || arm == "depth-lean").then_some(DepthLeanSetup {
            memory: refreshes(o.lean_memory),
            prior: o.lean_prior,
            limit: 4.0,
            horizon: EVIDENCE_HORIZON,
        });
        mm.spread_table = (evidence || arm == "spread-table").then_some(SpreadTableSetup {
            memory: refreshes(o.table_memory),
            least: 5.0,
            horizon: EVIDENCE_HORIZON,
        });
    }
    cfg.competitor = o.competitor.map(|ticks| MmSetup {
        extra_width: ticks - 1.0,
        ..DEFAULT_COMPETITOR
    });
    match o.seconds {
        Some(seconds) => cfg.lasting(seconds),
        None => cfg,
    }
}

struct Job {
    /// Its setting's place among the settings.
    setting: usize,
    seed: u64,
    spoofer: bool,
    arm: String,
    record: bool,
}

/// What `work` makes of every job, on `threads` threads, in the order of the jobs.
fn in_parallel<J: Sync, T: Send>(
    threads: usize,
    jobs: &[J],
    work: impl Fn(&J) -> T + Sync,
) -> Result<Vec<T>, String> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut done: Vec<(usize, T)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.min(jobs.len().max(1)))
            .map(|_| {
                scope.spawn(|| {
                    let mut out = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(j) = jobs.get(i) else {
                            return out;
                        };
                        out.push((i, work(j)));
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

const RUN_COLUMNS: &str = "seed,spoofer,arm,adverse_selection,effective_spread,realised_spread,pnl,fills,matured_fills,inventory_variance,max_abs_inventory,mean_abs_mid_value_gap,events";

fn run_row(j: &Job, r: &SimResult) -> Result<String, String> {
    let mm = r.mm.as_ref().ok_or("configuration has no market maker")?;
    let k = &mm.markout;
    Ok(format!(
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
    ))
}

fn write_lines(
    path: &str,
    header: &str,
    rows: impl IntoIterator<Item = Result<String, String>>,
) -> Result<(), String> {
    let io = |e: std::io::Error| format!("write failed: {e}");
    let mut w = create(path)?;
    writeln!(w, "{header}").map_err(io)?;
    for row in rows {
        writeln!(w, "{}", row?).map_err(io)?;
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

/// The settings of a file: on each line a name and options added to `args`.
/// Empty lines and lines that start with # are skipped.
fn settings(args: &[String], text: &str) -> Result<Vec<Options>, String> {
    let mut out: Vec<Options> = Vec::new();
    for line in text.lines() {
        let mut words = line.split_whitespace().map(str::to_string);
        let Some(name) = words.next().filter(|n| !n.starts_with('#')) else {
            continue;
        };
        if name.contains(',') || out.iter().any(|o| o.name == name) {
            return Err(format!("the name {name} is used twice or has a comma"));
        }
        let all: Vec<String> = args.iter().cloned().chain(words).collect();
        let mut o = parse(&all).map_err(|e| format!("{name}: {e}"))?;
        o.name = name;
        out.push(o);
    }
    if out.is_empty() {
        return Err("no settings in the file".to_string());
    }
    Ok(out)
}

/// The runs of one setting.
fn jobs(o: &Options, setting: usize) -> Vec<Job> {
    let recorded = o.arms.iter().find(|a| weights(a).is_some());
    let mut jobs = Vec::new();
    for seed in o.first_seed..o.first_seed + o.seeds {
        for spoofer in [true, false] {
            if (spoofer && o.no_spoofer) || (!spoofer && o.only_spoofer) {
                continue;
            }
            for arm in &o.arms {
                jobs.push(Job {
                    setting,
                    seed,
                    spoofer,
                    arm: arm.clone(),
                    record: o.orders.is_some() && recorded == Some(arm),
                });
            }
        }
    }
    jobs
}

type Tables = HashMap<(String, String), QTable>;

const TABLE_COLUMNS: &str =
    "setting,arm,state,layer_bid,layer_ask,sell_at_bid,buy_at_ask,cancel_layers,hold";

/// Reads lines of setting, arm and a line of a table ([`to_text`]).
fn read_tables(text: &str) -> Result<Tables, String> {
    let mut tables = Tables::new();
    let mut lines = text.lines();
    if lines.next() != Some(TABLE_COLUMNS) {
        return Err("not a file of tables".to_string());
    }
    for line in lines {
        let mut parts = line.splitn(3, ',');
        let (Some(setting), Some(arm), Some(rest)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(format!("not a line of a table: {line}"));
        };
        let key = (setting.to_string(), arm.to_string());
        read_line(tables.entry(key).or_default(), rest)?;
    }
    Ok(tables)
}

fn read(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))
}

/// Trains the learning spoofer against every arm of every setting.
fn train_all(all: &[Options], runs: u64) -> Result<Vec<String>, String> {
    if let Some(o) = all.iter().find(|o| o.adaptive.is_none()) {
        return Err(format!("{}: --train needs --adaptive", o.name));
    }
    let cells: Vec<(&Options, &String)> = all
        .iter()
        .flat_map(|o| o.arms.iter().map(move |a| (o, a)))
        .collect();
    let threads = all.first().map_or(1, |o| o.threads);
    let tables = in_parallel(threads, &cells, |(o, arm)| {
        let table = train(|s| config(o, arm, s, true, false), o.first_seed, runs);
        to_text(&table)
    })?;
    let mut rows = Vec::new();
    for ((o, arm), text) in cells.iter().zip(&tables) {
        rows.extend(text.lines().map(|l| format!("{},{arm},{l}", o.name)));
    }
    Ok(rows)
}

fn run_settings(all: &[Options], tables: &Tables, path: &str) -> Result<(), String> {
    let jobs: Vec<Job> = all
        .iter()
        .enumerate()
        .flat_map(|(i, o)| jobs(o, i))
        .collect();
    let threads = all.first().map_or(1, |o| o.threads);
    let rows = in_parallel(threads, &jobs, |j| {
        let o = &all[j.setting];
        let mut cfg = config(o, &j.arm, j.seed, j.spoofer, false);
        if cfg.adaptive.is_some() {
            cfg.adaptive_q_table = tables.get(&(o.name.clone(), j.arm.clone())).cloned();
        }
        let r = run(&cfg);
        let spoofer = r
            .stats
            .agents
            .iter()
            .find(|a| [SPOOFER_ID, ADAPTIVE_ID].contains(&a.agent_id));
        let value = r.price_discovery.final_value as f64;
        let at_value = |id| r.stats.agent(id).map_or(0.0, |a| a.pnl(value));
        let widened = r.mm.as_ref().and_then(|mm| mm.loss_width);
        let judged = widened.map_or([0.0; 2], |w| w.sides.map(|s| s.loss));
        Ok(format!(
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            o.name,
            run_row(j, &r)?,
            r.mm.as_ref().map_or(0.0, |mm| mm.mean_quote_displacement),
            spoofer.map_or(0.0, |a| a.pnl(r.final_mid)),
            spoofer.map_or(0.0, |a| a.pnl(r.price_discovery.final_value as f64)),
            spoofer.map_or(0, |a| a.position),
            at_value(MM_ID),
            r.mm.as_ref().map_or(0.0, |mm| mm.fills_at_value),
            r.mm.as_ref().map_or(0.0, |mm| mm.mean_width),
            widened.map_or(0.0, |w| w
                .sides
                .map(|s| s.largest_width)
                .iter()
                .fold(0.0, |a, b| b.max(a))),
            judged[0].max(judged[1]),
            widened.map_or(0.0, |w| (w.allowed[0] - judged[0])
                .min(w.allowed[1] - judged[1])),
            widened.map_or(0.0, |w| w.largest_move),
            at_value(NOISE_ID),
            r.stats.agent(NOISE_ID).map_or(0, |a| a.filled_quantity),
            at_value(COMPETITOR_ID),
            r.stats
                .agent(COMPETITOR_ID)
                .map_or(0, |a| a.filled_quantity)
        ))
    })?;
    let header = format!(
        "setting,{RUN_COLUMNS},quote_displacement,spoofer_pnl,spoofer_pnl_at_value,spoofer_position,pnl_at_value,fills_at_value,width,largest_width,judged_loss,loss_allowance_left,largest_move,noise_pnl_at_value,noise_lots,competitor_pnl_at_value,competitor_lots"
    );
    write_lines(path, &header, rows)
}

fn main_with(args: &[String]) -> Result<(), String> {
    let o = parse(args)?;
    if o.settings.is_some() || o.train.is_some() {
        if o.orders.is_some() || o.signal.is_some() {
            return Err("--orders and --signal are for one setting".to_string());
        }
        let all = match &o.settings {
            Some(path) => settings(args, &read(path)?)?,
            None => vec![o.clone()],
        };
        if let Some(runs) = o.train {
            let rows = train_all(&all, runs)?;
            return write_lines(&o.out, TABLE_COLUMNS, rows.into_iter().map(Ok));
        }
        let tables = match &o.tables {
            Some(path) => read_tables(&read(path)?)?,
            None => Tables::new(),
        };
        return run_settings(&all, &tables, &o.out);
    }
    if o.tables.is_some() {
        return Err("--tables needs --settings".to_string());
    }
    if o.orders.is_some() && !o.arms.iter().any(|a| weights(a).is_some()) {
        return Err("--orders needs an arm that uses a score".to_string());
    }
    let jobs = jobs(&o, 0);
    let results = in_parallel(o.threads, &jobs, |j| {
        run(&config(&o, &j.arm, j.seed, j.spoofer, j.record))
    })?;
    let rows = jobs.iter().zip(&results).map(|(j, r)| run_row(j, r));
    write_lines(&o.out, RUN_COLUMNS, rows)?;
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

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    fn cfg(options: &str) -> Result<SimConfig, String> {
        parse(&words(&format!("--out x {options}")))
            .map(|o| config(&o, "anonymous", 1, true, false))
    }

    #[test]
    fn the_market_options_change_what_they_name() {
        let standard = cfg("").unwrap();
        let mut want = standard.clone();
        let noise = want.noise.as_mut().unwrap();
        noise.hawkes.mu *= 2.0;
        noise.mean_lifetime = 2.5;
        noise.touch_join = 0.25;
        noise.follow_rate = 10.0;
        noise.follow_fraction = 0.5;
        noise.informed_quote_rate = 7.18;
        noise.informed_quote_lifetime = 1.0;
        let informed = want.informed.as_mut().unwrap();
        informed.hawkes.mu *= 0.5;
        informed.edge = 4;
        want.spoofer.as_mut().unwrap().max_layer_seconds = 5.0;
        let got = cfg(
            "--noise-rate 2 --lifetime 2.5 --touch-join 0.25 --follow-rate 10 \
             --informed-quotes 7.18 --informed-lifetime 1 --informed-rate 0.5 --informed-edge 4 \
             --layer-seconds 5",
        );
        assert_eq!(got.unwrap(), want);
        assert_eq!(cfg("--seconds 300").unwrap(), standard.lasting(300.0));
        for bad in [
            "--noise-rate 0",
            "--lifetime 0",
            "--touch-join 2",
            "--follow-rate -1",
            "--informed-lifetime -1",
            "--informed-edge -1",
            "--layer-seconds 0",
            "--seconds 0",
            "--explore 2",
            "--adaptive fame",
            "--only-spoofer --no-spoofer",
            "--train 5",
        ] {
            assert!(cfg(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_learner_takes_the_place_of_the_spoofer() {
        let got = cfg(
            "--adaptive displacement --layer-orders 25 --layer-distance 0 --layer-size 2 \
             --spoofer-rate 0.5 --discount 0.99 --explore 0 --learn 0",
        )
        .unwrap();
        assert!(got.spoofer.is_none());
        let mut want = DEFAULT_ADAPTIVE;
        want.reward = Reward::Displacement;
        want.layer_orders = 25;
        want.layer_distance = 0;
        want.layer_qty = 1000;
        want.hawkes.mu = 2.5;
        want.discount_factor = 0.99;
        want.epsilon = 0.0;
        want.learning_rate = 0.0;
        assert_eq!(got.adaptive, Some(want));
        assert_eq!(
            cfg("--adaptive profit").unwrap().adaptive,
            Some(DEFAULT_ADAPTIVE)
        );
        // Without the spoofer the learner is not there either.
        let o = parse(&words("--out x --adaptive profit")).unwrap();
        let none = config(&o, "ignore", 1, false, false);
        assert!(none.adaptive.is_none() && none.spoofer.is_none());
    }

    #[test]
    fn a_line_of_settings_adds_to_the_command_line() {
        let args = words("--out x --seeds 7 --psi 1");
        let text = "# a comment\n\na --psi 4\nb --arms owner --first-seed 3\n";
        let got = settings(&args, text).unwrap();
        let seen: Vec<_> = got
            .iter()
            .map(|o| (o.name.as_str(), o.seeds, o.first_seed, o.psi, o.arms.len()))
            .collect();
        assert_eq!(
            seen,
            [("a", 7, 100, Some(4.0), 6), ("b", 7, 3, Some(1.0), 1)]
        );
        for bad in ["", "a\na", "a,b", "a --psi", "a --nothing 1"] {
            assert!(settings(&args, bad).is_err(), "{bad}");
        }
        let all = jobs(&got[1], 1);
        assert_eq!(all.len(), 14);
        assert!(all.iter().all(|j| j.setting == 1 && j.arm == "owner"));
        let only = parse(&words("--out x --only-spoofer --seeds 2 --arms ignore")).unwrap();
        assert!(jobs(&only, 0).iter().all(|j| j.spoofer) && jobs(&only, 0).len() == 2);
    }

    /// Tables written by training come back to the setting and arm they were
    /// trained for.
    #[test]
    fn tables_come_back_to_their_setting_and_arm() {
        let args =
            words("--out x --adaptive profit --seconds 60 --threads 2 --arms ignore,anonymous");
        let all = settings(&args, "one\ntwo --layer-orders 25").unwrap();
        let rows = train_all(&all, 2).unwrap();
        let text = format!("{TABLE_COLUMNS}\n{}\n", rows.join("\n"));
        let tables = read_tables(&text).unwrap();
        assert_eq!(tables.len(), 4);
        for o in &all {
            for arm in &o.arms {
                let want = train(|s| config(o, arm, s, true, false), 100, 2);
                assert_eq!(tables[&(o.name.clone(), arm.clone())], want);
            }
        }
        for bad in ["", "setting\n", &format!("{TABLE_COLUMNS}\na,b\n")] {
            assert!(read_tables(bad).is_err(), "{bad}");
        }
        let scripted = settings(&words("--out x"), "one").unwrap();
        assert!(train_all(&scripted, 1).is_err());
    }

    /// The file of a run holds, under each name, what the run itself gives when
    /// the learner starts from its table.
    #[test]
    fn a_row_holds_the_run_with_its_table() {
        let args = words(
            "--out x --adaptive profit --seconds 60 --threads 1 --arms anonymous --seeds 1 \
             --only-spoofer --explore 0 --learn 0",
        );
        let all = settings(&args, "one").unwrap();
        let train_args = words("--out x --adaptive profit --seconds 60 --arms anonymous");
        let learning = settings(&train_args, "one").unwrap();
        let table = train(
            |s| config(&learning[0], "anonymous", s, true, false),
            200,
            5,
        );
        let key = ("one".to_string(), "anonymous".to_string());
        let path = std::env::temp_dir().join(format!("depth-trust-row-{}.csv", std::process::id()));
        let name = path.to_str().unwrap();
        let mut seen = Vec::new();
        for tables in [Tables::new(), Tables::from([(key, table.clone())])] {
            run_settings(&all, &tables, name).unwrap();
            let text = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<Vec<&str>> = text.lines().map(|l| l.split(',').collect()).collect();
            assert_eq!(lines.len(), 2);
            let under = |column: &str| -> f64 {
                let i = lines[0].iter().position(|c| *c == column).unwrap();
                lines[1][i].parse().unwrap()
            };
            seen.push([
                under("quote_displacement"),
                under("spoofer_pnl"),
                under("spoofer_pnl_at_value"),
                under("spoofer_position"),
            ]);
        }
        std::fs::remove_file(&path).unwrap();
        for (start, got) in [None, Some(table)].into_iter().zip(&seen) {
            let mut cfg = config(&all[0], "anonymous", all[0].first_seed, true, false);
            cfg.adaptive_q_table = start;
            let r = run(&cfg);
            let learner = r.stats.agents.iter().find(|a| a.agent_id == ADAPTIVE_ID);
            let learner = learner.unwrap();
            let at_value = learner.cash + learner.position * r.price_discovery.final_value;
            let want = [
                r.mm.as_ref().unwrap().mean_quote_displacement,
                learner.pnl(r.final_mid),
                at_value as f64,
                learner.position as f64,
            ];
            assert_eq!(*got, want);
        }
        assert_ne!(seen[0], seen[1]);
    }
}
