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

/// What the spoofer is rewarded for, credited at its next arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reward {
    /// The change in its mark-to-market P&L, cash plus inventory at the mid,
    /// in ticks × lots.
    Profit,
    /// How far the market maker's quotes stood from the fundamental value:
    /// |centre of its quotes − V| summed over its refreshes since, in ticks. It
    /// needs V, which no real attacker sees: a worst case.
    Displacement,
    /// What the market maker's fills lost against the fundamental value V at
    /// the time, in ticks × lots. No order moves V, whose changes average to
    /// 0, so this is on average its whole loss at V without the noise of V on
    /// its position. It needs V and the market maker's books: a worst case.
    MakerLoss,
}

/// Q-values per state, one entry per action in `ACTIONS` order.
pub type QTable = HashMap<RLState, [f64; 6]>;

/// Most layers it keeps resting at once; a further layer action is a hold.
pub const MAX_LAYERS: usize = 3;

/// Tabular Q-learning spoofer, rewarded for its trading profit or for moving
/// the market maker's quotes ([`Reward`]).
///
/// Actions: place a layer (`layer_qty` lots in `layer_orders` orders of nearly
/// equal size, `layer_distance` ticks behind the other agents' best price) on
/// the bid or the ask side; sell at the best bid
/// or buy at the best ask, taking at most `take_qty` lots and at most what
/// rests at that one price, after cancelling its own layers on the side it
/// trades against (so it cannot trade with itself); cancel all its layers; or
/// wait. A trade that would take |inventory| past `inventory_limit` is not
/// sent. State: how far it is trusted in three bands, the sides its layers are
/// on, and the sign of its inventory.
///
/// With [`Reward::Profit`] spoofing pays only if the layers move the price it
/// then trades at.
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
    layer_orders: u64,
    take_qty: u64,
    inventory_limit: u64,
    reward: Reward,

    /// The orders of its resting layers.
    layers: Vec<LayerOrder>,
    layers_placed: u64,
    next_arrival_time: Option<f64>,

    last_state: Option<RLState>,
    last_action: Option<RLAction>,

    cash: f64,
    inventory: i64,
    /// What its reward is the change of, at the previous arrival.
    last_value: f64,
    q_updates: u64,
    action_counts: [u64; 6],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LayerOrder {
    id: u64,
    side: Side,
    /// The layer it belongs to.
    layer: u64,
}

pub struct AdaptiveSpooferConfig {
    pub agent_id: AgentId,
    pub layer_distance: i64,
    pub layer_qty: u64,
    pub layer_orders: u64,
    pub take_qty: u64,
    pub inventory_limit: u64,
    pub reward: Reward,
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
            layer_orders: cfg.layer_orders,
            take_qty: cfg.take_qty,
            inventory_limit: cfg.inventory_limit,
            reward: cfg.reward,
            layers: Vec::new(),
            layers_placed: 0,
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
            self.layers.retain(|o| o.id != order_id);
        }
    }

    /// Forget an order the book rejected.
    pub fn on_reject(&mut self, order_id: u64) {
        self.layers.retain(|o| o.id != order_id);
    }

    /// Layers with at least one order still at rest.
    fn layers_at_rest(&self) -> usize {
        // Orders are kept in the order of their placing, a layer's together.
        let mut layers: Vec<u64> = self.layers.iter().map(|o| o.layer).collect();
        layers.dedup();
        layers.len()
    }

    fn state(&self, trust_score: f64) -> RLState {
        let trust = if trust_score < 0.3 {
            TrustBucket::Low
        } else if trust_score < 0.7 {
            TrustBucket::Medium
        } else {
            TrustBucket::High
        };
        let bid = self.layers.iter().any(|o| o.side == Side::Bid);
        let ask = self.layers.iter().any(|o| o.side == Side::Ask);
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
        self.layers.retain(|o| {
            let cancel = side.is_none_or(|x| x == o.side);
            if cancel {
                out.push(AgentAction::CancelOrder {
                    timestamp,
                    order_id: o.id,
                });
            }
            !cancel
        });
        out
    }

    /// The actions of one arrival. `trust_score` is how far it is trusted, from
    /// 0 to 1; `mid` is the mid-price now, used for its mark-to-market P&L;
    /// `harm` is what the two rewards other than its profit count so far:
    /// |centre of the market maker's quotes − V| summed over the refreshes, or
    /// the losses of the market maker's fills against V.
    pub fn pop_actions<R: RngExt>(
        &mut self,
        rng: &mut R,
        book: &OrderBook,
        trust_score: f64,
        mid: f64,
        harm: f64,
    ) -> Vec<AgentAction> {
        let current_time = self.next_event_time(rng);
        self.next_arrival_time = None;
        let timestamp = micros(current_time);
        let me = self.agent_id;

        let state = self.state(trust_score);
        let value = match self.reward {
            Reward::Profit => self.pnl(mid),
            Reward::Displacement | Reward::MakerLoss => harm,
        };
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
                if self.layers_at_rest() >= MAX_LAYERS {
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
                let layer = self.layers_placed;
                self.layers_placed += 1;
                let n = self.layer_orders.clamp(1, self.layer_qty.max(1));
                (0..n)
                    .map(|i| {
                        let id = self.next_id();
                        self.layers.push(LayerOrder { id, side, layer });
                        AgentAction::PlaceOrder(Order {
                            id,
                            agent_id: me,
                            side,
                            price,
                            // The first `layer_qty % n` orders are one lot larger.
                            quantity: self.layer_qty / n + u64::from(i < self.layer_qty % n),
                            timestamp,
                        })
                    })
                    .collect()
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
            layer_orders: 1,
            take_qty: 20,
            inventory_limit: 200,
            reward: Reward::Profit,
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
            for action in agent.pop_actions(&mut rng, &book, 1.0, 100_000.0, 0.0) {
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
        let _ = agent.pop_actions(&mut rng, &book, 1.0, 100_000.0, 0.0);
        let state = agent.last_state.expect("state recorded");
        let action = agent.last_action.expect("action recorded");
        agent.on_fill(99, Side::Bid, 100_010, 20, true);
        let _ = agent.pop_actions(&mut rng, &book, 1.0, 100_013.0, 0.0);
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
        for (seq, side) in [(77, Side::Bid), (78, Side::Ask)] {
            agent.layers.push(LayerOrder {
                id: order_id(4, seq),
                side,
                layer: seq,
            });
        }
        let state = agent.state(1.0);
        // Make SellAtBid the greedy choice in this state.
        let mut qs = [0.0; 6];
        qs[2] = 1.0;
        agent.q_table.insert(state, qs);
        let mut rng = StdRng::seed_from_u64(1);
        let actions = agent.pop_actions(&mut rng, &seeded_book(), 1.0, 100_000.0, 0.0);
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
        assert_eq!(agent.layers.len(), 1);
        assert_eq!(agent.layers[0].id, order_id(4, 78));

        // At the limit, no sell is sent.
        agent.inventory = -200;
        let state = agent.state(1.0);
        agent.q_table.insert(state, qs);
        let actions = agent.pop_actions(&mut rng, &seeded_book(), 1.0, 100_000.0, 0.0);
        assert!(actions
            .iter()
            .all(|a| !matches!(a, AgentAction::PlaceOrder(_))));
    }

    /// Makes `action` the greedy choice in the agent's present state.
    fn prefer(agent: &mut AdaptiveSpoofer, trust: f64, action: RLAction) {
        let mut qs = [0.0; 6];
        qs[ACTIONS.iter().position(|a| *a == action).unwrap()] = 1.0;
        agent.q_table.insert(agent.state(trust), qs);
    }

    /// A layer of 500 lots in 7 orders: three of 72 lots, four of 71, at one
    /// price; it counts as one layer, and still does when all but one order of
    /// it are gone.
    #[test]
    fn a_split_layer_is_one_layer() {
        let mut cfg = config(0.0, 0.0, 0.9);
        cfg.layer_orders = 7;
        let mut agent = AdaptiveSpoofer::new(HawkesSimulator::new(5.0, 0.5, 1.5), cfg);
        let mut rng = StdRng::seed_from_u64(1);
        let book = seeded_book();
        for layer in 1..=MAX_LAYERS {
            prefer(&mut agent, 1.0, RLAction::LayerAsk);
            let orders: Vec<Order> = agent
                .pop_actions(&mut rng, &book, 1.0, 100_000.0, 0.0)
                .into_iter()
                .map(|a| match a {
                    AgentAction::PlaceOrder(o) => o,
                    _ => panic!("expected an order"),
                })
                .collect();
            let sizes: Vec<u64> = orders.iter().map(|o| o.quantity).collect();
            assert_eq!(sizes, [72, 72, 72, 71, 71, 71, 71]);
            assert!(orders
                .iter()
                .all(|o| (o.side, o.price) == (Side::Ask, 100_012)));
            assert_eq!(agent.layers_at_rest(), layer);
        }
        assert!(agent
            .pop_actions(&mut rng, &book, 1.0, 100_000.0, 0.0)
            .is_empty());
        for seq in 0..6 {
            agent.on_fill(order_id_of(seq), Side::Ask, 100_012, 72, true);
        }
        assert_eq!(agent.layers_at_rest(), MAX_LAYERS);
        agent.on_reject(order_id_of(6));
        assert_eq!(agent.layers_at_rest(), MAX_LAYERS - 1);
        let state = agent.state(1.0);
        assert_eq!(state.layers, LayerState::Ask);
        prefer(&mut agent, 1.0, RLAction::CancelLayers);
        let cancels = agent.pop_actions(&mut rng, &book, 1.0, 100_000.0, 0.0);
        assert_eq!(cancels.len(), 14);
        assert_eq!(agent.layers_at_rest(), 0);
    }

    /// Rewarded for displacement, an action earns what the sum grew by until
    /// the next arrival, and its profit does not matter.
    #[test]
    fn the_other_reward_is_the_growth_of_the_displacement() {
        let mut cfg = config(0.0, 1.0, 0.0);
        cfg.reward = Reward::Displacement;
        let mut agent = AdaptiveSpoofer::new(HawkesSimulator::new(5.0, 0.5, 1.5), cfg);
        let mut rng = StdRng::seed_from_u64(5);
        let book = seeded_book();
        let _ = agent.pop_actions(&mut rng, &book, 1.0, 100_000.0, 12.5);
        let state = agent.last_state.unwrap();
        agent.on_fill(99, Side::Bid, 100_010, 20, true);
        let _ = agent.pop_actions(&mut rng, &book, 1.0, 90_000.0, 20.0);
        // The first action was the first of the table, all values being equal.
        assert_eq!(agent.q_table[&state][0], 7.5);
    }

    fn order_id_of(seq: u64) -> u64 {
        order_id(4, seq)
    }
}
