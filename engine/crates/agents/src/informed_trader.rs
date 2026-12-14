use crate::action::{micros, AgentAction};
use crate::hawkes::HawkesSimulator;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};

/// Informed trader.
///
/// At each arrival it observes the latent fundamental value V (see
/// [`crate::fundamental`]) with noise, V_obs = V + e, e uniform on the
/// integers −`observation_noise` … `observation_noise`, drawn afresh each
/// time. If another agent's best ask is at or below V_obs − `edge`, it buys
/// with the limit price L = V_obs − `edge`: it takes every ask up to L and the
/// rest of the order rests at L. If the best bid is at or above V_obs + `edge`
/// it sells with L = V_obs + `edge`. Otherwise it places nothing. Before
/// acting it cancels what is left of its previous order, so at most one of
/// its orders rests at a time.
///
/// It never pays more (or sells for less) than its limit, so its trading
/// stops once the touch has moved to within `edge` of what it observes. It
/// has no inventory limit and no model of its own price impact. The signal
/// never runs out: V is defined for the whole run.
pub struct InformedTrader {
    hawkes: HawkesSimulator,
    observation_noise: i64,
    edge: i64,
    min_qty: u64,
    max_qty: u64,
    agent_id: AgentId,
    next_seq: u64,
    next_arrival_time: Option<f64>,
    /// The id of its order still resting in the book, if any.
    resting: Option<u64>,
    /// Quantile table of order sizes; when set, it replaces the uniform range.
    size_table: Option<&'static [u64]>,
}

impl InformedTrader {
    pub fn new(
        hawkes: HawkesSimulator,
        observation_noise: i64,
        edge: i64,
        min_qty: u64,
        max_qty: u64,
        agent_id: AgentId,
    ) -> Self {
        Self {
            hawkes,
            observation_noise: observation_noise.max(0),
            edge: edge.max(0),
            min_qty,
            max_qty,
            agent_id,
            next_seq: 0,
            next_arrival_time: None,
            resting: None,
            size_table: None,
        }
    }

    /// Draw order sizes from a quantile table ([`table_draw`](crate::action::table_draw))
    /// instead of the uniform range; one draw either way.
    pub fn with_size_table(mut self, table: &'static [u64]) -> Self {
        self.size_table = Some(table);
        self
    }

    /// Time of this agent's next arrival, in seconds.
    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let t = self
            .next_arrival_time
            .unwrap_or_else(|| self.hawkes.next_arrival(rng));
        self.next_arrival_time = Some(t);
        t
    }

    /// A fill of one of its orders; when nothing of it is left, it no longer rests.
    pub fn on_fill(&mut self, order_id: u64, order_done: bool) {
        if order_done && self.resting == Some(order_id) {
            self.resting = None;
        }
    }

    /// The book rejected one of its orders.
    pub fn on_reject(&mut self, order_id: u64) {
        if self.resting == Some(order_id) {
            self.resting = None;
        }
    }

    /// The actions of one arrival, given the fundamental value V at its time:
    /// a cancel of the previous remainder, if any, then an order, if the touch
    /// is mispriced by at least `edge` against what it observes.
    pub fn pop_actions<R: RngExt>(
        &mut self,
        rng: &mut R,
        book: &OrderBook,
        fundamental: i64,
    ) -> Vec<AgentAction> {
        let current_time = self.next_event_time(rng);
        self.next_arrival_time = None;
        let timestamp = micros(current_time);

        let mut actions = Vec::with_capacity(2);
        if let Some(id) = self.resting.take() {
            actions.push(AgentAction::CancelOrder {
                timestamp,
                order_id: id,
            });
        }

        let noise = if self.observation_noise > 0 {
            rng.random_range(-self.observation_noise..=self.observation_noise)
        } else {
            0
        };
        let observed = fundamental + noise;
        let quantity = match self.size_table {
            Some(t) => crate::action::table_draw(t, rng.random()),
            None => rng.random_range(self.min_qty..=self.max_qty),
        };

        // Its own remainder is cancelled first, so the touch it trades against
        // is that of the other agents.
        let ask = book.best_ask_excluding(self.agent_id);
        let bid = book.best_bid_excluding(self.agent_id);
        let buy_limit = observed - self.edge;
        let sell_limit = observed + self.edge;
        let (side, price) = match (ask, bid) {
            (Some(a), _) if a <= buy_limit => (Side::Bid, buy_limit),
            (_, Some(b)) if b >= sell_limit => (Side::Ask, sell_limit),
            _ => return actions,
        };
        if price < 1 {
            return actions;
        }

        let id = order_id(self.agent_id, self.next_seq);
        self.next_seq += 1;
        self.resting = Some(id);
        actions.push(AgentAction::PlaceOrder(Order {
            id,
            agent_id: self.agent_id,
            side,
            price,
            quantity,
            timestamp,
        }));
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn agent(noise: i64) -> InformedTrader {
        InformedTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), noise, 2, 10, 50, 2)
    }

    fn book(bid: i64, ask: i64) -> OrderBook {
        let mut b = OrderBook::new();
        for (id, side, price) in [(1, Side::Bid, bid), (2, Side::Ask, ask)] {
            b.add_limit_order(Order {
                id,
                agent_id: 1,
                side,
                price,
                quantity: 5,
                timestamp: 0,
            })
            .unwrap();
        }
        b
    }

    fn placed(actions: &[AgentAction]) -> Option<Order> {
        actions.iter().find_map(|a| match a {
            AgentAction::PlaceOrder(o) => Some(*o),
            _ => None,
        })
    }

    /// Without observation noise: V = 100,010 and the best ask at 100,005 is
    /// 5 ticks cheap, so it buys with the limit V − edge = 100,008.
    #[test]
    fn buys_below_value_with_a_capped_price() {
        let mut a = agent(0);
        let mut rng = StdRng::seed_from_u64(1);
        let o = placed(&a.pop_actions(&mut rng, &book(99_995, 100_005), 100_010)).unwrap();
        assert_eq!(o.side, Side::Bid);
        assert_eq!(o.price, 100_008);
    }

    #[test]
    fn sells_above_value_with_a_capped_price() {
        let mut a = agent(0);
        let mut rng = StdRng::seed_from_u64(1);
        let o = placed(&a.pop_actions(&mut rng, &book(100_020, 100_030), 100_010)).unwrap();
        assert_eq!(o.side, Side::Ask);
        assert_eq!(o.price, 100_012);
    }

    /// Within `edge` of the value on both sides it does nothing.
    #[test]
    fn does_not_trade_inside_the_edge() {
        let mut a = agent(0);
        let mut rng = StdRng::seed_from_u64(1);
        // Ask 100,009 > 100,008 and bid 100,011 < 100,012.
        let b = book(100_007, 100_009);
        assert!(a.pop_actions(&mut rng, &b, 100_010).is_empty());
    }

    /// With observation noise the side still follows the value: over many
    /// arrivals against a touch 10 ticks below V, every order is a buy capped
    /// within noise + edge of V.
    #[test]
    fn noisy_observation_stays_on_the_side_of_the_value() {
        let mut a = agent(2);
        let mut rng = StdRng::seed_from_u64(5);
        let b = book(99_990, 100_000);
        let mut buys = 0;
        for _ in 0..500 {
            let actions = a.pop_actions(&mut rng, &b, 100_010);
            if let Some(o) = placed(&actions) {
                assert_eq!(o.side, Side::Bid);
                assert!((100_006..=100_010).contains(&o.price), "{}", o.price);
                buys += 1;
            }
            // Its previous order is cancelled at the next arrival.
            a.resting = None;
        }
        assert_eq!(buys, 500);
    }

    /// A remainder left in the book is cancelled at the next arrival, before
    /// anything else.
    #[test]
    fn cancels_its_remainder_first() {
        let mut a = agent(0);
        let mut rng = StdRng::seed_from_u64(1);
        let first = placed(&a.pop_actions(&mut rng, &book(99_995, 100_005), 100_010)).unwrap();
        let second = a.pop_actions(&mut rng, &book(99_995, 100_005), 100_010);
        assert_eq!(
            second[0],
            AgentAction::CancelOrder {
                timestamp: second[0].timestamp(),
                order_id: first.id
            }
        );
        a.on_fill(placed(&second).unwrap().id, true);
        let third = a.pop_actions(&mut rng, &book(100_007, 100_009), 100_010);
        assert!(third.is_empty(), "nothing rests, nothing to trade");
    }

    /// Its own resting order is not mistaken for the other agents' touch.
    #[test]
    fn ignores_its_own_resting_order() {
        let mut a = agent(0);
        let mut rng = StdRng::seed_from_u64(1);
        let mut b = book(99_995, 100_009);
        // Its own ask at 100,001 would look like a cheap ask.
        b.add_limit_order(Order {
            id: order_id(2, 99),
            agent_id: 2,
            side: Side::Ask,
            price: 100_001,
            quantity: 5,
            timestamp: 0,
        })
        .unwrap();
        assert!(placed(&a.pop_actions(&mut rng, &b, 100_010)).is_none());
    }

    #[test]
    fn test_determinism() {
        let mut a1 = agent(2);
        let mut a2 = agent(2);
        let mut r1 = StdRng::seed_from_u64(42);
        let mut r2 = StdRng::seed_from_u64(42);
        let b = book(99_990, 100_000);
        for k in 0..100 {
            let v = 99_990 + (k % 25);
            assert_eq!(
                a1.pop_actions(&mut r1, &b, v),
                a2.pop_actions(&mut r2, &b, v)
            );
        }
    }
}
