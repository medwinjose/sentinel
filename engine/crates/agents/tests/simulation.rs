//! Tests of the simulation runner. Each regression test names the loop defect
//! it guards against. They check mechanics and counts, never whether the trust
//! modifier helps.

use sentinel_agents::sim::{
    regimes, run, Exchange, SimConfig, ADAPTIVE_ID, INFORMED_ID, MM_ID, NOISE_ID, SPOOFER_ID,
};
use sentinel_core::order::{order_id, Order, Side};

fn order(agent: u32, seq: u64, side: Side, price: i64, quantity: u64) -> Order {
    Order {
        id: order_id(agent, seq),
        agent_id: agent,
        side,
        price,
        quantity,
        timestamp: seq,
    }
}

/// A resting bid below the best bid that is filled by an incoming ask must be
/// recorded as a bid fill: the maker's side is the opposite of the incoming
/// order's side, not something inferred from the trade price.
#[test]
fn resting_fill_side_is_opposite_of_incoming_side() {
    let mut ex = Exchange::new();
    ex.place(order(NOISE_ID, 1, Side::Bid, 100, 1)).unwrap();
    ex.place(order(MM_ID, 1, Side::Bid, 99, 1)).unwrap();
    let fills = ex.place(order(SPOOFER_ID, 1, Side::Ask, 99, 2)).unwrap();

    let mm_fill = fills
        .iter()
        .find(|f| f.agent_id == MM_ID)
        .expect("the market maker's bid trades");
    assert_eq!(mm_fill.price, 99);
    assert_eq!(mm_fill.side, Side::Bid);
    assert!(mm_fill.maker);
    assert!(mm_fill.order_done);
    assert_eq!(mm_fill.counterparty, SPOOFER_ID);

    let taker_fills: Vec<_> = fills.iter().filter(|f| !f.maker).collect();
    assert_eq!(taker_fills.len(), 2);
    assert!(taker_fills
        .iter()
        .all(|f| f.agent_id == SPOOFER_ID && f.side == Side::Ask));
    assert!(taker_fills[1].order_done && !taker_fills[0].order_done);
}

/// Ownership comes from the order, whatever its id.
#[test]
fn fill_owner_is_read_from_the_order() {
    let mut ex = Exchange::new();
    // An id in the range the old loop treated as the market maker's.
    let mut resting = order(NOISE_ID, 1, Side::Ask, 100, 5);
    resting.id = 40_000;
    ex.place(resting).unwrap();
    let fills = ex.place(order(INFORMED_ID, 1, Side::Bid, 100, 5)).unwrap();
    assert_eq!(fills[0].agent_id, NOISE_ID);
    assert_eq!(fills[1].agent_id, INFORMED_ID);
}

/// Every agent's order ids carry its own agent id and never overlap another
/// agent's, however many orders it sends (the old scheme gave each agent a
/// range 10,000 wide, so long runs reused ids).
#[test]
fn order_ids_carry_owner_and_never_collide() {
    use rand::rngs::StdRng;
    use rand::SeedableRng;
    use sentinel_agents::action::AgentAction;
    use sentinel_agents::hawkes::HawkesSimulator;
    use sentinel_agents::informed_trader::InformedTrader;
    use sentinel_agents::noise_trader::NoiseTrader;
    use sentinel_core::book::OrderBook;
    use std::collections::HashSet;

    let book = OrderBook::new();
    let mut rng = StdRng::seed_from_u64(1);
    let mut noise = NoiseTrader::new(
        HawkesSimulator::new(1.0, 0.5, 1.5),
        0.5,
        0.2,
        10,
        50,
        NOISE_ID,
    );
    let mut informed = InformedTrader::new(
        HawkesSimulator::new(1.0, 0.5, 1.5),
        30_000,
        0.0,
        10,
        50,
        INFORMED_ID,
        &mut rng,
    );
    let mut seen = HashSet::new();
    for _ in 0..25_000 {
        for action in [
            noise.pop_action(&mut rng, &book),
            informed.pop_action(&mut rng, &book),
        ]
        .into_iter()
        .flatten()
        {
            if let AgentAction::PlaceOrder(o) = action {
                assert_eq!(
                    o.id >> 40,
                    o.agent_id as u64,
                    "id {} of agent {}",
                    o.id,
                    o.agent_id
                );
                assert!(seen.insert(o.id), "id {} reused", o.id);
            }
        }
    }
    assert!(seen.len() > 40_000);
}

/// The regime setting for γ reaches γ and the one for κ reaches κ.
#[test]
fn regime_sets_gamma_and_kappa() {
    for regime in regimes() {
        let r = run(&regime.config(7, 200, 0.0));
        let mm = r.mm.expect("market maker present");
        assert_eq!(mm.gamma, regime.mm_gamma, "{}", regime.name);
        assert_eq!(mm.kappa, regime.mm_kappa, "{}", regime.name);
    }
}

/// Fills of resting orders reach the trust scorer, not only fills of incoming orders.
#[test]
fn resting_fills_reach_the_trust_scorer() {
    let r = run(&SimConfig::standard(42, 5000));
    let scored_maker: u64 = [NOISE_ID, INFORMED_ID, SPOOFER_ID]
        .iter()
        .filter_map(|&id| r.stats.agent(id))
        .map(|a| a.maker_fills)
        .sum();
    assert!(scored_maker > 0);
    assert_eq!(r.stats.scored_maker_fills, scored_maker);
}

/// The market maker's resting bid can be filled: its cancel and replace happen
/// at one event time, so a new bid is not cancelled the moment it is placed.
#[test]
fn market_maker_is_filled_on_both_sides() {
    for seed in [100, 101, 102] {
        let r = run(&SimConfig::standard(seed, 5000));
        let mm = r.mm.expect("market maker present");
        assert!(mm.bid_fills > 0, "seed {seed}: no bid fills");
        assert!(mm.ask_fills > 0, "seed {seed}: no ask fills");
    }
}

/// No order is rejected: ids are unique across agents and the market maker
/// does not quote at a price of zero or below. Med_Vol seed 101 is a run in
/// which the old loop sent 17 bids at a negative price.
#[test]
fn no_orders_are_rejected() {
    let med = regimes()[1];
    let r = run(&med.config(101, 5000, 0.0));
    assert_eq!(r.stats.total_rejected(), 0);

    let long = run(&SimConfig::standard(3, 60_000));
    assert_eq!(long.stats.total_rejected(), 0);
    assert!(long.stats.agent(NOISE_ID).map_or(0, |a| a.orders_placed) > 1_000);
}

/// The adaptive spoofer faces a market maker that quotes, and trades with it.
#[test]
fn adaptive_spoofer_faces_a_quoting_market_maker() {
    let r = run(&SimConfig::adaptive_vs_mm(42, 5000));
    let mm = r.mm.expect("market maker present");
    assert!(mm.quotes_placed > 0);
    let with_adaptive = mm
        .fills_by_counterparty
        .iter()
        .find(|(id, _)| *id == ADAPTIVE_ID)
        .map_or(0, |(_, n)| *n);
    assert!(
        with_adaptive > 0,
        "no trade between the adaptive spoofer and the market maker"
    );
    assert!(r.adaptive_q_updates > 0);
}

/// Training carries the Q-table from one run to the next.
#[test]
fn adaptive_spoofer_training_carries_q_table() {
    let mut q = None;
    let mut updates = 0;
    for episode in 0..5 {
        let mut cfg = SimConfig::adaptive_vs_mm(1_000 + episode, 1_000);
        cfg.adaptive_q_table = q.take();
        let r = run(&cfg);
        updates += r.adaptive_q_updates;
        q = r.adaptive_q_table;
    }
    let q = q.expect("q-table returned");
    assert!(!q.is_empty());
    assert!(q.values().flatten().any(|v| *v != 0.0));
    assert!(updates > 0);
}

/// The trust score feeds γ: with s = 0, γ_eff equals γ; with s = 10 and trust
/// below one, it is larger. Both runs are complete and quote on both sides.
#[test]
fn ablation_pair_differs_only_through_gamma() {
    let base = run(&SimConfig::standard(42, 5000));
    let modified = run(&SimConfig::standard(42, 5000).with_trust_modifier(10.0));
    let (b, m) = (base.mm.unwrap(), modified.mm.unwrap());
    assert!((b.mean_effective_gamma - b.gamma).abs() < 1e-12);
    // A clear margin: summing γ many times alone moves the mean by about 1e-15.
    assert!(
        m.mean_effective_gamma > m.gamma * 1.05,
        "mean effective gamma {} vs gamma {}",
        m.mean_effective_gamma,
        m.gamma
    );
    assert!(modified.trust_scores.iter().any(|(_, t)| *t < 1.0));
    for mm in [&b, &m] {
        assert!(mm.bid_fills > 0 && mm.ask_fills > 0);
    }
    assert_eq!(base.stats.events, 5000);
    assert_eq!(modified.stats.events, 5000);
}

/// The same configuration gives the same result; another seed does not.
#[test]
fn runs_are_deterministic() {
    let cfg = SimConfig::standard(9, 3000).with_trust_modifier(10.0);
    assert_eq!(run(&cfg), run(&cfg));
    assert_ne!(
        run(&cfg),
        run(&SimConfig {
            seed: 10,
            ..cfg.clone()
        })
    );
}

/// The spoofer cancels most of what it places.
#[test]
fn spoofer_cancels_most_orders() {
    let mut cfg = SimConfig::standard(42, 1000);
    cfg.mm = None;
    let r = run(&cfg);
    let s = r.stats.agent(SPOOFER_ID).expect("spoofer acted");
    assert!(s.orders_placed > 0);
    assert!(s.cancels as f64 > s.orders_placed as f64 * 0.5);
}

/// The market maker's quotes stay near the mid and it does not move the price.
/// Criteria written before the first run of the corrected market maker
/// (standard configuration, seeds 42, 100, 101 and 102, 5,000 events, s = 0 and
/// s = 10): every quote within 50 ticks of the mid when placed; median distance
/// at most 10 ticks; |inventory| reaches 2 lots; the final mid within 2,000
/// ticks of 100,000; no clamp binds. Before the fix the quotes reached
/// thousands of ticks and the mid moved from 100,000 to 153,674.5 in 2,000 events.
#[test]
fn market_maker_quotes_stay_near_the_mid() {
    for seed in [42, 100, 101, 102] {
        for strength in [0.0, 10.0] {
            let r = run(&SimConfig::standard(seed, 5000).with_trust_modifier(strength));
            let mm = r.mm.expect("market maker present");
            let at = format!("seed {seed} s = {strength}");
            assert!(
                mm.max_quote_distance <= 50.0,
                "{at}: {}",
                mm.max_quote_distance
            );
            assert!(mm.median_quote_distance <= 10, "{at}");
            assert!(mm.inventory_risk.max_abs >= 2, "{at}");
            assert!(
                (r.final_mid - 100_000.0).abs() <= 2_000.0,
                "{at}: {}",
                r.final_mid
            );
            assert_eq!((mm.spread_clamped, mm.shift_clamped), (0, 0), "{at}");
        }
    }
}

/// The execution metrics agree with each other and with the market maker's
/// own cash in a full run: ES over matured fills = RS + AS, P&L = ES +
/// revaluation at the final mid, every fill is counted once, and with
/// post-only quotes every fill is of a resting quote.
#[test]
fn execution_metrics_are_consistent_in_a_run() {
    for strength in [0.0, 10.0] {
        let r = run(&SimConfig::standard(42, 5000).with_trust_modifier(strength));
        let mm = r.mm.expect("market maker present");
        let k = mm.markout;
        assert!(k.fills > 50, "{} fills", k.fills);
        assert_eq!(k.fills, mm.bid_fills + mm.ask_fills);
        assert_eq!(k.matured_fills + k.censored_fills, k.fills);
        assert_eq!(mm.taker_fills, 0);
        assert_eq!(mm.maker_fills, k.fills);
        assert!(
            (k.effective_spread_matured - (k.realised_spread + k.adverse_selection)).abs() < 1e-6
        );
        // Cash and inventory are summed in a different order from the metrics;
        // the totals are around 1e7 ticks x lots, so allow rounding of 1e-6.
        assert!(
            (mm.pnl - (k.effective_spread + k.inventory_revaluation)).abs() < 1e-6,
            "pnl {} vs {}",
            mm.pnl,
            k.effective_spread + k.inventory_revaluation
        );
        assert_eq!(k.horizon, 5.0);
    }
}
