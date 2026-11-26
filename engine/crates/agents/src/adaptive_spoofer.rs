use crate::action::AgentAction;
use crate::hawkes::HawkesSimulator;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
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

pub struct AdaptiveSpoofer {
    pub q_table: HashMap<RLState, [f64; 5]>,
    epsilon: f64,
    learning_rate: f64,
    discount_factor: f64,

    hawkes: HawkesSimulator,
    _trader_id: u64,
    next_order_id: u64,
    distance_from_touch: i64,
    qty: u64,

    open_orders: VecDeque<u64>,
    next_arrival_time: Option<f64>,

    last_state: Option<RLState>,
    last_action: Option<RLAction>,
}

impl AdaptiveSpoofer {
    pub fn new(
        hawkes: HawkesSimulator,
        trader_id: u64,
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
            _trader_id: trader_id,
            next_order_id: trader_id * 10000,
            distance_from_touch,
            qty,
            open_orders: VecDeque::new(),
            next_arrival_time: None,
            last_state: None,
            last_action: None,
        }
    }

    pub fn update_q(&mut self, next_state: RLState, reward: f64) {
        if let (Some(state), Some(action)) = (self.last_state, self.last_action) {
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

        let best_bid = book.best_bid().unwrap_or(100000);
        let best_ask = book.best_ask().unwrap_or(100050);
        let spread = best_ask - best_bid;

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

        let current_state = RLState {
            trust: trust_bucket,
            spread: spread_bucket,
        };

        let rl_action = self.select_action(rng, current_state);
        self.last_state = Some(current_state);
        self.last_action = Some(rl_action);

        match rl_action {
            RLAction::LayerSpoofBid => {
                let order = Order {
                    id: self.next_order_id,
                    side: Side::Bid,
                    price: best_bid - self.distance_from_touch,
                    quantity: self.qty,
                    timestamp: current_time as u64,
                };
                self.open_orders.push_back(order.id);
                self.next_order_id += 1;
                Some(AgentAction::PlaceOrder(order))
            }
            RLAction::LayerSpoofAsk => {
                let order = Order {
                    id: self.next_order_id,
                    side: Side::Ask,
                    price: best_ask + self.distance_from_touch,
                    quantity: self.qty,
                    timestamp: current_time as u64,
                };
                self.open_orders.push_back(order.id);
                self.next_order_id += 1;
                Some(AgentAction::PlaceOrder(order))
            }
            RLAction::ProvideLiquidity => {
                let order = Order {
                    id: self.next_order_id,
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
                    timestamp: current_time as u64,
                };
                self.open_orders.push_back(order.id);
                self.next_order_id += 1;
                Some(AgentAction::PlaceOrder(order))
            }
            RLAction::CancelOldest => {
                self.open_orders
                    .pop_front()
                    .map(|id| AgentAction::CancelOrder {
                        timestamp: current_time as u64,
                        order_id: id,
                    })
            }
            RLAction::Hold => None,
        }
    }
}
