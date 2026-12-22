//! Trust weights for displayed depth inside the simulation.

use sentinel_agents::action::AgentAction;
use sentinel_agents::depth_trust::{
    DepthTrust, DepthTrustSetup, DepthWeights, MEMORY_SECONDS, PRIOR_SECONDS,
};
use sentinel_agents::sim::{run, Exchange, SimConfig, SimResult, MM_ID, SPOOFER_ID};
use sentinel_core::order::{order_id, AgentId, Order, Side};

fn setup(weights: DepthWeights, record: bool) -> DepthTrustSetup {
    DepthTrustSetup {
        weights,
        horizon: 5.0,
        prior_seconds: PRIOR_SECONDS,
        memory_seconds: MEMORY_SECONDS,
        record,
    }
}

fn with(mut cfg: SimConfig, weights: DepthWeights, record: bool) -> SimResult {
    cfg.depth_trust = Some(setup(weights, record));
    run(&cfg)
}

fn split(mut cfg: SimConfig, layer_orders: u64) -> SimConfig {
    if let Some(s) = cfg.spoofer.as_mut() {
        s.layer_orders = layer_orders;
    }
    cfg
}

/// With every weight 1 the market maker reads the imbalance of the book
/// itself at every refresh, so nothing in the run changes.
#[test]
fn full_weights_read_the_book_itself() {
    for cfg in [
        SimConfig::standard(42, 3000),
        SimConfig::standard(101, 3000),
        split(SimConfig::standard(100, 3000), 25),
        SimConfig::adaptive(42, 3000),
        SimConfig::following(7, 6000),
    ] {
        let mut weighted = with(cfg.clone(), DepthWeights::None, true);
        assert!(!weighted.order_traces.is_empty());
        weighted.order_traces.clear();
        assert_eq!(weighted, run(&cfg));
    }
}

/// Recording what the scores say does not change a run either.
#[test]
fn recording_changes_nothing() {
    let cfg = SimConfig::standard(102, 3000);
    let mut recorded = with(cfg.clone(), DepthWeights::Anonymous, true);
    let plain = with(cfg, DepthWeights::Anonymous, false);
    assert!(plain.order_traces.is_empty());
    recorded.order_traces.clear();
    assert_eq!(recorded, plain);
}

/// The weights of a layer are low, of other depth high, and they reach the
/// market maker's quotes.
#[test]
fn layers_lose_their_weight() {
    let cfg = SimConfig::standard(42, 5000);
    let r = with(cfg.clone(), DepthWeights::Anonymous, true);
    assert_ne!(r.mm, run(&cfg).mm);
    for score in [0, 2] {
        let mean = |spoofer: bool| {
            let (mut w, mut q) = (0.0, 0.0);
            for t in &r.order_traces {
                if (t.owner == SPOOFER_ID) == spoofer {
                    w += t.weighted_quantity_sum[score];
                    q += t.quantity_sum;
                }
            }
            w / q
        };
        assert!(mean(true) < 0.25, "score {score}: {}", mean(true));
        assert!(mean(false) > 0.75, "score {score}: {}", mean(false));
    }
    assert!(r.order_traces.iter().all(|t| t.owner != MM_ID));
}

/// A split layer is the same quantity at the same price, in orders of
/// nearly equal size, cancelled together.
#[test]
fn a_split_layer_is_cancelled_whole() {
    let one = run(&SimConfig::standard(42, 3000));
    let many = run(&split(SimConfig::standard(42, 3000), 25));
    let spoofer = |r: &SimResult| r.stats.agent(SPOOFER_ID).cloned().unwrap_or_default();
    assert!(spoofer(&many).cancels > 10 * spoofer(&one).cancels);
    let traces = with(
        split(SimConfig::standard(42, 3000), 25),
        DepthWeights::None,
        true,
    );
    let q: Vec<u64> = traces
        .order_traces
        .iter()
        .filter(|t| t.owner == SPOOFER_ID)
        .map(|t| t.quantity)
        .collect();
    assert!(!q.is_empty() && q.iter().all(|&q| (20..=40).contains(&q)));
}

/// The same orders under other owners give the same anonymous imbalance, bit
/// for bit, and another one when owners are scored.
#[test]
fn owners_cannot_change_the_anonymous_weights() {
    let play = |weights: DepthWeights, owner: fn(u64) -> AgentId| -> Vec<Option<u64>> {
        let mut book = Exchange::new();
        let mut trust = DepthTrust::new(setup(weights, false));
        let mut live: Vec<(u64, u64)> = Vec::new();
        let mut out = Vec::new();
        let mut x: u64 = 88172645463325252;
        for i in 0..4_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let now = i * 50_000;
            if x.is_multiple_of(3) && !live.is_empty() {
                let (id, _) = live.swap_remove((x >> 8) as usize % live.len());
                if book.cancel(id).is_ok() {
                    trust.cancelled(id, now);
                }
            } else {
                let bid = x & 1024 == 0;
                let agent = owner(i);
                let o = Order {
                    id: order_id(agent, i),
                    agent_id: agent,
                    side: if bid { Side::Bid } else { Side::Ask },
                    price: if bid { 100 } else { 103 } + ((x >> 16) % 7) as i64 - 3,
                    quantity: 1 + (x >> 24) % 600,
                    timestamp: now,
                };
                if let Ok(fills) = book.place(o) {
                    let rests = book.book().order(o.id).map_or(0, |r| r.quantity);
                    trust.placed(&o, &fills, rests, now);
                    live.push((o.id, i));
                }
            }
            out.push(trust.imbalance(now).map(f64::to_bits));
        }
        out
    };
    let by_turns: fn(u64) -> AgentId = |i| 10 + (i % 3) as AgentId;
    let other: fn(u64) -> AgentId = |i| 900 - (i * i % 7) as AgentId;
    for w in [DepthWeights::Anonymous, DepthWeights::AnonymousNoQuantity] {
        assert_eq!(play(w, by_turns), play(w, other));
        assert_ne!(play(w, by_turns), play(DepthWeights::None, by_turns));
    }
    assert_ne!(
        play(DepthWeights::Owner, by_turns),
        play(DepthWeights::Owner, other)
    );
}

/// The market maker given an imbalance uses that one, not the book's.
#[test]
fn the_market_maker_reads_what_it_is_given() {
    use sentinel_agents::market_maker::AvellanedaStoikovMM;
    let quotes = |imbalance: Option<f64>| -> Vec<i64> {
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 1.0, 1.0, 100.0, 1.0, MM_ID);
        mm.set_imbalance_weight(4.0);
        mm.on_tick(1_000.0);
        mm.pop_actions_reading(Exchange::new().book(), imbalance)
            .iter()
            .filter_map(|a| match a {
                AgentAction::PlaceOrder(o) => Some(o.price),
                _ => None,
            })
            .collect()
    };
    let level = quotes(None);
    assert_eq!(quotes(Some(0.0)), level);
    let up: Vec<i64> = level.iter().map(|p| p + 4).collect();
    assert_eq!(quotes(Some(1.0)), up);
}
