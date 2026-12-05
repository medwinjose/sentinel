use crate::action::{join_ask, join_bid, micros, take_ask, take_bid, AgentAction, IMBALANCE_TICKS};
use crate::hawkes::HawkesSimulator;
use rand::rngs::StdRng;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashSet};

/// Noise trader.
///
/// At each arrival it chooses whether to cross the spread (probability
/// `p_cross_spread`), a size, and a side. A passive order joins the best price
/// on its side, bid with probability `p_bid`. A crossing order takes the best
/// price on the other side and buys with probability
/// `p_bid + imbalance_reaction · I / 2`, clamped to [0, 1], where I is the
/// order imbalance within `IMBALANCE_TICKS` of the touch: it leans with the
/// displayed depth. Only crossing orders lean, so that its joining orders do
/// not feed the imbalance they react to.
///
/// With [`with_cancellation`](Self::with_cancellation), each order is given a
/// lifetime when it is placed, drawn from an exponential distribution with a
/// set mean from a generator of its own; an order still resting when its
/// lifetime ends is cancelled. A cancelled order is not replaced: the next
/// order comes at the next arrival. Without it, the trader never cancels.
pub struct NoiseTrader {
    hawkes: HawkesSimulator,
    p_bid: f64,
    p_cross_spread: f64,
    imbalance_reaction: f64,
    min_qty: u64,
    max_qty: u64,
    agent_id: AgentId,
    next_seq: u64,
    next_arrival_time: Option<f64>,
    /// Mean lifetime in seconds and the generator of lifetimes; `None`: never cancels.
    cancellation: Option<(f64, StdRng)>,
    /// Expiry time (bits of a non-negative f64, which order like the value)
    /// and id of each order given a lifetime; entries of orders no longer
    /// resting are dropped when they reach the top.
    expiries: BinaryHeap<Reverse<(u64, u64)>>,
    resting: HashSet<u64>,
}

impl NoiseTrader {
    pub fn new(
        hawkes: HawkesSimulator,
        p_bid: f64,
        p_cross_spread: f64,
        min_qty: u64,
        max_qty: u64,
        agent_id: AgentId,
    ) -> Self {
        Self {
            hawkes,
            p_bid,
            p_cross_spread,
            imbalance_reaction: 0.0,
            min_qty,
            max_qty,
            agent_id,
            next_seq: 0,
            next_arrival_time: None,
            cancellation: None,
            expiries: BinaryHeap::new(),
            resting: HashSet::new(),
        }
    }

    /// Cancel each order still resting after a lifetime drawn from an
    /// exponential distribution with mean `mean_lifetime` seconds, using `rng`
    /// for the lifetimes only. A mean of 0 or below leaves cancellation off.
    pub fn with_cancellation(mut self, mean_lifetime: f64, rng: StdRng) -> Self {
        self.cancellation = (mean_lifetime > 0.0).then_some((mean_lifetime, rng));
        self
    }

    /// A fill of one of its orders; when nothing of it is left it is not cancelled.
    pub fn on_fill(&mut self, order_id: u64, order_done: bool) {
        if order_done {
            self.resting.remove(&order_id);
        }
    }

    /// The book rejected one of its orders.
    pub fn on_reject(&mut self, order_id: u64) {
        self.resting.remove(&order_id);
    }

    fn next_arrival<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let t = self
            .next_arrival_time
            .unwrap_or_else(|| self.hawkes.next_arrival(rng));
        self.next_arrival_time = Some(t);
        t
    }

    /// The earliest expiry of an order still resting, and its id.
    fn next_expiry(&mut self) -> Option<(f64, u64)> {
        while let Some(&Reverse((bits, id))) = self.expiries.peek() {
            if self.resting.contains(&id) {
                return Some((f64::from_bits(bits), id));
            }
            self.expiries.pop();
        }
        None
    }

    /// θ in the crossing orders' buy probability `p_bid + θ · I / 2`; 0 by default.
    pub fn with_imbalance_reaction(mut self, theta: f64) -> Self {
        self.imbalance_reaction = theta;
        self
    }

    /// Time of its next event: the next arrival, or an earlier expiry.
    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let arrival = self.next_arrival(rng);
        match self.next_expiry() {
            Some((expiry, _)) if expiry <= arrival => expiry,
            _ => arrival,
        }
    }

    /// The action of its next event: a cancel at an expiry, otherwise a new order.
    pub fn pop_action<R: RngExt>(&mut self, rng: &mut R, book: &OrderBook) -> Option<AgentAction> {
        let arrival = self.next_arrival(rng);
        if let Some((expiry, id)) = self.next_expiry() {
            if expiry <= arrival {
                self.expiries.pop();
                self.resting.remove(&id);
                return Some(AgentAction::CancelOrder {
                    timestamp: micros(expiry),
                    order_id: id,
                });
            }
        }
        let current_time = arrival;
        self.next_arrival_time = None;

        let timestamp = micros(current_time);

        let crosses_spread = rng.random_bool(self.p_cross_spread);
        let p_bid = if crosses_spread {
            let i = book.imbalance(IMBALANCE_TICKS, None).unwrap_or(0.0);
            (self.p_bid + self.imbalance_reaction * i / 2.0).clamp(0.0, 1.0)
        } else {
            self.p_bid
        };
        let is_bid = rng.random_bool(p_bid);
        let side = if is_bid { Side::Bid } else { Side::Ask };

        let quantity = rng.random_range(self.min_qty..=self.max_qty);

        let price = match (is_bid, crosses_spread) {
            (true, true) => take_ask(book, 100_000),
            (true, false) => join_bid(book, 99_990),
            (false, true) => take_bid(book, 100_000),
            (false, false) => join_ask(book, 100_010),
        };

        let order = Order {
            id: order_id(self.agent_id, self.next_seq),
            agent_id: self.agent_id,
            side,
            price,
            quantity,
            timestamp,
        };
        self.next_seq += 1;

        if let Some((mean, lifetimes)) = self.cancellation.as_mut() {
            // Exponential by inversion; 1 − u is in (0, 1], so its log is finite.
            let u: f64 = lifetimes.random();
            let expiry = current_time + -*mean * (1.0 - u).ln();
            self.expiries.push(Reverse((expiry.to_bits(), order.id)));
            self.resting.insert(order.id);
        }

        Some(AgentAction::PlaceOrder(order))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn setup_agent() -> (NoiseTrader, StdRng) {
        let hawkes = HawkesSimulator::new(1.0, 0.5, 1.5);
        let agent = NoiseTrader::new(hawkes, 0.5, 0.2, 10, 50, 1);
        let rng = StdRng::seed_from_u64(42);
        (agent, rng)
    }

    #[test]
    fn test_determinism() {
        let (mut agent1, mut rng1) = setup_agent();
        let (mut agent2, mut rng2) = setup_agent();

        let book = OrderBook::new();

        // 100 generated orders should be exactly identical
        for _ in 0..100 {
            let order1 = agent1.pop_action(&mut rng1, &book);
            let order2 = agent2.pop_action(&mut rng2, &book);
            assert_eq!(order1, order2, "Orders should be byte-for-byte identical");
        }
    }

    #[test]
    fn test_order_validity() {
        let (mut agent, mut rng) = setup_agent();
        let mut book = OrderBook::new();

        for _ in 0..1000 {
            if let Some(AgentAction::PlaceOrder(order)) = agent.pop_action(&mut rng, &book) {
                let result = book.add_limit_order(order);
                assert!(result.is_ok(), "Generated order was invalid");
            }
        }
    }

    /// Against a book whose depth is all on the bid side (I = 1), crossing
    /// orders with θ = 1 always buy; passive orders stay balanced.
    #[test]
    fn crossing_orders_lean_with_the_imbalance() {
        let mut book = OrderBook::new();
        for (id, side, price, q) in [(1, Side::Bid, 99_999, 500), (2, Side::Ask, 100_001, 0)] {
            if q > 0 {
                book.add_limit_order(Order {
                    id,
                    agent_id: 9,
                    side,
                    price,
                    quantity: q,
                    timestamp: 0,
                })
                .unwrap();
            }
        }
        assert_eq!(book.imbalance(IMBALANCE_TICKS, None), Some(1.0));
        let mut rng = StdRng::seed_from_u64(8);
        let mut leaning =
            NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 1.0, 10, 50, 1)
                .with_imbalance_reaction(1.0);
        for _ in 0..200 {
            if let Some(AgentAction::PlaceOrder(o)) = leaning.pop_action(&mut rng, &book) {
                assert_eq!(o.side, Side::Bid);
            }
        }
        let mut passive =
            NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.0, 10, 50, 1)
                .with_imbalance_reaction(1.0);
        let bids = (0..1000)
            .filter(|_| {
                matches!(passive.pop_action(&mut rng, &book),
                    Some(AgentAction::PlaceOrder(o)) if o.side == Side::Bid)
            })
            .count();
        assert!(
            (430..=570).contains(&bids),
            "{bids} of 1000 passive orders were bids"
        );
    }

    fn cancelling_agent(mean: f64) -> NoiseTrader {
        NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.0, 10, 50, 1)
            .with_cancellation(mean, StdRng::seed_from_u64(7))
    }

    /// Every order placed is cancelled once, at its expiry, in time order with
    /// the arrivals; the mean lifetime of 20,000 orders is within 2 % of the
    /// set mean (seeded, so the check is exact).
    #[test]
    fn orders_are_cancelled_after_exponential_lifetimes() {
        let mut agent = cancelling_agent(2.0);
        let mut rng = StdRng::seed_from_u64(3);
        let book = OrderBook::new();
        let mut placed = std::collections::HashMap::new();
        let mut lifetimes = Vec::new();
        let mut last = 0.0;
        while lifetimes.len() < 20_000 {
            let t = agent.next_event_time(&mut rng);
            assert!(t >= last, "event times do not decrease");
            last = t;
            match agent.pop_action(&mut rng, &book) {
                Some(AgentAction::PlaceOrder(o)) => {
                    assert!(placed.insert(o.id, o.timestamp).is_none());
                }
                Some(AgentAction::CancelOrder {
                    order_id,
                    timestamp,
                }) => {
                    assert_eq!(timestamp, micros(t));
                    let at = placed
                        .remove(&order_id)
                        .expect("placed once, cancelled once");
                    lifetimes.push((timestamp - at) as f64 / 1e6);
                }
                None => unreachable!(),
            }
        }
        let mean = lifetimes.iter().sum::<f64>() / lifetimes.len() as f64;
        assert!((mean - 2.0).abs() < 0.04, "mean lifetime {mean}");
        let short = lifetimes.iter().filter(|&&l| l <= 1.0).count() as f64;
        // P(lifetime ≤ 1 s) = 1 − e^(−1/2) = 0.393.
        assert!((short / lifetimes.len() as f64 - 0.393).abs() < 0.01);
    }

    /// An order that has filled, or was rejected, is never cancelled.
    #[test]
    fn filled_or_rejected_orders_are_not_cancelled() {
        let mut agent = cancelling_agent(1.0);
        let mut rng = StdRng::seed_from_u64(4);
        let book = OrderBook::new();
        let mut done = std::collections::HashSet::new();
        let (mut placed, mut cancelled) = (0, 0);
        for _ in 0..20_000 {
            match agent.pop_action(&mut rng, &book) {
                Some(AgentAction::PlaceOrder(o)) => {
                    placed += 1;
                    if placed % 3 == 0 {
                        agent.on_fill(o.id, true);
                        done.insert(o.id);
                    } else if placed % 3 == 1 {
                        agent.on_reject(o.id);
                        done.insert(o.id);
                    } else {
                        agent.on_fill(o.id, false);
                    }
                }
                Some(AgentAction::CancelOrder { order_id, .. }) => {
                    assert!(!done.contains(&order_id), "order {order_id} was done");
                    cancelled += 1;
                }
                None => {}
            }
        }
        // Only the third of the orders that still rest is cancelled.
        assert!(placed > 1_000 && cancelled > placed / 4 && cancelled <= placed / 3 + 1);
    }

    /// Without cancellation the trader never cancels, and the lifetimes'
    /// generator does not touch the orders' random stream.
    #[test]
    fn cancellation_leaves_the_order_stream_unchanged() {
        let (mut plain, mut rng1) = setup_agent();
        let mut cancelling =
            NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.2, 10, 50, 1)
                .with_cancellation(0.5, StdRng::seed_from_u64(9));
        let mut rng2 = StdRng::seed_from_u64(42);
        let book = OrderBook::new();
        let mut orders = Vec::new();
        while orders.len() < 500 {
            if let Some(AgentAction::PlaceOrder(o)) = cancelling.pop_action(&mut rng2, &book) {
                orders.push(o);
            }
        }
        for o in orders {
            match plain.pop_action(&mut rng1, &book) {
                Some(AgentAction::PlaceOrder(p)) => assert_eq!(p, o),
                other => panic!("plain trader produced {other:?}"),
            }
        }
    }

    #[test]
    fn test_spread_crossing_produces_fill() {
        let mut rng = StdRng::seed_from_u64(42);
        let mut book = OrderBook::new();

        // Force an ask agent to be completely passive and always place an ask
        let hawkes_ask = HawkesSimulator::new(1.0, 0.5, 1.5);
        let mut agent_ask = NoiseTrader::new(hawkes_ask, 0.0, 0.0, 10, 50, 1000);

        if let Some(AgentAction::PlaceOrder(order)) = agent_ask.pop_action(&mut rng, &book) {
            let trades1 = book.add_limit_order(order).unwrap();
            assert!(trades1.is_empty(), "Passive order should not fill");
            assert!(book.best_ask().is_some(), "Ask should be resting");
        }

        // Force a bid agent to be completely aggressive and always cross the spread
        let hawkes_bid = HawkesSimulator::new(1.0, 0.5, 1.5);
        let mut agent_bid = NoiseTrader::new(hawkes_bid, 1.0, 1.0, 10, 50, 1);

        if let Some(AgentAction::PlaceOrder(order)) = agent_bid.pop_action(&mut rng, &book) {
            let trades2 = book.add_limit_order(order).unwrap();
            assert!(
                !trades2.is_empty(),
                "Aggressive order crossing spread should produce a fill"
            );
        }
    }
}
