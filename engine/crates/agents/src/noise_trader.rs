use crate::action::{join_ask, join_bid, micros, take_ask, take_bid, AgentAction, IMBALANCE_TICKS};
use crate::hawkes::HawkesSimulator;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};

/// Noise trader.
///
/// At each arrival it chooses whether to cross the spread (probability
/// `p_cross_spread`), a size, and a side. A passive order joins the best price
/// on its side, bid with probability `p_bid`. A crossing order takes the best
/// price on the other side and buys with probability
/// `p_bid + imbalance_reaction · I / 2`, clamped to [0, 1], where I is the
/// order imbalance within `IMBALANCE_TICKS` of the touch: it leans with the
/// displayed depth. Only crossing orders lean, so that its joining orders do
/// not feed the imbalance they react to. It never cancels.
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
        }
    }

    /// θ in the crossing orders' buy probability `p_bid + θ · I / 2`; 0 by default.
    pub fn with_imbalance_reaction(mut self, theta: f64) -> Self {
        self.imbalance_reaction = theta;
        self
    }

    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let t = self
            .next_arrival_time
            .unwrap_or_else(|| self.hawkes.next_arrival(rng));
        self.next_arrival_time = Some(t);
        t
    }

    pub fn pop_action<R: RngExt>(&mut self, rng: &mut R, book: &OrderBook) -> Option<AgentAction> {
        let current_time = self.next_event_time(rng);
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
