//! The market maker's outcomes when the exchange answers late and when the
//! market maker is slower or faster than the informed trader (simulation,
//! standard configuration, trust strength 0).
//!
//! latency_study [--delay NAME=FILE]... [--series NAME=STEP_US:FILE]... [--seeds FIRST..END] [--events N]
//!               [--threads T] [--out FILE]
//!
//! Arms: `exchange:none` and one `exchange:NAME` per file of delays (equally
//! likely values in microseconds, one per line, as `consensus_bench latency
//! --quantiles` writes them) or of measured series (`--series`, one delay every
//! STEP_US microseconds in the order of time), every agent 1 ms one way; `mm:X` with the market
//! maker X ms away and every other agent 1 ms; `informed:X` with the informed
//! trader X ms away. One CSV row per arm and seed; sums in ticks × lots.

use std::fmt::Write as _;
use std::process::ExitCode;

use sentinel_agents::mm_metrics::MarkoutSummary;
use sentinel_agents::sim::{run_on, SimConfig, INFORMED_ID, MM_ID, NOISE_ID, SPOOFER_ID};
use sentinel_netsim::{ExchangeDelay, NetConfig, NetVenue, CLIENTS};

const BASE_US: u64 = 1_000;
const MM_MS: [u64; 6] = [1, 2, 5, 10, 20, 50];
const INFORMED_MS: [u64; 2] = [5, 20];
const SPLIT: [(&str, u32); 3] = [
    ("noise", NOISE_ID),
    ("informed", INFORMED_ID),
    ("spoofer", SPOOFER_ID),
];

struct Arm {
    name: String,
    latency_us: [u64; CLIENTS],
    /// The delays, and the time between them if they are a series.
    delay: Option<(Vec<u64>, Option<u64>)>,
}

type Delays = (String, Vec<u64>, Option<u64>);

fn arms(delays: &[Delays]) -> Vec<Arm> {
    let base = [BASE_US; CLIENTS];
    let mut out = vec![Arm {
        name: "exchange:none".into(),
        latency_us: base,
        delay: None,
    }];
    for (name, table, step) in delays {
        out.push(Arm {
            name: format!("exchange:{name}"),
            latency_us: base,
            delay: Some((table.clone(), *step)),
        });
    }
    let one = |id: u32, ms: u64| {
        let mut l = base;
        l[id as usize] = ms * 1_000;
        l
    };
    for ms in MM_MS {
        out.push(Arm {
            name: format!("mm:{ms}"),
            latency_us: one(MM_ID, ms),
            delay: None,
        });
    }
    for ms in INFORMED_MS {
        out.push(Arm {
            name: format!("informed:{ms}"),
            latency_us: one(INFORMED_ID, ms),
            delay: None,
        });
    }
    out
}

fn header() -> String {
    let mut h = String::from("arm,seed,pnl,cancels_not_found");
    for name in ["all"].into_iter().chain(SPLIT.map(|s| s.0)) {
        for f in [
            "fills",
            "matured_lots",
            "effective_spread",
            "adverse_selection",
        ] {
            let _ = write!(h, ",{name}_{f}");
        }
    }
    h.push('\n');
    h
}

fn fields(row: &mut String, m: &MarkoutSummary) {
    let _ = write!(
        row,
        ",{},{},{},{}",
        m.fills, m.matured_quantity, m.effective_spread_matured, m.adverse_selection
    );
}

/// One run as a CSV row, or what went wrong on the wire.
fn row(arm: &Arm, seed: u64, events: usize) -> Result<String, String> {
    let mut venue = NetVenue::new(NetConfig {
        exchange_delay: arm.delay.as_ref().map(|(t, step)| ExchangeDelay {
            table_us: t.clone(),
            step_us: *step,
            seed,
        }),
        ..NetConfig::with_latency(arm.latency_us)
    });
    let r = run_on(&SimConfig::standard(seed, events), &mut venue);
    let stats = venue.finish();
    if !stats.clean() {
        return Err(format!("{} seed {seed}: {stats:?}", arm.name));
    }
    let mm = r.mm.as_ref().ok_or("no market maker")?;
    let late = r.stats.agent(MM_ID).map_or(0, |s| s.cancels_not_found);
    let mut out = format!("{},{seed},{},{late}", arm.name, mm.pnl);
    fields(&mut out, &mm.markout);
    for (_, id) in SPLIT {
        let m = mm
            .markout_by_counterparty
            .iter()
            .find(|(a, _)| *a == id)
            .map(|(_, m)| *m)
            .unwrap_or_default();
        fields(&mut out, &m);
    }
    out.push('\n');
    Ok(out)
}

fn read_table(path: &str) -> Result<Vec<u64>, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let table: Vec<u64> = text
        .lines()
        .map(|l| l.trim().parse().map_err(|e| format!("{path}: {l:?}: {e}")))
        .collect::<Result<_, String>>()?;
    if table.is_empty() {
        return Err(format!("{path}: no delays"));
    }
    Ok(table)
}

fn study() -> Result<(), String> {
    let mut delays = Vec::new();
    let (mut first, mut end, mut events, mut threads) = (7_600u64, 7_640u64, 20_000usize, 1usize);
    let mut out_file = None;
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let v = it.next().ok_or(format!("{flag} needs a value"))?;
        let num = |v: &str| v.parse::<u64>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--delay" => {
                let (name, path) = v.split_once('=').ok_or("--delay takes NAME=FILE")?;
                delays.push((name.to_string(), read_table(path)?, None));
            }
            "--series" => {
                let usage = "--series takes NAME=STEP_US:FILE";
                let (name, rest) = v.split_once('=').ok_or(usage)?;
                let (step, path) = rest.split_once(':').ok_or(usage)?;
                delays.push((name.to_string(), read_table(path)?, Some(num(step)?.max(1))));
            }
            "--seeds" => {
                let (a, b) = v.split_once("..").ok_or("--seeds takes FIRST..END")?;
                (first, end) = (num(a)?, num(b)?);
            }
            "--events" => events = num(&v)? as usize,
            "--threads" => threads = num(&v)?.max(1) as usize,
            "--out" => out_file = Some(v),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let arms = arms(&delays);
    let jobs: Vec<(&Arm, u64)> = arms
        .iter()
        .flat_map(|a| (first..end).map(move |s| (a, s)))
        .collect();
    let rows: Vec<Vec<Result<String, String>>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|t| {
                let jobs = &jobs;
                s.spawn(move || {
                    jobs.iter()
                        .skip(t)
                        .step_by(threads)
                        .map(|(a, seed)| row(a, *seed, events))
                        .collect()
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().map_err(|_| "a worker failed".to_string()))
            .collect::<Result<_, String>>()
    })?;
    let mut text = header();
    for i in 0..jobs.len() {
        text.push_str(&rows[i % threads][i / threads].clone()?);
    }
    match out_file {
        Some(p) => std::fs::write(&p, text).map_err(|e| format!("{p}: {e}")),
        None => {
            print!("{text}");
            Ok(())
        }
    }
}

fn main() -> ExitCode {
    match study() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("latency_study: {e}");
            ExitCode::FAILURE
        }
    }
}
