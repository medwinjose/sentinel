//! Cost of the pre-trade checks: `Exchange::apply` over one seeded mixed
//! workload with every check off and with every check on, in limits wide
//! enough that almost nothing is refused, so the work measured is the
//! checks' own. Prints nanoseconds per request (median of the runs).
//!
//! `risk_bench [requests] [runs]`

use std::time::Instant;

use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::protocol::{Request, SIDE_ASK, SIDE_BID};
use sentinel_gateway::risk::RiskConfig;

struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// 60 % new orders around 100, 30 % cancels of recent ids, 10 % replaces.
fn workload(n: usize) -> Vec<(u32, Request)> {
    let mut rng = SplitMix(57);
    let mut next = [1u64; 9];
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let c = 1 + rng.below(8) as u32;
        let k = c as usize;
        let request = match rng.below(10) {
            0..=5 => {
                next[k] += 1;
                Request::NewOrder {
                    cl_ord_id: next[k] - 1,
                    side: if rng.below(2) == 0 {
                        SIDE_BID
                    } else {
                        SIDE_ASK
                    },
                    price: 98 + rng.below(5) as i64,
                    quantity: 1 + rng.below(5),
                }
            }
            6..=8 => Request::Cancel {
                cl_ord_id: next[k].saturating_sub(1 + rng.below(20)).max(1),
            },
            _ => {
                next[k] += 1;
                Request::Replace {
                    cl_ord_id: next[k].saturating_sub(2 + rng.below(20)).max(1),
                    new_cl_ord_id: next[k] - 1,
                    price: 98 + rng.below(5) as i64,
                    quantity: 1 + rng.below(5),
                }
            }
        };
        out.push((c, request));
    }
    out
}

fn wide() -> RiskConfig {
    RiskConfig {
        max_order_quantity: 1_000,
        max_order_notional: 1_000_000,
        max_position: 1_000_000,
        max_open_notional: 1_000_000_000,
        collar_bps: Some(5_000),
        initial_reference: Some(100),
        rate: Some((1_000_000, 1_000_000)),
        operator: Some(99),
    }
}

fn run(cfg: RiskConfig, w: &[(u32, Request)]) -> (f64, usize) {
    let mut x = Exchange::with_risk(cfg);
    let start = Instant::now();
    let mut reports = 0;
    for &(c, r) in w {
        reports += x.apply(c, r).len();
    }
    (start.elapsed().as_nanos() as f64 / w.len() as f64, reports)
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let n = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(100_000);
    let runs = args.get(2).and_then(|a| a.parse().ok()).unwrap_or(5);
    let w = workload(n);
    let (mut off, mut on) = (Vec::new(), Vec::new());
    let (mut r_off, mut r_on) = (0, 0);
    // Alternate the two so that drift in the machine's speed hits both.
    for _ in 0..runs {
        let (t, r) = run(RiskConfig::default(), &w);
        off.push(t);
        r_off = r;
        let (t, r) = run(wide(), &w);
        on.push(t);
        r_on = r;
    }
    println!("requests {n}, runs {runs}, reports off {r_off} on {r_on}");
    println!(
        "off: {:.0} ns per request (runs {off:.0?})",
        median(off.clone())
    );
    println!(
        "on:  {:.0} ns per request (runs {on:.0?})",
        median(on.clone())
    );
    println!("added: {:.0} ns per request", median(on) - median(off));
}
