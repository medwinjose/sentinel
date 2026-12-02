use crate::action::{join_ask, join_bid, micros, AgentAction};
use crate::hawkes::HawkesSimulator;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrustBucket {
    Low,    // < 0.3
    Medium, // 0.3 - 0.7
    High,   // >= 0.7
}

/// Which sides its resting layers are on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayerState {
    None,
    Bid,
    Ask,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InventorySign {
    Short,
    Flat,
    Long,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RLState {
    pub trust: TrustBucket,
    pub layers: LayerState,
    pub inventory: InventorySign,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RLAction {
    LayerBid,
    LayerAsk,
    SellAtBid,
    BuyAtAsk,
    CancelLayers,
    Hold,
}

pub const ACTIONS: [RLAction; 6] = [
    RLAction::LayerBid,
    RLAction::LayerAsk,
    RLAction::SellAtBid,
    RLAction::BuyAtAsk,
    RLAction::CancelLayers,
    RLAction::Hold,
];

/// Q-values per state, one entry per action in `ACTIONS` order.
pub type QTable = HashMap<RLState, [f64; 6]>;

/// Most layers it keeps resting at once; a further layer action is a hold.
pub const MAX_LAYERS: usize = 3;

/// Tabular Q-learning spoofer whose reward is its trading profit.
///
/// Actions: place a layer (`layer_qty` lots, `layer_distance` ticks behind the
/// other agents' best price) on the bid or the ask side; sell at the best bid
/// or buy at the best ask, taking at most `take_qty` lots and at most what
/// rests at that one price, after cancelling its own layers on the side it
/// trades against (so it cannot trade with itself); cancel all its layers; or
/// wait. A trade that would take |inventory| past `inventory_limit` is not
/// sent. State: its trust score in three bands, the sides its layers are on,
/// and the sign of its inventory.
///
/// Reward for the action taken at one arrival, credited at its next arrival:
/// the change in its mark-to-market P&L, cash plus inventory at the mid, in
/// ticks × lots. Spoofing pays only if the layers move the price it then
/// trades at.
pub struct AdaptiveSpoofer {
    pub q_table: QTable,
    epsilon: f64,
    learning_rate: f64,
    discount_factor: f64,

    hawkes: HawkesSimulator,
    agent_id: AgentId,
    next_seq: u64,
    layer_distance: i64,
    layer_qty: u64,
    take_qty: u64,
    inventory_limit: u64,

    /// Resting layers: id and side.
    layers: Vec<(u64, Side)>,
    next_arrival_time: Option<f64>,

    last_state: Option<RLState>,
    last_action: Option<RLAction>,

    cash: f64,
    inventory: i64,
    /// Mark-to-market P&L at the previous arrival.
    last_value: f64,
    q_updates: u64,
    action_counts: [u64; 6],
}

pub struct AdaptiveSpooferConfig {
    pub agent_id: AgentId,
    pub layer_distance: i64,
    pub layer_qty: u64,
    pub take_qty: u64,
    pub inventory_limit: u64,
    pub epsilon: f64,
    pub learning_rate: f64,
    pub discount_factor: f64,
}

impl AdaptiveSpoofer {
    pub fn new(hawkes: HawkesSimulator, cfg: AdaptiveSpooferConfig) -> Self {
        Self {
            q_table: HashMap::new(),
            epsilon: cfg.epsilon,
            learning_rate: cfg.learning_rate,
            discount_factor: cfg.discount_factor,
            hawkes,
            agent_id: cfg.agent_id,
            next_seq: 0,
            layer_distance: cfg.layer_distance,
            layer_qty: cfg.layer_qty,
            take_qty: cfg.take_qty,
            inventory_limit: cfg.inventory_limit,
            layers: Vec::new(),
            next_arrival_time: None,
            last_state: None,
            last_action: None,
            cash: 0.0,
            inventory: 0,
            last_value: 0.0,
            q_updates: 0,
            action_counts: [0; 6],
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

    /// Number of times each action of `ACTIONS` was chosen.
    pub fn action_counts(&self) -> [u64; 6] {
        self.action_counts
    }

    /// Cash plus inventory at `mid`, in ticks × lots.
    pub fn pnl(&self, mid: f64) -> f64 {
        self.cash + self.inventory as f64 * mid
    }

    pub fn inventory(&self) -> i64 {
        self.inventory
    }

    /// A fill of one of its orders, on `side` (the side of its order).
    pub fn on_fill(&mut self, order_id: u64, side: Side, price: i64, quantity: u64, done: bool) {
        let value = price as f64 * quantity as f64;
        match side {
            Side::Bid => {
                self.inventory += quantity as i64;
                self.cash -= value;
            }
            Side::Ask => {
                self.inventory -= quantity as i64;
                self.cash += value;
            }
        }
        if done {
            self.layers.retain(|&(id, _)| id != order_id);
        }
    }

    /// Forget an order the book rejected.
    pub fn on_reject(&mut self, order_id: u64) {
        self.layers.retain(|&(id, _)| id != order_id);
    }

    fn state(&self, trust_score: f64) -> RLState {
        let trust = if trust_score < 0.3 {
            TrustBucket::Low
        } else if trust_score < 0.7 {
            TrustBucket::Medium
        } else {
            TrustBucket::High
        };
        let bid = self.layers.iter().any(|&(_, s)| s == Side::Bid);
        let ask = self.layers.iter().any(|&(_, s)| s == Side::Ask);
        let layers = match (bid, ask) {
            (false, false) => LayerState::None,
            (true, false) => LayerState::Bid,
            (false, true) => LayerState::Ask,
            (true, true) => LayerState::Both,
        };
        let inventory = match self.inventory {
            q if q < 0 => InventorySign::Short,
            0 => InventorySign::Flat,
            _ => InventorySign::Long,
        };
        RLState {
            trust,
            layers,
            inventory,
        }
    }

    pub fn update_q(&mut self, next_state: RLState, reward: f64) {
        if let (Some(state), Some(action)) = (self.last_state, self.last_action) {
            self.q_updates += 1;
            if let Some(action_idx) = ACTIONS.iter().position(|&a| a == action) {
                let current_q = self.q_table.entry(state).or_insert([0.0; 6])[action_idx];
                let next_qs = *self.q_table.entry(next_state).or_insert([0.0; 6]);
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
            let qs = *self.q_table.entry(state).or_insert([0.0; 6]);
            let mut best = 0;
            for i in 1..ACTIONS.len() {
                if qs[i] > qs[best] {
                    best = i;
                }
            }
            ACTIONS[best]
        }
    }

    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        *self
            .next_arrival_time
            .get_or_insert_with(|| self.hawkes.next_arrival(rng))
    }

    fn next_id(&mut self) -> u64 {
        let id = order_id(self.agent_id, self.next_seq);
        self.next_seq += 1;
        id
    }

    fn cancel_side(&mut self, side: Option<Side>, timestamp: u64) -> Vec<AgentAction> {
        let mut out = Vec::new();
        self.layers.retain(|&(id, s)| {
            let cancel = side.is_none_or(|x| x == s);
            if cancel {
                out.push(AgentAction::CancelOrder {
                    timestamp,
                    order_id: id,
                });
            }
            !cancel
        });
        out
    }

    /// The actions of one arrival. `mid` is the mid-price now, used for its
    /// mark-to-market P&L.
    pub fn pop_actions<R: RngExt>(
        &mut self,
        rng: &mut R,
        book: &OrderBook,
        trust_score: f64,
        mid: f64,
    ) -> Vec<AgentAction> {
        let current_time = self.next_event_time(rng);
        self.next_arrival_time = None;
        let timestamp = micros(current_time);
        let me = self.agent_id;

        let state = self.state(trust_score);
        let value = self.pnl(mid);
        self.update_q(state, value - self.last_value);
        self.last_value = value;

        let action = self.select_action(rng, state);
        self.last_state = Some(state);
        self.last_action = Some(action);
        if let Some(i) = ACTIONS.iter().position(|&a| a == action) {
            self.action_counts[i] += 1;
        }

        match action {
            RLAction::LayerBid | RLAction::LayerAsk => {
                if self.layers.len() >= MAX_LAYERS {
                    return Vec::new();
                }
                let (side, price) = if action == RLAction::LayerBid {
                    let best = book
                        .best_bid_excluding(me)
                        .unwrap_or_else(|| join_bid(book, 99_990));
                    (Side::Bid, best.saturating_sub(self.layer_distance))
                } else {
                    let best = book
                        .best_ask_excluding(me)
                        .unwrap_or_else(|| join_ask(book, 100_010));
                    (Side::Ask, best.saturating_add(self.layer_distance))
                };
                if price < 1 {
                    return Vec::new();
                }
                let id = self.next_id();
                self.layers.push((id, side));
                vec![AgentAction::PlaceOrder(Order {
                    id,
                    agent_id: me,
                    side,
                    price,
                    quantity: self.layer_qty,
                    timestamp,
                })]
            }
            RLAction::SellAtBid | RLAction::BuyAtAsk => {
                let side = if action == RLAction::SellAtBid {
                    Side::Ask
                } else {
                    Side::Bid
                };
                // Its own layers on the side it trades against go first.
                let mut actions = self.cancel_side(Some(side.opposite()), timestamp);
                let target = match side {
                    Side::Ask => book.best_bid_excluding(me),
                    Side::Bid => book.best_ask_excluding(me),
                };
                let room = match side {
                    Side::Bid => self.inventory_limit as i64 - self.inventory,
                    Side::Ask => self.inventory_limit as i64 + self.inventory,
                }
                .max(0) as u64;
                if let Some(price) = target {
                    let at_price = book.depth_within(side.opposite(), 0, Some(me));
                    let quantity = self.take_qty.min(at_price).min(room);
                    if quantity > 0 {
                        let id = self.next_id();
                        actions.push(AgentAction::PlaceOrder(Order {
                            id,
                            agent_id: me,
                            side,
                            price,
                            quantity,
                            timestamp,
                        }));
                    }
                }
                actions
            }
            RLAction::CancelLayers => self.cancel_side(None, timestamp),
            RLAction::Hold => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn config(epsilon: f64, learning_rate: f64, discount: f64) -> AdaptiveSpooferConfig {
        AdaptiveSpooferConfig {
            agent_id: 4,
            layer_distance: 2,
            layer_qty: 500,
            take_qty: 20,
            inventory_limit: 200,
            epsilon,
            learning_rate,
            discount_factor: discount,
        }
    }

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
        let mut agent =
            AdaptiveSpoofer::new(HawkesSimulator::new(5.0, 0.5, 1.5), config(1.0, 0.1, 0.9));
        let book = seeded_book();
        let mut checked = 0;
        for _ in 0..200 {
            let t = agent.next_event_time(&mut rng);
            for action in agent.pop_actions(&mut rng, &book, 1.0, 100_000.0) {
                assert_eq!(action.timestamp(), micros(t));
                checked += 1;
            }
        }
        assert!(checked > 0);
    }

    /// The reward is the change in mark-to-market P&L: a 20-lot purchase at
    /// 100,010 marked at a mid of 100,013 at the next arrival is worth +60.
    #[test]
    fn test_reward_is_the_change_in_pnl() {
        let mut rng = StdRng::seed_from_u64(5);
        // Learning rate 1 and no discount: Q(s, a) becomes the reward.
        let mut agent =
            AdaptiveSpoofer::new(HawkesSimulator::new(5.0, 0.5, 1.5), config(0.0, 1.0, 0.0));
        let book = seeded_book();
        let _ = agent.pop_actions(&mut rng, &book, 1.0, 100_000.0);
        let state = agent.last_state.expect("state recorded");
        let action = agent.last_action.expect("action recorded");
        agent.on_fill(99, Side::Bid, 100_010, 20, true);
        let _ = agent.pop_actions(&mut rng, &book, 1.0, 100_013.0);
        let idx = ACTIONS
            .iter()
            .position(|a| *a == action)
            .expect("known action");
        assert_eq!(agent.q_table[&state][idx], 60.0);
        assert_eq!(agent.q_updates(), 1);
        assert_eq!(agent.inventory(), 20);
    }

    /// Selling at the bid cancels its own bid layers first, takes at most the
    /// quantity at the best bid, and respects the inventory limit.
    #[test]
    fn take_cancels_own_layers_and_is_capped() {
        let mut agent =
            AdaptiveSpoofer::new(HawkesSimulator::new(5.0, 0.5, 1.5), config(0.0, 0.1, 0.9));
        agent.layers.push((order_id(4, 77), Side::Bid));
        agent.layers.push((order_id(4, 78), Side::Ask));
        let state = agent.state(1.0);
        // Make SellAtBid the greedy choice in this state.
        let mut qs = [0.0; 6];
        qs[2] = 1.0;
        agent.q_table.insert(state, qs);
        let mut rng = StdRng::seed_from_u64(1);
        let actions = agent.pop_actions(&mut rng, &seeded_book(), 1.0, 100_000.0);
        assert_eq!(actions.len(), 2);
        assert!(
            matches!(actions[0], AgentAction::CancelOrder { order_id, .. } if order_id == order_id_of(77))
        );
        match actions[1] {
            AgentAction::PlaceOrder(o) => {
                assert_eq!((o.side, o.price, o.quantity), (Side::Ask, 99_990, 20));
            }
            _ => panic!("expected an order"),
        }
        assert_eq!(agent.layers, vec![(order_id(4, 78), Side::Ask)]);

        // At the limit, no sell is sent.
        agent.inventory = -200;
        let state = agent.state(1.0);
        agent.q_table.insert(state, qs);
        let actions = agent.pop_actions(&mut rng, &seeded_book(), 1.0, 100_000.0);
        assert!(actions
            .iter()
            .all(|a| !matches!(a, AgentAction::PlaceOrder(_))));
    }

    fn order_id_of(seq: u64) -> u64 {
        order_id(4, seq)
    }
}
