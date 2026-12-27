//! Command line of the backtester.
//!
//! ```text
//! sentinel-backtest replay   --l2 FILE --trades FILE [--top-out FILE] [--events-out FILE]
//! sentinel-backtest run      --l2 FILE --trades FILE [--models back,proportional,front]
//!                            [--latencies-us 0,10000] [--window-us N] [--qty N]
//!                            [--max-position N] [--maker-fee-bp X] [--taker-fee-bp X]
//!                            [--contract inverse|linear] [--horizons-us 100000,1000000,...]
//!                            [--attribution-horizon-us 1000000]
//!                            [--strategy join-touch|quote|idle] [--half-spread-ticks X]
//!                            [--skew-ticks X] [--beta X] [--max-lots N]
//!                            [--width-step X] [--width-fade X] [--width-open N]
//!                            [--width-limit X] [--table-memory S]
//! sentinel-backtest matching --l2 FILE --trades FILE [--windows-ms 0,1,5,10]
//! sentinel-backtest execute  --l2 FILE --trades FILE --plan FILE [--lead-us 5000000]
//!                            [--models ...] [--latencies-us ...] [--window-us N]
//! sentinel-backtest probe    --l2 FILE --trades FILE --sizes 100,200 [--every-us 60000000]
//! sentinel-backtest depth    --l2 FILE --trades FILE [--interval-us 100000] [--series-out FILE]
//! ```
//!
//! Every command also takes `--decompress "PROGRAM ARGS"` (default `gzip -dc`) for `.gz`
//! input. Output is `key=value` text, one line per configuration (`execute`: one line per
//! parent order and configuration). A plan line of `execute` is
//! `LABEL buy|sell post|cross|lean:THETA START_US SLOT_US Q1,Q2,...`; the lines of a label run
//! one after another in one simulated exchange and must be in time order.
//!
//! With `--width-step` the `quote` strategy widens a side by X ticks per tick its fills lost
//! 5 s later; the width falls by `--width-fade` ticks a second, a side is not quoted with
//! `--width-open` fills not yet judged or above `--width-limit` ticks of width. With
//! `--table-memory` its half-spread is the one that would have earned most from the trades of
//! about the last S seconds.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use sentinel_agents::costly_evidence::{LossWidthSetup, SpreadTableSetup};
use sentinel_backtest::book::{AggressiveEvent, TopRow};
use sentinel_backtest::depth::{self, DepthSampler};
use sentinel_backtest::exec::{Child, DepthProbe, Executor, Outcome, Parent};
use sentinel_backtest::sim::{CancelModel, Contract, Side, SimConfig, Simulator};
use sentinel_backtest::strategy::{Idle, JoinTouch, LearningSetup, QuoteParams, Quoter};
use sentinel_backtest::tardis::{L2Reader, Merged, Source, TradeReader};
use sentinel_backtest::Driver;

type Res<T> = Result<T, String>;

struct Args {
    cmd: String,
    opts: BTreeMap<String, String>,
}

fn parse_args() -> Res<Args> {
    let mut it = std::env::args().skip(1);
    let cmd = it
        .next()
        .ok_or("usage: sentinel-backtest replay|run|matching [options]")?;
    let mut opts = BTreeMap::new();
    while let Some(k) = it.next() {
        let key = k
            .strip_prefix("--")
            .ok_or_else(|| format!("unexpected argument {k:?}"))?;
        let v = it.next().ok_or_else(|| format!("--{key} needs a value"))?;
        opts.insert(key.to_string(), v);
    }
    Ok(Args { cmd, opts })
}

impl Args {
    fn get(&self, k: &str) -> Option<&str> {
        self.opts.get(k).map(String::as_str)
    }
    fn need(&self, k: &str) -> Res<&str> {
        self.get(k).ok_or_else(|| format!("--{k} is required"))
    }
    fn int(&self, k: &str, default: i64) -> Res<i64> {
        self.get(k).map_or(Ok(default), |v| {
            v.parse().map_err(|_| format!("--{k}: not an integer"))
        })
    }
    fn float(&self, k: &str, default: f64) -> Res<f64> {
        self.get(k).map_or(Ok(default), |v| {
            v.parse().map_err(|_| format!("--{k}: not a number"))
        })
    }
    fn list(&self, k: &str, default: &str) -> Vec<String> {
        self.get(k)
            .unwrap_or(default)
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }
    fn check_known(&self, known: &[&str]) -> Res<()> {
        for k in self.opts.keys() {
            if !known.contains(&k.as_str()) && k != "decompress" {
                return Err(format!("unknown option --{k}"));
            }
        }
        Ok(())
    }
}

fn open_stream(a: &Args) -> Res<Merged> {
    let decompress: Vec<String> = a
        .get("decompress")
        .unwrap_or("gzip -dc")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let l2 = Source::open(&PathBuf::from(a.need("l2")?), &decompress).map_err(|e| e.to_string())?;
    let tr =
        Source::open(&PathBuf::from(a.need("trades")?), &decompress).map_err(|e| e.to_string())?;
    let l2 = L2Reader::new(l2).map_err(|e| format!("l2: {e}"))?;
    let tr = TradeReader::new(tr).map_err(|e| format!("trades: {e}"))?;
    Merged::new(l2, tr).map_err(|e| e.to_string())
}

fn drive(
    stream: &mut Merged,
    d: &mut Driver,
    mut sink: impl FnMut(&mut Driver) -> Res<()>,
) -> Res<()> {
    let mut n: u64 = 0;
    while let Some(e) = stream.next_event().map_err(|e| e.to_string())? {
        d.handle(&e);
        n += 1;
        if n.is_multiple_of(1_000_000) {
            sink(d)?;
        }
    }
    d.finish();
    sink(d)
}

fn write_i64s(w: &mut impl Write, vals: &[i64]) -> Res<()> {
    for v in vals {
        w.write_all(&v.to_le_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn top_fields(t: &TopRow) -> [i64; 7] {
    let (bp, bs, ap, asz) = t.top;
    [t.local_ts, t.ts, bp, bs, ap, asz, t.segment]
}

fn event_fields(e: &AggressiveEvent) -> [i64; 10] {
    [
        e.ts,
        e.local_ts,
        i64::from(e.buy),
        e.n_trades,
        e.size,
        e.first_id,
        e.last_id,
        e.first_price_e2,
        e.last_price_e2,
        i64::from(e.last_id - e.first_id + 1 == e.n_trades),
    ]
}

fn create(path: Option<&str>) -> Res<Option<BufWriter<File>>> {
    path.map(|p| {
        File::create(p)
            .map(BufWriter::new)
            .map_err(|e| format!("{p}: {e}"))
    })
    .transpose()
}

/// FNV-1a over little-endian i64 values.
struct Fnv(u64);
impl Fnv {
    fn add(&mut self, vals: &[i64]) {
        for v in vals {
            for b in v.to_le_bytes() {
                self.0 ^= u64::from(b);
                self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
    }
}
const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

fn cmd_replay(a: &Args) -> Res<()> {
    a.check_known(&["l2", "trades", "top-out", "events-out"])?;
    let mut stream = open_stream(a)?;
    let mut top_w = create(a.get("top-out"))?;
    let mut ev_w = create(a.get("events-out"))?;
    let (mut top_n, mut ev_n) = (0u64, 0u64);
    let (mut top_h, mut ev_h) = (Fnv(FNV_START), Fnv(FNV_START));
    let mut d = Driver::new(Vec::new());
    drive(&mut stream, &mut d, |d| {
        for t in d.top_rows.drain(..) {
            let f = top_fields(&t);
            top_h.add(&f);
            top_n += 1;
            if let Some(w) = &mut top_w {
                write_i64s(w, &f)?;
            }
        }
        for e in d.events.drain(..) {
            let f = event_fields(&e);
            ev_h.add(&f);
            ev_n += 1;
            if let Some(w) = &mut ev_w {
                write_i64s(w, &f)?;
            }
        }
        Ok(())
    })?;
    for w in [&mut top_w, &mut ev_w].into_iter().flatten() {
        w.flush().map_err(|e| e.to_string())?;
    }
    let c = &d.replay.counters;
    println!(
        "rows={} snapshot_rows={} groups={} snapshot_blocks={} crossed_groups={} off_grid_prices={} unknown_sides={} negative_amounts={} deletes_of_absent_level={} trades={} events={} touch_rows={} touch_fnv={:016x} events_fnv={:016x}",
        c.rows, c.snapshot_rows, c.groups, c.snapshot_blocks, c.crossed_groups, c.off_grid_prices,
        c.unknown_sides, c.negative_amounts, c.deletes_of_absent_level, d.trades, ev_n, top_n,
        top_h.0, ev_h.0
    );
    Ok(())
}

fn model(name: &str) -> Res<CancelModel> {
    match name {
        "back" => Ok(CancelModel::Back),
        "proportional" => Ok(CancelModel::Proportional),
        "front" => Ok(CancelModel::Front),
        _ => Err(format!("unknown cancel model {name:?}")),
    }
}

/// Default matching window (microseconds), chosen by the rule in docs/backtester.md.
const DEFAULT_WINDOW_US: i64 = 1_000_000;

/// Default markout horizons: 0.1, 1, 5, 10 and 60 s.
const DEFAULT_HORIZONS_US: &str = "100000,1000000,5000000,10000000,60000000";

/// The attribution, the markout curve and the time-weighted position as ` key=value` fields.
/// Each curve field is `curve_<horizon>us=` followed by colon-separated values: matured
/// fills, matured quantity, realised spread, adverse selection, price markout (all fills,
/// maker fills, taker fills, in price units), adverse selection of maker and of taker fills,
/// censored fills.
fn metric_fields(s: &mut Simulator) -> String {
    let contract = s.cfg.contract.metrics();
    let Some((m, inv)) = s.take_metrics() else {
        return String::new();
    };
    let a = m.attribution;
    let mut out = format!(
        " attribution_horizon_us={} spread_capture={:e} adverse_selection={:e} inventory_revaluation={:e} attributed_fees={:e} attributed_total={:e} attribution_censored={} fills_without_mid={} position_mean={} position_variance={}",
        a.horizon,
        a.spread_capture.to_f64(),
        a.adverse_selection.to_f64(),
        a.inventory_revaluation.to_f64(),
        a.fees.to_f64(),
        a.total.to_f64(),
        a.censored,
        m.fills_without_mid,
        inv.mean,
        inv.variance,
    );
    for row in &m.curve {
        let all = row.all();
        out.push_str(&format!(
            " curve_{}us={}:{}:{:e}:{:e}:{}:{}:{}:{:e}:{:e}:{}",
            row.horizon,
            all.fills,
            all.qty,
            all.realised_spread.to_f64(),
            all.adverse_selection.to_f64(),
            all.price_markout(contract),
            row.maker.price_markout(contract),
            row.taker.price_markout(contract),
            row.maker.adverse_selection.to_f64(),
            row.taker.adverse_selection.to_f64(),
            row.censored,
        ));
    }
    out
}

const NOTHING: LearningSetup = LearningSetup {
    width: None,
    table: None,
};
/// Refreshes a second, and those after which a fill or a trade is judged.
const REFRESHES: f64 = 10.0;
const HORIZON: u64 = 50;

/// What the `quote` strategy learns from trades, by the options.
fn learning(a: &Args) -> Res<LearningSetup> {
    let mut setup = NOTHING;
    if a.get("width-step").is_some() {
        let w = LossWidthSetup {
            step: a.float("width-step", 0.0)?,
            target: 0.0,
            fade: a.float("width-fade", 0.02)? / REFRESHES,
            max_open: a.int("width-open", 10)?.max(0) as usize,
            widest: a.float("width-limit", 100.0)?,
            horizon: HORIZON,
        };
        let usable = |x: f64| x.is_finite() && x >= 0.0;
        if !usable(w.step) || !usable(w.fade) || !usable(w.widest) || w.max_open == 0 {
            return Err("the width options must be at least 0 and --width-open above 0".into());
        }
        setup.width = Some(w);
    } else if ["width-fade", "width-open", "width-limit"]
        .iter()
        .any(|k| a.get(k).is_some())
    {
        return Err("--width-fade, --width-open and --width-limit need --width-step".into());
    }
    if a.get("table-memory").is_some() {
        let seconds = a.float("table-memory", 0.0)?;
        if !(seconds.is_finite() && seconds > 0.0) {
            return Err("--table-memory must be above 0".into());
        }
        setup.table = Some(SpreadTableSetup {
            memory: seconds * REFRESHES,
            least: 5.0,
            horizon: HORIZON,
        });
    }
    Ok(setup)
}

fn cmd_run(a: &Args) -> Res<()> {
    a.check_known(&[
        "l2",
        "trades",
        "models",
        "latencies-us",
        "window-us",
        "qty",
        "max-position",
        "maker-fee-bp",
        "taker-fee-bp",
        "contract",
        "strategy",
        "half-spread-ticks",
        "skew-ticks",
        "beta",
        "max-lots",
        "width-step",
        "width-fade",
        "width-open",
        "width-limit",
        "table-memory",
        "horizons-us",
        "attribution-horizon-us",
    ])?;
    let horizons: Vec<i64> = a
        .list("horizons-us", DEFAULT_HORIZONS_US)
        .iter()
        .map(|h| h.parse().map_err(|_| format!("bad horizon {h:?}")))
        .collect::<Res<_>>()?;
    let primary_us = a.int("attribution-horizon-us", 1_000_000)?;
    let primary = horizons
        .iter()
        .position(|h| *h == primary_us)
        .ok_or("--attribution-horizon-us must be one of --horizons-us")?;
    let contract = match a.get("contract").unwrap_or("inverse") {
        "inverse" => Contract::Inverse,
        "linear" => Contract::Linear,
        c => return Err(format!("unknown contract {c:?}")),
    };
    let window_us = a.int("window-us", DEFAULT_WINDOW_US)?;
    let qty = a.int("qty", 100)?;
    let max_position = a.int("max-position", 1_000)?;
    let maker_fee_bp = a.float("maker-fee-bp", 0.0)?;
    let taker_fee_bp = a.float("taker-fee-bp", 0.0)?;
    let strategy = a.get("strategy").unwrap_or("join-touch").to_string();
    let quote = QuoteParams {
        qty,
        max_lots: a.int("max-lots", 10)?,
        half_spread: a.float("half-spread-ticks", 1.0)?,
        skew: a.float("skew-ticks", 0.0)?,
        beta: a.float("beta", 0.0)?,
    };
    if quote.qty <= 0
        || quote.max_lots <= 0
        || !quote.half_spread.is_finite()
        || !quote.skew.is_finite()
        || !quote.beta.is_finite()
    {
        return Err("--qty and --max-lots must be positive, the quote parameters finite".into());
    }
    let learning = learning(a)?;
    let strategy_fields = if strategy == "quote" {
        let mut fields = format!(
            " half_spread_ticks={} skew_ticks={} beta={} max_lots={}",
            quote.half_spread, quote.skew, quote.beta, quote.max_lots
        );
        if let Some(w) = learning.width {
            fields += &format!(
                " width_step={} width_fade={} width_open={} width_limit={}",
                w.step, w.fade, w.max_open, w.widest
            );
        }
        if let Some(t) = learning.table {
            fields += &format!(" table_memory_s={}", t.memory / REFRESHES);
        }
        fields
    } else {
        String::new()
    };
    let mut sims = Vec::new();
    let mut labels = Vec::new();
    for m in a.list("models", "back,proportional,front") {
        for l in a.list("latencies-us", "0") {
            let latency_us: i64 = l.parse().map_err(|_| format!("bad latency {l:?}"))?;
            let cfg = SimConfig {
                latency_us,
                window_us,
                cancel_model: model(&m)?,
                maker_fee_bp,
                taker_fee_bp,
                contract,
            };
            let strat: Box<dyn sentinel_backtest::sim::Strategy> = match strategy.as_str() {
                "join-touch" => Box::new(JoinTouch::new(qty, max_position)),
                "quote" if learning == NOTHING => Box::new(Quoter::new(quote)),
                "quote" => Box::new(Quoter::new(quote).learning(learning)),
                "idle" => Box::new(Idle),
                s => return Err(format!("unknown strategy {s:?}")),
            };
            sims.push(
                Simulator::new(cfg, strat)
                    .with_metrics(&horizons, primary)
                    .map_err(|e| format!("metrics: {e:?}"))?,
            );
            labels.push(format!(
                "strategy={strategy} model={m} latency_us={latency_us} window_us={window_us} qty={qty} max_position={max_position} maker_fee_bp={maker_fee_bp} taker_fee_bp={taker_fee_bp}{strategy_fields}"
            ));
        }
    }
    let mut stream = open_stream(a)?;
    let mut d = Driver::new(sims);
    let mut touch_h = Fnv(FNV_START);
    let mut top_n = 0u64;
    drive(&mut stream, &mut d, |d| {
        for t in d.top_rows.drain(..) {
            touch_h.add(&top_fields(&t));
            top_n += 1;
        }
        d.events.clear();
        Ok(())
    })?;
    let mark = {
        let (bp, _, ap, _) = d.replay.book.top();
        (bp > 0 && ap > 0).then_some(bp + ap)
    };
    for (s, label) in d.sims.iter_mut().zip(&labels) {
        let metrics = metric_fields(s);
        let acc = &s.account;
        // Mark at the final mid: the sum of the best bid and ask in half-units is four times it.
        let equity = mark.map(|m2x2| {
            let m = m2x2 as f64 / 4.0;
            match s.cfg.contract {
                Contract::Linear => acc.cash + acc.position as f64 * m,
                Contract::Inverse => acc.cash - acc.position as f64 / m,
            }
        });
        let c = &s.counts;
        println!(
            "{label} touch_rows={top_n} touch_fnv={:016x} placed={} accepted={} rejected={} cancelled={} resync_cancelled={} cancel_rejected={} maker_fills={} maker_qty={} taker_fills={} taker_qty={} bought={} sold={} position={} max_abs_position={} cash={:e} fees={:e} equity_at_last_mid={}{metrics}",
            touch_h.0,
            c.placed, c.accepted, c.rejected, c.cancelled, c.resync_cancelled, c.cancel_rejected,
            acc.maker_fills, acc.maker_qty, acc.taker_fills, acc.taker_qty, acc.bought_qty,
            acc.sold_qty, acc.position, acc.max_abs_position, acc.cash, acc.fees,
            equity.map_or("none".to_string(), |e| format!("{e:e}"))
        );
    }
    Ok(())
}

fn cmd_matching(a: &Args) -> Res<()> {
    a.check_known(&["l2", "trades", "windows-ms"])?;
    let mut sims = Vec::new();
    let mut windows = Vec::new();
    for w in a.list("windows-ms", "0,1,5,10,25,50,100,250,1000") {
        let ms: i64 = w.parse().map_err(|_| format!("bad window {w:?}"))?;
        windows.push(ms);
        let cfg = SimConfig {
            window_us: ms * 1_000,
            ..SimConfig::default()
        };
        sims.push(Simulator::new(cfg, Box::new(Idle)));
    }
    let mut stream = open_stream(a)?;
    let mut d = Driver::new(sims);
    drive(&mut stream, &mut d, |d| {
        d.top_rows.clear();
        d.events.clear();
        Ok(())
    })?;
    for (s, ms) in d.sims.iter().zip(&windows) {
        let m = &s.match_stats;
        println!(
            "window_ms={ms} trade_qty_at_touch={} matched_qty_at_touch={} share={:.6}",
            m.trade_qty_at_touch,
            m.matched_qty_at_touch,
            if m.trade_qty_at_touch > 0 {
                m.matched_qty_at_touch as f64 / m.trade_qty_at_touch as f64
            } else {
                0.0
            }
        );
    }
    Ok(())
}

/// Parent orders of each label, in file order, with the label's child rule.
fn read_plan(path: &str) -> Res<Vec<(String, Child, Vec<Parent>)>> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut out: Vec<(String, Child, Vec<Parent>)> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let bad = |what: &str| format!("{path}:{}: {what}", n + 1);
        let f: Vec<&str> = line.split_whitespace().collect();
        let [label, side, child, start, slot, slots] = f[..] else {
            return Err(bad("expected six fields"));
        };
        let side = match side {
            "buy" => Side::Buy,
            "sell" => Side::Sell,
            _ => return Err(bad("side must be buy or sell")),
        };
        let child = match (child, child.strip_prefix("lean:")) {
            ("post", _) => Child::Post,
            ("cross", _) => Child::Cross,
            (_, Some(t)) => match t.parse::<f64>() {
                Ok(t) if t.is_finite() => Child::Lean(t),
                _ => return Err(bad("bad lean threshold")),
            },
            _ => return Err(bad("child must be post, cross or lean:THETA")),
        };
        let parent = Parent {
            side,
            start: start.parse().map_err(|_| bad("bad start"))?,
            slot_us: slot.parse().map_err(|_| bad("bad slot length"))?,
            slots: slots
                .split(',')
                .map(|q| q.parse().map_err(|_| bad("bad quantity")))
                .collect::<Res<_>>()?,
        };
        match out.iter_mut().find(|(l, _, _)| l == label) {
            Some((_, c, _)) if *c != child => return Err(bad("a label has one child rule")),
            Some((_, _, ps)) => ps.push(parent),
            None => out.push((label.to_string(), child, vec![parent])),
        }
    }
    Ok(out)
}

fn cmd_execute(a: &Args) -> Res<()> {
    a.check_known(&[
        "l2",
        "trades",
        "plan",
        "lead-us",
        "models",
        "latencies-us",
        "window-us",
    ])?;
    let plan = read_plan(a.need("plan")?)?;
    let lead_us = a.int("lead-us", 5_000_000)?;
    let mut sims = Vec::new();
    let mut rows = Vec::new();
    for m in a.list("models", "proportional") {
        for l in a.list("latencies-us", "10000") {
            let cfg = SimConfig {
                latency_us: l.parse().map_err(|_| format!("bad latency {l:?}"))?,
                window_us: a.int("window-us", DEFAULT_WINDOW_US)?,
                cancel_model: model(&m)?,
                ..SimConfig::default()
            };
            for (label, child, parents) in &plan {
                let e = Executor::new(parents.clone(), *child, lead_us)
                    .map_err(|e| format!("{label}: {e}"))?;
                rows.push((
                    format!("label={label} model={m} latency_us={}", cfg.latency_us),
                    parents.clone(),
                    e.outcomes.clone(),
                ));
                sims.push(Simulator::new(cfg, Box::new(e)));
            }
        }
    }
    let mut stream = open_stream(a)?;
    let mut d = Driver::new(sims);
    drive(&mut stream, &mut d, |d| {
        d.top_rows.clear();
        d.events.clear();
        Ok(())
    })?;
    let mut w = BufWriter::new(std::io::stdout().lock());
    for (label, parents, outcomes) in &rows {
        let outcomes = outcomes.borrow();
        if outcomes.len() != parents.len() {
            return Err(format!(
                "{label}: {} of {} orders finished before the data ended",
                outcomes.len(),
                parents.len()
            ));
        }
        for (p, o) in parents.iter().zip(outcomes.iter()) {
            write_outcome(&mut w, label, p, o).map_err(|e| e.to_string())?;
        }
    }
    w.flush().map_err(|e| e.to_string())
}

/// `fills` holds `market orders since the start:quantity:m|t` per fill.
fn write_outcome(w: &mut impl Write, label: &str, p: &Parent, o: &Outcome) -> std::io::Result<()> {
    let fills: Vec<String> = o
        .fills
        .iter()
        .map(|f| {
            let kind = if f.maker { 'm' } else { 't' };
            format!("{}:{}:{kind}", f.market_orders, f.qty)
        })
        .collect();
    writeln!(
        w,
        "{label} sign={} start={} qty={} arrival={} maker_qty={} taker_qty={} open={} timing={} maker_spread={} taker_spread={} open_spread={} shortfall={} done_at={} fills={}",
        p.side.sign(),
        o.start,
        o.qty,
        o.arrival,
        o.maker_qty,
        o.taker_qty,
        o.open,
        o.timing,
        o.maker_spread,
        o.taker_spread,
        o.open_spread,
        o.shortfall(),
        o.done_at,
        fills.join(";")
    )
}

fn cmd_probe(a: &Args) -> Res<()> {
    a.check_known(&["l2", "trades", "sizes", "every-us"])?;
    a.need("sizes")?;
    let sizes: Vec<i64> = a
        .list("sizes", "")
        .iter()
        .map(|q| match q.parse() {
            Ok(q) if q > 0 => Ok(q),
            _ => Err(format!("bad size {q:?}")),
        })
        .collect::<Res<_>>()?;
    let every_us = a.int("every-us", 60_000_000)?;
    if every_us <= 0 {
        return Err("--every-us must be positive".into());
    }
    let probe = DepthProbe::new(every_us, &sizes);
    let out = probe.rows.clone();
    let mut stream = open_stream(a)?;
    let mut d = Driver::new(vec![Simulator::new(SimConfig::default(), Box::new(probe))]);
    drive(&mut stream, &mut d, |d| {
        d.top_rows.clear();
        d.events.clear();
        Ok(())
    })?;
    for r in out.borrow().iter() {
        println!(
            "qty={} samples={} short={} cost_usd={:e}",
            r.qty, r.samples, r.short, r.cost
        );
    }
    Ok(())
}

fn joined<T: std::fmt::Display>(v: impl IntoIterator<Item = T>) -> String {
    v.into_iter()
        .map(|x| x.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Full-depth statistics of one day (`depth` module); one `key=value` per line. With
/// `--series-out`, the kept samples as little-endian (receive time µs i64, segment i64, then
/// f64: mid ticks, imbalance, touch depth, depth within 20 ticks, spread ticks, bid and ask
/// next-level distance, 0 for none).
fn cmd_depth(a: &Args) -> Res<()> {
    a.check_known(&["l2", "trades", "interval-us", "series-out"])?;
    let mut stream = open_stream(a)?;
    let mut d = Driver::new(Vec::new());
    let mut s = DepthSampler::new(a.int("interval-us", 100_000)?);
    depth::run(&mut stream, &mut d, &mut s).map_err(|e| e.to_string())?;
    if let Some(mut w) = create(a.get("series-out"))? {
        for p in &s.series {
            for b in [
                p.local_ts.to_le_bytes(),
                p.segment.to_le_bytes(),
                p.mid.to_le_bytes(),
                p.imbalance.to_le_bytes(),
                p.touch.to_le_bytes(),
                p.depth.to_le_bytes(),
                p.spread.to_le_bytes(),
                p.bid_gap.to_le_bytes(),
                p.ask_gap.to_le_bytes(),
            ] {
                w.write_all(&b).map_err(|e| e.to_string())?;
            }
        }
        w.flush().map_err(|e| e.to_string())?;
    }
    let st = &s.stats;
    let pairs = |m: &BTreeMap<i64, u64>| joined(m.iter().map(|(k, v)| format!("{k}:{v}")));
    println!("interval_us={}", s.interval_us);
    println!("samples={}", st.samples);
    println!("dropped_samples={}", st.dropped_samples);
    println!("bid_depth={}", joined(&st.bid_depth));
    println!("ask_depth={}", joined(&st.ask_depth));
    println!("side_samples={}", st.side_samples);
    println!("next_level_found={}", st.next_level_found);
    println!("gap_sum={}", st.gap_sum);
    println!("spread_counts={}", joined(&st.spread_counts));
    println!(
        "increases_by_distance={}",
        joined(&st.increases_by_distance)
    );
    println!("increases_beyond={}", st.increases_beyond);
    println!("increases_inside={}", st.increases_inside);
    println!("increases_unreferenced={}", st.increases_unreferenced);
    println!("increase_sizes={}", pairs(&st.increase_sizes));
    println!("decreased_within={}", st.decreased_within);
    println!("traded={}", st.traded);
    println!("aggressive_orders={}", st.aggressive_orders);
    println!("aggressive_buys={}", st.aggressive_buys);
    println!("aggressive_sizes={}", pairs(&st.aggressive_sizes));
    println!("imbalance_regression={}", joined(st.imbalance_regression));
    println!("trades={}", d.trades);
    Ok(())
}

fn main() -> ExitCode {
    let res = parse_args().and_then(|a| match a.cmd.as_str() {
        "replay" => cmd_replay(&a),
        "run" => cmd_run(&a),
        "matching" => cmd_matching(&a),
        "execute" => cmd_execute(&a),
        "probe" => cmd_probe(&a),
        "depth" => cmd_depth(&a),
        c => Err(format!("unknown command {c:?}")),
    });
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sentinel-backtest: {e}");
            ExitCode::FAILURE
        }
    }
}
