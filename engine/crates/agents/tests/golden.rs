//! Behaviour fingerprints of three fixed runs. A change to the simulation that
//! alters any event shows up here; when the change is intended, the expected
//! values are updated in the same commit. The values were produced by the
//! command or configuration named in each test.

use sentinel_agents::sim::{run, SimConfig, ADAPTIVE_ID, INFORMED_ID, MM_ID, NOISE_ID, SPOOFER_ID};

#[derive(Debug, PartialEq)]
struct Fingerprint {
    events: u64,
    trades: u64,
    placed: Vec<u64>,
    cancels: Vec<u64>,
    mm_bid_fills: u64,
    mm_ask_fills: u64,
    mm_pnl: f64,
    mm_effective_spread: f64,
    mm_adverse_selection: f64,
    mm_max_abs_inventory: u64,
    mm_max_quote_distance: f64,
    final_best_bid: Option<i64>,
    final_best_ask: Option<i64>,
}

// A test helper: clippy's test exemption covers only `#[test]` functions here.
#[allow(clippy::expect_used)]
fn fingerprint(cfg: &SimConfig, agents: &[u32]) -> Fingerprint {
    let r = run(cfg);
    let mm = r.mm.as_ref().expect("market maker present");
    let get = |f: fn(&sentinel_agents::sim::AgentStats) -> u64| {
        agents
            .iter()
            .map(|&id| r.stats.agent(id).map_or(0, f))
            .collect()
    };
    Fingerprint {
        events: r.stats.events,
        trades: r.stats.trades,
        placed: get(|a| a.orders_placed),
        cancels: get(|a| a.cancels),
        mm_bid_fills: mm.bid_fills,
        mm_ask_fills: mm.ask_fills,
        mm_pnl: mm.pnl,
        mm_effective_spread: mm.markout.effective_spread,
        mm_adverse_selection: mm.markout.adverse_selection,
        mm_max_abs_inventory: mm.inventory_risk.max_abs,
        mm_max_quote_distance: mm.max_quote_distance,
        final_best_bid: r.final_best_bid,
        final_best_ask: r.final_best_ask,
    }
}

/// `sentinel-sim run --seed 42 --steps 2000 --strength 10`
#[test]
fn standard_run_fingerprint() {
    let cfg = SimConfig::standard(42, 2000).with_trust_modifier(10.0);
    let got = fingerprint(&cfg, &[NOISE_ID, INFORMED_ID, SPOOFER_ID, MM_ID]);
    let expected = Fingerprint {
        events: 2000,
        trades: 242,
        placed: vec![186, 77, 180, 2600],
        cancels: vec![104, 41, 101, 2479],
        mm_bid_fills: 60,
        mm_ask_fills: 59,
        mm_pnl: -66.0,
        mm_effective_spread: 97.5,
        mm_adverse_selection: 164.5,
        mm_max_abs_inventory: 6,
        mm_max_quote_distance: 14.5,
        final_best_bid: Some(99990),
        final_best_ask: Some(99992),
    };
    assert_eq!(got, expected);
}

/// `sentinel-sim run --adaptive --seed 42 --steps 2000 --strength 0`
#[test]
fn adaptive_run_fingerprint() {
    let cfg = SimConfig::adaptive(42, 2000);
    let got = fingerprint(&cfg, &[ADAPTIVE_ID, MM_ID]);
    let expected = Fingerprint {
        events: 2000,
        trades: 137,
        placed: vec![111, 1902],
        cancels: vec![95, 1863],
        mm_bid_fills: 27,
        mm_ask_fills: 10,
        mm_pnl: -169.5,
        mm_effective_spread: 30.0,
        mm_adverse_selection: 86.5,
        mm_max_abs_inventory: 17,
        mm_max_quote_distance: 12.0,
        final_best_bid: Some(99988),
        final_best_ask: Some(99989),
    };
    assert_eq!(got, expected);
}

/// The market whose honest depth is informative: 3.59 resting orders per second
/// from people who observe the value (docs/informative-depth.md).
#[test]
fn informative_run_fingerprint() {
    let mut cfg = SimConfig::standard(42, 2000);
    if let Some(noise) = cfg.noise.as_mut() {
        noise.informed_quote_rate = 3.59;
    }
    let got = fingerprint(&cfg, &[NOISE_ID, INFORMED_ID, SPOOFER_ID, MM_ID]);
    let expected = Fingerprint {
        events: 2000,
        trades: 201,
        placed: vec![447, 60, 126, 1868],
        cancels: vec![337, 16, 73, 1813],
        mm_bid_fills: 28,
        mm_ask_fills: 25,
        mm_pnl: -101.5,
        mm_effective_spread: 36.5,
        mm_adverse_selection: 57.5,
        mm_max_abs_inventory: 11,
        mm_max_quote_distance: 7.0,
        final_best_bid: Some(99987),
        final_best_ask: Some(99988),
    };
    assert_eq!(got, expected);
}
