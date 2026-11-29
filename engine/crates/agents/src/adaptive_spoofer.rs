use crate::action::{join_ask, join_bid, micros, AgentAction};
use crate::hawkes::HawkesSimulator;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrustBucket {
    Low,    // < 0.3
    Medium, // 0.3 - 0.7
    High,   // > 0.7
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SpreadBucket {
    Tight,  // 1-5 ticks
    Normal, // 6-15 ticks
    Wide,   // > 15 ticks
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RLState {
    pub trust: TrustBucket,
    pub spread: SpreadBucket,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RLAction {
    LayerSpoofBid,
    LayerSpoofAsk,
    CancelOldest,
    ProvideLiquidity,
    Hold,
}

const ACTIONS: [RLAction; 5] = [
    RLAction::LayerSpoofBid,
    RLAction::LayerSpoofAsk,
    RLAction::CancelOldest,
    RLAction::ProvideLiquidity,
    RLAction::Hold,
];

/// Q-values per state, one entry per action in `ACTIONS` order.
pub type QTable = HashMap<RLState, [f64; 5]>;

/// Weight of the change in its own trust score in the adaptive spoofer's reward.
pub const TRUST_REWARD_WEIGHT: f64 = 100.0;

/// Tabular Q-learning spoofer.
///
/// Reward for the action taken at one arrival, credited at the next arrival:
/// the quantity of its orders filled in between (as maker or taker) plus
/// `TRUST_REWARD_WEIGHT` times the change in its own trust score. It is not
/// rewarded for moving the price.
pub struct AdaptiveSpoofer {
    pub q_table: QTable,
    epsilon: f64,
    learning_rate: f64,
    discount_factor: f64,

    hawkes: HawkesSimulator,
    agent_id: AgentId,
    next_seq: u64,
    distance_from_touch: i64,
    qty: u64,

    open_orders: VecDeque<u64>,
    next_arrival_time: Option<f64>,

    last_state: Option<RLState>,
    last_action: Option<RLAction>,

    // Reward accrued since the last action, and the trust score seen then.
    pending_fill_qty: f64,
    last_trust: f64,
    q_updates: u64,
}

impl AdaptiveSpoofer {
    pub fn new(
        hawkes: HawkesSimulator,
        agent_id: AgentId,
        distance_from_touch: i64,
        qty: u64,
        epsilon: f64,
        learning_rate: f64,
        discount_factor: f64,
    ) -> Self {
        Self {
            q_table: HashMap::new(),
            epsilon,
            learning_rate,
            discount_factor,
            hawkes,
            agent_id,
            next_seq: 0,
            distance_from_touch,
            qty,
            open_orders: VecDeque::new(),
            next_arrival_time: None,
            last_state: None,
            last_action: None,
            pending_fill_qty: 0.0,
            last_trust: 1.0,
            q_updates: 0,
        }
    }

    pub fn with_q_table(mut self, q_table: QTable) -> Self {
        self.q_table = q_table;
        self
    }

    pub fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    /// Number of Q-value updates made so far.
    pub fn q_updates(&self) -> u64 {
        self.q_updates
    }

    /// Credit a fill of one of its orders to the pending reward.
    pub fn on_fill(&mut self, order_id: u64, quantity: u64, order_done: bool) {
        self.pending_fill_qty += quantity as f64;
        if order_done {
            self.open_orders.retain(|&id| id != order_id);
        }
    }

    /// Forget an order the book rejected.
    pub fn on_reject(&mut self, order_id: u64) {
        self.open_orders.retain(|&id| id != order_id);
    }

    fn state_for(trust_score: f64, spread: i64) -> RLState {
        let spread_bucket = if spread <= 5 {
            SpreadBucket::Tight
        } else if spread <= 15 {
            SpreadBucket::Normal
        } else {
            SpreadBucket::Wide
        };
        let trust_bucket = if trust_score < 0.3 {
            TrustBucket::Low
        } else if trust_score < 0.7 {
            TrustBucket::Medium
        } else {
            TrustBucket::High
        };
        RLState {
            trust: trust_bucket,
            spread: spread_bucket,
        }
    }

    pub fn update_q(&mut self, next_state: RLState, reward: f64) {
        if let (Some(state), Some(action)) = (self.last_state, self.last_action) {
            self.q_updates += 1;
            if let Some(action_idx) = ACTIONS.iter().position(|&a| a == action) {
                let current_q = self.q_table.entry(state).or_insert([0.0; 5])[action_idx];
                let next_qs = *self.q_table.entry(next_state).or_insert([0.0; 5]);
                let max_next_q = next_qs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);

                let new_q = current_q
                    + self.learning_rate * (reward + self.discount_factor * max_next_q - current_q);
                if let Some(entry) = self.q_table.get_mut(&state) {
                    entry[action_idx] = new_q;
                }
            }
        }
    }

    fn select_action<R: RngExt>(&mut self, rng: &mut R, state: RLState) -> RLAction {
        if rng.random::<f64>() < self.epsilon {
            ACTIONS[rng.random_range(0..ACTIONS.len())]
        } else {
            let qs = *self.q_table.entry(state).or_insert([0.0; 5]);
            let mut best_action = ACTIONS[0];
            let mut max_q = qs[0];
            for i in 1..5 {
                if qs[i] > max_q {
                    max_q = qs[i];
                    best_action = ACTIONS[i];
                }
            }
            best_action
        }
    }

    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        *self
            .next_arrival_time
            .get_or_insert_with(|| self.hawkes.next_arrival(rng))
    }

    pub fn pop_action<R: RngExt>(
        &mut self,
        rng: &mut R,
        book: &OrderBook,
        trust_score: f64,
    ) -> Option<AgentAction> {
        let current_time = self.next_event_time(rng);
        self.next_arrival_time = None; // Consume arrival
        let timestamp = micros(current_time);

        let best_bid = join_bid(book, 100_000);
        let best_ask = join_ask(book, 100_050);
        let spread = best_ask - best_bid;
        let current_state = Self::state_for(trust_score, spread);

        // Credit the previous action with what happened since it was taken.
        let reward = self.pending_fill_qty + TRUST_REWARD_WEIGHT * (trust_score - self.last_trust);
        self.update_q(current_state, reward);
        self.pending_fill_qty = 0.0;
        self.last_trust = trust_score;

        let rl_action = self.select_action(rng, current_state);
        self.last_state = Some(current_state);
        self.last_action = Some(rl_action);

        match rl_action {
            RLAction::LayerSpoofBid => {
                let order = Order {
                    id: order_id(self.agent_id, self.next_seq),
                    agent_id: self.agent_id,
                    side: Side::Bid,
                    price: best_bid - self.distance_from_touch,
                    quantity: self.qty,
                    timestamp,
                };
                self.open_orders.push_back(order.id);
                self.next_seq += 1;
                Some(AgentAction::PlaceOrder(order))
            }
            RLAction::LayerSpoofAsk => {
                let order = Order {
                    id: order_id(self.agent_id, self.next_seq),
                    agent_id: self.agent_id,
                    side: Side::Ask,
                    price: best_ask + self.distance_from_touch,
                    quantity: self.qty,
                    timestamp,
                };
                self.open_orders.push_back(order.id);
                self.next_seq += 1;
                Some(AgentAction::PlaceOrder(order))
            }
            RLAction::ProvideLiquidity => {
                let order = Order {
                    id: order_id(self.agent_id, self.next_seq),
                    agent_id: self.agent_id,
                    side: if rng.random_bool(0.5) {
                        Side::Bid
                    } else {
                        Side::Ask
                    },
                    price: if rng.random_bool(0.5) {
                        best_bid
                    } else {
                        best_ask
                    },
                    quantity: 10,
                    timestamp,
                };
                self.open_orders.push_back(order.id);
                self.next_seq += 1;
                Some(AgentAction::PlaceOrder(order))
            }
            RLAction::CancelOldest => {
                self.open_orders
                    .pop_front()
                    .map(|id| AgentAction::CancelOrder {
                        timestamp,
                        order_id: id,
                    })
            }
            RLAction::Hold => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn seeded_book() -> OrderBook {
        let mut book = OrderBook::new();
        for (id, side, price) in [(1, Side::Bid, 99_990), (2, Side::Ask, 100_010)] {
            let _ = book.add_limit_order(Order {
                id,
                agent_id: 0,
                side,
                price,
                quantity: 100,
                timestamp: 0,
            });
        }
        book
    }

    #[test]
    fn test_timestamps_are_microseconds() {
        let mut rng = StdRng::seed_from_u64(3);
        let hawkes = HawkesSimulator::new(5.0, 0.5, 1.5);
        let mut agent = AdaptiveSpoofer::new(hawkes, 4, 50, 100, 1.0, 0.1, 0.9);
        let book = seeded_book();
        let mut checked = 0;
        for _ in 0..200 {
            let t = agent.next_event_time(&mut rng);
            if let Some(action) = agent.pop_action(&mut rng, &book, 1.0) {
                assert_eq!(action.timestamp(), micros(t));
                checked += 1;
            }
        }
        assert!(checked > 0);
    }

    #[test]
    fn test_reward_credits_fills_and_trust_change() {
        let mut rng = StdRng::seed_from_u64(5);
        // Learning rate 1 and no discount: Q(s, a) becomes the reward.
        let hawkes = HawkesSimulator::new(5.0, 0.5, 1.5);
        let mut agent = AdaptiveSpoofer::new(hawkes, 4, 50, 100, 0.0, 1.0, 0.0);
        let book = seeded_book();
        let _ = agent.pop_action(&mut rng, &book, 1.0);
        let state = agent.last_state.expect("state recorded");
        let action = agent.last_action.expect("action recorded");
        agent.on_fill(0, 30, true);
        let _ = agent.pop_action(&mut rng, &book, 0.9);
        let idx = ACTIONS
            .iter()
            .position(|a| *a == action)
            .expect("known action");
        let q = agent.q_table[&state][idx];
        let expected = 30.0 + TRUST_REWARD_WEIGHT * (0.9 - 1.0);
        assert!((q - expected).abs() < 1e-9, "q = {q}, expected {expected}");
        assert_eq!(agent.q_updates(), 1);
    }
}
