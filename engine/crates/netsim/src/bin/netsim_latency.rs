//! What latency costs the market maker: the standard configuration with
//! trust strength 0, run in process and with the agents as network clients
//! at stated one-way latencies, paired by seed.
//!
//! Arms: (i) every agent 1 ms one way; (ii) every agent 1 ms, the market
//! maker 5 ms; (iii) every agent 1 ms, the market maker 20 ms; baseline: the
//! in-process run. Each outcome is reported as the mean paired difference
//! from the baseline and of arms (ii) and (iii) from arm (i), with a 95 %
//! bootstrap interval over seeds; the market maker's adverse selection in
//! (ii) and (iii) against (i) is tested by a two-sided paired sign-flip test,
//! Holm-corrected over the two comparisons.
//!
//! Usage: `netsim_latency [--seeds FIRST..END] [--events N] [--out FILE]`
//! (defaults 7200..7240, 20 000, standard output). Writes JSON.

use std::fmt::Write as _;

use sentinel_agents::sim::{run, run_on, SimConfig, SimResult, MM_ID};
use sentinel_netsim::{NetConfig, NetVenue, CLIENTS};

const OUTCOMES: [&str; 6] = [
    "adverse_selection",
    "effective_spread",
    "pnl",
    "fills",
    "cancels_not_found",
    "rejected",
];

/// The market maker's outcomes of one run, in the order of `OUTCOMES`.
fn outcomes(r: &SimResult) -> [f64; 6] {
    let (a, e, p, f) = r.mm.as_ref().map_or((0.0, 0.0, 0.0, 0.0), |m| {
        (
            m.markout.adverse_selection,
            m.markout.effective_spread,
            m.pnl,
            (m.bid_fills + m.ask_fills) as f64,
        )
    });
    let st = r.stats.agent(MM_ID);
    [
        a,
        e,
        p,
        f,
        st.map_or(0.0, |s| s.cancels_not_found as f64),
        st.map_or(0.0, |s| s.orders_rejected as f64),
    ]
}

/// A small fixed generator for the bootstrap and the sign flips.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

fn mean(x: &[f64]) -> f64 {
    x.iter().sum::<f64>() / x.len().max(1) as f64
}

/// Percentile interval of the mean by 10 000 bootstrap resamples.
fn interval(d: &[f64], rng: &mut SplitMix) -> (f64, f64) {
    let n = d.len();
    if n == 0 {
        return (0.0, 0.0);
    }
    let mut means: Vec<f64> = (0..10_000)
        .map(|_| {
            (0..n)
                .map(|_| d[(rng.next() % n as u64) as usize])
                .sum::<f64>()
                / n as f64
        })
        .collect();
    means.sort_by(f64::total_cmp);
    (means[249], means[9_749])
}

/// Two-sided sign-flip p-value of the mean of `d`, from 100 000 flips.
fn sign_flip(d: &[f64], rng: &mut SplitMix) -> f64 {
    let obs = mean(d).abs();
    let flips = 100_000;
    let mut at_least = 0u64;
    for _ in 0..flips {
        let mut s = 0.0;
        for &x in d {
            s += if rng.next() & 1 == 1 { x } else { -x };
        }
        if (s / d.len() as f64).abs() >= obs - 1e-12 {
            at_least += 1;
        }
    }
    (at_least + 1) as f64 / (flips + 1) as f64
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1).cloned())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (first, end) = arg(&args, "--seeds")
        .and_then(|s| {
            let (a, b) = s.split_once("..")?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((7200u64, 7240u64));
    let events: usize = arg(&args, "--events")
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let mm = MM_ID as usize;
    let arms: [(&str, [u64; CLIENTS]); 3] = [
        ("all_1ms", [1_000; CLIENTS]),
        ("mm_5ms", {
            let mut l = [1_000; CLIENTS];
            l[mm] = 5_000;
            l
        }),
        ("mm_20ms", {
            let mut l = [1_000; CLIENTS];
            l[mm] = 20_000;
            l
        }),
    ];
    // values[arm + 1][seed][outcome]; arm 0 is the baseline.
    let mut values: Vec<Vec<[f64; 6]>> = vec![Vec::new(); arms.len() + 1];
    let mut clean = true;
    for seed in first..end {
        let cfg = SimConfig::standard(seed, events);
        values[0].push(outcomes(&run(&cfg)));
        for (k, (_, lat)) in arms.iter().enumerate() {
            let mut venue = NetVenue::new(NetConfig::with_latency(*lat));
            let r = run_on(&cfg, &mut venue);
            let s = venue.finish();
            if !s.clean() {
                eprintln!("seed {seed} arm {k}: {s:?}");
                clean = false;
            }
            values[k + 1].push(outcomes(&r));
        }
        eprintln!("seed {seed} done");
    }
    let mut rng = SplitMix(58);
    let mut json = String::new();
    let _ = write!(
        json,
        "{{\n  \"configuration\": \"standard\",\n  \"trust_strength\": 0,\n  \"events\": {events},\n  \"seeds\": [{first}, {end}],\n  \"wire_clean\": {clean},\n  \"units\": \"adverse_selection, effective_spread, pnl: ticks x lots; others: counts\",\n  \"comparisons\": ["
    );
    let mut tests = Vec::new();
    let mut first_entry = true;
    for (against, label_base) in [(0usize, "in_process"), (1, "all_1ms")] {
        for (k, (name, _)) in arms.iter().enumerate() {
            let arm = k + 1;
            if arm == against {
                continue;
            }
            for (o, outcome) in OUTCOMES.iter().enumerate() {
                let d: Vec<f64> = values[arm]
                    .iter()
                    .zip(&values[against])
                    .map(|(x, y)| x[o] - y[o])
                    .collect();
                let (lo, hi) = interval(&d, &mut rng);
                let base_mean = mean(&values[against].iter().map(|v| v[o]).collect::<Vec<_>>());
                let p = if against == 1 && o == 0 {
                    let p = sign_flip(&d, &mut rng);
                    tests.push((name.to_string(), p));
                    format!(", \"sign_flip_p\": {p}")
                } else {
                    String::new()
                };
                let _ = write!(
                    json,
                    "{}\n    {{\"arm\": \"{name}\", \"against\": \"{label_base}\", \"outcome\": \"{outcome}\", \"baseline_mean\": {base_mean}, \"mean_difference\": {}, \"ci95\": [{lo}, {hi}]{p}}}",
                    if first_entry { "" } else { "," },
                    mean(&d)
                );
                first_entry = false;
            }
        }
    }
    // Holm over the two pre-registered tests.
    tests.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut holm = String::new();
    let mut rejected_so_far = true;
    for (i, (name, p)) in tests.iter().enumerate() {
        let limit = 0.05 / (tests.len() - i) as f64;
        rejected_so_far = rejected_so_far && *p <= limit;
        let _ = write!(
            holm,
            "{}\n    {{\"arm\": \"{name}\", \"p\": {p}, \"holm_limit\": {limit}, \"rejected\": {rejected_so_far}}}",
            if i == 0 { "" } else { "," }
        );
    }
    let _ = write!(json, "\n  ],\n  \"holm\": [{holm}\n  ],\n  \"per_seed\": [");
    for (s, seed) in (first..end).enumerate() {
        let row: Vec<String> = (0..values.len())
            .map(|a| {
                let v = values[a][s];
                format!("[{}]", v.map(|x| x.to_string()).join(", "))
            })
            .collect();
        let _ = write!(
            json,
            "{}\n    {{\"seed\": {seed}, \"in_process\": {}, \"all_1ms\": {}, \"mm_5ms\": {}, \"mm_20ms\": {}}}",
            if s == 0 { "" } else { "," },
            row[0],
            row[1],
            row[2],
            row[3]
        );
    }
    json.push_str("\n  ]\n}\n");
    match arg(&args, "--out") {
        Some(path) => {
            if let Err(e) = std::fs::write(&path, &json) {
                eprintln!("cannot write {path}: {e}");
                std::process::exit(1);
            }
        }
        None => print!("{json}"),
    }
}
