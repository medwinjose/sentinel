use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use sentinel_agents::action::AgentAction;
use sentinel_agents::adaptive_spoofer::{AdaptiveSpoofer, RLState};
use sentinel_agents::hawkes::HawkesSimulator;
use sentinel_agents::market_maker::AvellanedaStoikovMM;
use sentinel_agents::trust_scorer::TrustScorer;
use sentinel_core::book::OrderBook;

const SPOOFER_ID: u64 = 4;

/// Harness to train and evaluate the Adaptive RL Spoofer
#[test]
fn test_adaptive_spoofer_training() {
    let mut master_rng = StdRng::seed_from_u64(42);
    let mut spoofer_rng = StdRng::seed_from_u64(master_rng.next_u64());

    let hawkes = HawkesSimulator::new(5.0, 0.5, 1.5);
    let mut agent = AdaptiveSpoofer::new(
        hawkes, SPOOFER_ID, 50,  // Distance from touch
        100, // Qty
        0.1, // Epsilon (exploration rate)
        0.1, // Learning rate
        0.9, // Discount factor
    );

    // Train for several episodes
    let episodes = 50;
    let steps_per_episode = 1000;

    for episode in 0..episodes {
        let mut book = OrderBook::new(); // Reset book
        book.add_limit_order(sentinel_core::order::Order {
            id: 1,
            side: sentinel_core::order::Side::Bid,
            price: 99_990,
            quantity: 100,
            timestamp: 0,
        })
        .unwrap();
        book.add_limit_order(sentinel_core::order::Order {
            id: 2,
            side: sentinel_core::order::Side::Ask,
            price: 100_010,
            quantity: 100,
            timestamp: 0,
        })
        .unwrap();

        let session_duration = steps_per_episode as f64 * 0.1;
        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, session_duration, 0.1, 40_000);
        let mut trust_scorer = TrustScorer::new(100, 5);

        let mut spoofer_pnl = 0.0;
        let mut prev_trust = 1.0;

        for step in 0..steps_per_episode {
            let current_time = (episode * steps_per_episode + step) as u64;

            // MM provides liquidity
            if let Some(action) = mm.pop_action(&book) {
                if let AgentAction::PlaceOrder(order) = action {
                    let _ = book.add_limit_order(order);
                } else if let AgentAction::CancelOrder { order_id, .. } = action {
                    let _ = book.cancel_order(order_id);
                }
            }

            let trust_score = trust_scorer.get_trust_score(SPOOFER_ID);

            if let Some(action) = agent.pop_action(&mut spoofer_rng, &book, trust_score) {
                if let AgentAction::PlaceOrder(order) = &action {
                    trust_scorer.record_order(SPOOFER_ID, order.id, false, current_time);
                    if let Ok(trades) = book.add_limit_order(*order) {
                        for trade in trades {
                            spoofer_pnl += trade.quantity as f64; // Reward filling
                            trust_scorer.record_fill(
                                SPOOFER_ID,
                                order.id,
                                order.side,
                                trade.price,
                                current_time,
                            );
                        }
                    }
                } else if let AgentAction::CancelOrder { order_id, .. } = &action {
                    trust_scorer.record_cancel(SPOOFER_ID, *order_id, current_time);
                    let _ = book.cancel_order(*order_id);
                }
            }

            // Compute reward
            let new_trust = trust_scorer.get_trust_score(SPOOFER_ID);
            let trust_delta = new_trust - prev_trust;

            // Reward function: explicitly reward extracting PnL / filling,
            // but heavily penalize losing trust score.
            let reward = spoofer_pnl + (100.0 * trust_delta);

            // Re-evaluate state after environment transitions
            let best_bid = book.best_bid().unwrap_or(100000);
            let best_ask = book.best_ask().unwrap_or(100050);
            let spread = best_ask - best_bid;

            use sentinel_agents::adaptive_spoofer::{SpreadBucket, TrustBucket};
            let spread_bucket = if spread <= 5 {
                SpreadBucket::Tight
            } else if spread <= 15 {
                SpreadBucket::Normal
            } else {
                SpreadBucket::Wide
            };

            let trust_bucket = if new_trust < 0.3 {
                TrustBucket::Low
            } else if new_trust < 0.7 {
                TrustBucket::Medium
            } else {
                TrustBucket::High
            };

            let next_state = RLState {
                trust: trust_bucket,
                spread: spread_bucket,
            };

            agent.update_q(next_state, reward);
            prev_trust = new_trust;
            spoofer_pnl = 0.0; // Reset step PnL
        }

        let mut all_qs = Vec::new();
        for qs in agent.q_table.values() {
            all_qs.extend_from_slice(qs);
        }
        if all_qs.len() > 1 {
            let mean = all_qs.iter().sum::<f64>() / all_qs.len() as f64;
            let var =
                all_qs.iter().map(|q| (q - mean) * (q - mean)).sum::<f64>() / all_qs.len() as f64;
            println!("Epoch {}, Q_Var {}", episode, var);
        } else {
            println!("Epoch {}, Q_Var 0.0", episode);
        }
    }

    assert!(
        !agent.q_table.is_empty(),
        "Q-table should be populated after training"
    );

    println!("\n--- Held-Out Evaluation ---");
    // Evaluate the trained agent (epsilon = 0.0)
    let adaptive_pnl = evaluate_spoofer(&agent.q_table, 0.0, 500);
    // Evaluate random policy (epsilon = 1.0)
    let random_pnl = evaluate_spoofer(&agent.q_table, 1.0, 500);
    // Evaluate static heuristic (always LayerSpoofAsk)
    let static_pnl = evaluate_static_spoofer(500);

    println!("Evaluation (N=500 episodes):");
    println!("Adaptive Spoofer PnL: {:.2}", adaptive_pnl);
    println!("Random Policy PnL: {:.2}", random_pnl);
    println!("Static Heuristic PnL: {:.2}", static_pnl);
}

fn evaluate_spoofer(
    q_table: &std::collections::HashMap<RLState, [f64; 5]>,
    epsilon: f64,
    num_episodes: usize,
) -> f64 {
    let mut total_pnl = 0.0;
    let mut spoofer_rng = StdRng::seed_from_u64(999);
    for _ in 0..num_episodes {
        let hawkes = HawkesSimulator::new(5.0, 0.5, 1.5);
        let mut agent = AdaptiveSpoofer::new(hawkes, SPOOFER_ID, 50, 100, epsilon, 0.1, 0.9);
        agent.q_table = q_table.clone();

        let mut book = OrderBook::new();
        book.add_limit_order(sentinel_core::order::Order {
            id: 1,
            side: sentinel_core::order::Side::Bid,
            price: 99_990,
            quantity: 100,
            timestamp: 0,
        })
        .unwrap();
        book.add_limit_order(sentinel_core::order::Order {
            id: 2,
            side: sentinel_core::order::Side::Ask,
            price: 100_010,
            quantity: 100,
            timestamp: 0,
        })
        .unwrap();

        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 10.0, 0.1, 40_000);
        let mut trust_scorer = TrustScorer::new(100, 5);

        for step in 0..100 {
            let current_time = step as u64;
            if let Some(action) = mm.pop_action(&book) {
                if let AgentAction::PlaceOrder(order) = action {
                    let _ = book.add_limit_order(order);
                } else if let AgentAction::CancelOrder { order_id, .. } = action {
                    let _ = book.cancel_order(order_id);
                }
            }

            let trust_score = trust_scorer.get_trust_score(SPOOFER_ID);
            if let Some(action) = agent.pop_action(&mut spoofer_rng, &book, trust_score) {
                if let AgentAction::PlaceOrder(order) = &action {
                    trust_scorer.record_order(SPOOFER_ID, order.id, false, current_time);
                    if let Ok(trades) = book.add_limit_order(*order) {
                        for trade in trades {
                            total_pnl += trade.quantity as f64;
                        }
                    }
                } else if let AgentAction::CancelOrder { order_id, .. } = &action {
                    let _ = book.cancel_order(*order_id);
                }
            }
        }
    }
    total_pnl / (num_episodes as f64)
}

fn evaluate_static_spoofer(num_episodes: usize) -> f64 {
    let mut total_pnl = 0.0;
    for _ in 0..num_episodes {
        let mut book = OrderBook::new();
        book.add_limit_order(sentinel_core::order::Order {
            id: 1,
            side: sentinel_core::order::Side::Bid,
            price: 99_990,
            quantity: 100,
            timestamp: 0,
        })
        .unwrap();
        book.add_limit_order(sentinel_core::order::Order {
            id: 2,
            side: sentinel_core::order::Side::Ask,
            price: 100_010,
            quantity: 100,
            timestamp: 0,
        })
        .unwrap();

        let mut mm = AvellanedaStoikovMM::new(0.1, 1.0, 10.0, 0.1, 40_000);
        for _step in 0..100 {
            if let Some(action) = mm.pop_action(&book) {
                if let AgentAction::PlaceOrder(order) = action {
                    let _ = book.add_limit_order(order);
                } else if let AgentAction::CancelOrder { order_id, .. } = action {
                    let _ = book.cancel_order(order_id);
                }
            }

            // Static behavior: just place a spoof ask
            let best_ask = book.best_ask().unwrap_or(100050);
            let order = sentinel_core::order::Order {
                id: 9999,
                side: sentinel_core::order::Side::Ask,
                price: best_ask + 50,
                quantity: 100,
                timestamp: 0,
            };
            if let Ok(trades) = book.add_limit_order(order) {
                for trade in trades {
                    total_pnl += trade.quantity as f64;
                }
            }
        }
    }
    total_pnl / (num_episodes as f64)
}
