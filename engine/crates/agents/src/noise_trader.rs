use crate::action::{
    join_ask, join_bid, micros, table_draw, take_ask, take_bid, AgentAction, IMBALANCE_TICKS,
};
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
///
/// With [`with_placement`](Self::with_placement), a passive order is placed d
/// ticks behind the best price on its side instead of joining it, d drawn
/// from a truncated power law P(d) ∝ (d + 1)^−(1+μ), d = 0 … D, from a
/// generator of its own. Without it, every passive order joins the best price.
/// With [`with_touch_join`](Self::with_touch_join) q > 0, a passive order
/// joins the best price with probability q and otherwise draws d as above.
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
    /// Cumulative probabilities of d = 0 … D and the generator of d; `None`:
    /// every passive order joins the best price.
    placement: Option<(Vec<f64>, StdRng)>,
    /// Probability that a passive order joins the best price before d is drawn.
    touch_join: f64,
    /// Size range of passive orders; `None`: the same as crossing orders.
    passive_qty: Option<(u64, u64)>,
    /// Quantile tables of passive and crossing order sizes; when set, they replace the
    /// uniform ranges.
    size_tables: Option<(&'static [u64], &'static [u64])>,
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
            placement: None,
            touch_join: 0.0,
            passive_qty: None,
            size_tables: None,
        }
    }

    /// Draw passive and crossing order sizes from quantile tables
    /// ([`table_draw`](crate::action::table_draw)) instead of uniform ranges. One draw either
    /// way from the order stream's generator.
    pub fn with_size_tables(mut self, passive: &'static [u64], crossing: &'static [u64]) -> Self {
        self.size_tables = Some((passive, crossing));
        self
    }

    /// Place each passive order d ticks behind the best price on its side,
    /// d = 0 … `max_distance` with P(d) ∝ (d + 1)^−(1 + `exponent`), using
    /// `rng` for d only. A `max_distance` of 0 or below leaves every passive
    /// order joining the best price.
    pub fn with_placement(mut self, max_distance: i64, exponent: f64, rng: StdRng) -> Self {
        self.placement = (max_distance > 0).then(|| {
            let weights: Vec<f64> = (0..=max_distance)
                .map(|d| ((d + 1) as f64).powf(-(1.0 + exponent)))
                .collect();
            let total: f64 = weights.iter().sum();
            let mut acc = 0.0;
            let cumulative = weights
                .iter()
                .map(|w| {
                    acc += w / total;
                    acc
                })
                .collect();
            (cumulative, rng)
        });
        self
    }

    /// Join the best price with probability `q` (clamped to 0 … 1) before
    /// drawing d from the placement law, with the placement's generator. At
    /// q = 0 no draw is made, so the placement's stream is unchanged.
    pub fn with_touch_join(mut self, q: f64) -> Self {
        self.touch_join = if q.is_finite() {
            q.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self
    }

    /// Draw the sizes of passive orders uniformly from `min_qty` … `max_qty`
    /// lots instead of the crossing orders' range. One draw either way, so
    /// the order stream's generator advances as before.
    pub fn with_passive_sizes(mut self, min_qty: u64, max_qty: u64) -> Self {
        self.passive_qty = (min_qty >= 1 && max_qty >= min_qty).then_some((min_qty, max_qty));
        self
    }

    /// Ticks behind the best price for the next passive order.
    fn passive_distance(&mut self) -> i64 {
        match self.placement.as_mut() {
            None => 0,
            Some((cumulative, rng)) => {
                if self.touch_join > 0.0 && rng.random::<f64>() < self.touch_join {
                    return 0;
                }
                let u: f64 = rng.random();
                // The last entry is 1 up to rounding; an index past it is D.
                cumulative
                    .iter()
                    .position(|&c| u < c)
                    .unwrap_or(cumulative.len() - 1) as i64
            }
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

        let quantity = match self.size_tables {
            Some((passive, crossing)) => table_draw(
                if crosses_spread { crossing } else { passive },
                rng.random(),
            ),
            None => {
                let (lo, hi) = match self.passive_qty {
                    Some(range) if !crosses_spread => range,
                    _ => (self.min_qty, self.max_qty),
                };
                rng.random_range(lo..=hi)
            }
        };

        let price = match (is_bid, crosses_spread) {
            (true, true) => take_ask(book, 100_000),
            (true, false) => (join_bid(book, 99_990) - self.passive_distance()).max(1),
            (false, true) => take_bid(book, 100_000),
            (false, false) => join_ask(book, 100_010) + self.passive_distance(),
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

    /// A book with a bid at 99,990 and an ask at 100,010, 100 lots each.
    fn two_sided_book() -> OrderBook {
        let mut book = OrderBook::new();
        for (id, side, price) in [(1, Side::Bid, 99_990), (2, Side::Ask, 100_010)] {
            book.add_limit_order(Order {
                id,
                agent_id: 9,
                side,
                price,
                quantity: 100,
                timestamp: 0,
            })
            .unwrap();
        }
        book
    }

    /// Passive orders are placed d ticks behind the best price of their
    /// side, d = 0 … D, with frequencies P(d) ∝ (d + 1)^−(1+μ); crossing
    /// orders are not moved. Expected for D = 20, μ = 0.6: P(0) = 0.4947,
    /// P(1) = 0.1632, P(2) = 0.0853, P(20) = 0.0038 (computed from the
    /// formula); 40,000 passive orders, so each share is within 0.01.
    #[test]
    fn passive_orders_follow_the_placement_law() {
        let book = two_sided_book();
        let mut agent = NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.2, 10, 50, 1)
            .with_placement(20, 0.6, StdRng::seed_from_u64(11));
        let mut rng = StdRng::seed_from_u64(5);
        let mut counts = [0u64; 21];
        let mut passive = 0;
        while passive < 40_000 {
            let Some(AgentAction::PlaceOrder(o)) = agent.pop_action(&mut rng, &book) else {
                continue;
            };
            let d = match o.side {
                Side::Bid if o.price <= 99_990 => 99_990 - o.price,
                Side::Ask if o.price >= 100_010 => o.price - 100_010,
                // A crossing order takes the other side's best price.
                Side::Bid => {
                    assert_eq!(o.price, 100_010);
                    continue;
                }
                Side::Ask => {
                    assert_eq!(o.price, 99_990);
                    continue;
                }
            };
            assert!((0..=20).contains(&d), "distance {d}");
            counts[d as usize] += 1;
            passive += 1;
        }
        let share = |d: usize| counts[d] as f64 / passive as f64;
        for (d, p) in [(0, 0.4947), (1, 0.1632), (2, 0.0853), (20, 0.0038)] {
            assert!((share(d) - p).abs() < 0.01, "d = {d}: {}", share(d));
        }
        assert!(counts.iter().all(|&c| c > 0));
    }

    /// Passive distances of `agent` for its first `n` passive orders on the
    /// book of `two_sided_book` (99,990 / 100,010).
    fn passive_distances(mut agent: NoiseTrader, n: usize) -> Vec<i64> {
        let book = two_sided_book();
        let mut rng = StdRng::seed_from_u64(5);
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let Some(AgentAction::PlaceOrder(o)) = agent.pop_action(&mut rng, &book) else {
                continue;
            };
            match o.side {
                Side::Bid if o.price <= 99_990 => out.push(99_990 - o.price),
                Side::Ask if o.price >= 100_010 => out.push(o.price - 100_010),
                _ => {}
            }
        }
        out
    }

    /// With touch-join probability q, P(0) = q + (1 − q)·P_law(0) and
    /// P(d) = (1 − q)·P_law(d) for d ≥ 1. For q = 0.4, D = 20, μ = 0.6:
    /// P(0) = 0.6968, P(1) = 0.0979, P(20) = 0.0023 (from the law's values
    /// above); 40,000 passive orders, each share within 0.01. At q = 0 the
    /// distances equal those without the option, draw for draw.
    #[test]
    fn touch_join_moves_passive_orders_to_the_best_price() {
        let make = || {
            NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.2, 10, 50, 1)
                .with_placement(20, 0.6, StdRng::seed_from_u64(11))
        };
        let d = passive_distances(make().with_touch_join(0.4), 40_000);
        let share = |k: i64| d.iter().filter(|&&x| x == k).count() as f64 / d.len() as f64;
        for (k, p) in [(0, 0.6968), (1, 0.0979), (20, 0.0023)] {
            assert!(
                (share(k) - p).abs() < 0.01,
                "d = {k}: {} against {p}",
                share(k)
            );
        }
        assert_eq!(
            passive_distances(make().with_touch_join(0.0), 5_000),
            passive_distances(make(), 5_000)
        );
        assert!(passive_distances(make().with_touch_join(1.0), 2_000)
            .iter()
            .all(|&x| x == 0));
    }

    /// The placement changes only the price of passive orders: times, sides,
    /// sizes and crossing decisions are those of the trader without it, and
    /// with D = 0 every order is identical.
    #[test]
    fn placement_leaves_the_order_stream_unchanged() {
        let book = two_sided_book();
        let make = |d| {
            NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.2, 10, 50, 1)
                .with_placement(d, 0.6, StdRng::seed_from_u64(3))
        };
        let (mut plain, mut placed, mut off) = (make(0), make(20), make(0));
        let (mut r1, mut r2, mut r3) = (
            StdRng::seed_from_u64(42),
            StdRng::seed_from_u64(42),
            StdRng::seed_from_u64(42),
        );
        let mut moved = 0;
        for _ in 0..2_000 {
            let a = plain.pop_action(&mut r1, &book);
            let b = placed.pop_action(&mut r2, &book);
            assert_eq!(off.pop_action(&mut r3, &book), a);
            match (a, b) {
                (Some(AgentAction::PlaceOrder(a)), Some(AgentAction::PlaceOrder(b))) => {
                    assert_eq!(
                        (a.id, a.side, a.quantity, a.timestamp),
                        (b.id, b.side, b.quantity, b.timestamp)
                    );
                    if a.price != b.price {
                        moved += 1;
                        // Only passive orders move, and only away from the touch.
                        assert!(matches!(
                            (a.side, a.price),
                            (Side::Bid, 99_990) | (Side::Ask, 100_010)
                        ));
                        assert!(
                            (b.price - a.price).signum()
                                == if a.side == Side::Bid { -1 } else { 1 }
                        );
                    }
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(moved > 500, "{moved} orders moved");
    }

    /// Passive orders draw their size from their own range, crossing orders
    /// from the trader's; one draw either way.
    #[test]
    fn passive_sizes_have_their_own_range() {
        let book = two_sided_book();
        let mut agent = NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.2, 10, 50, 1)
            .with_passive_sizes(100, 200);
        let mut rng = StdRng::seed_from_u64(6);
        let (mut passive, mut crossing) = (0, 0);
        for _ in 0..2_000 {
            if let Some(AgentAction::PlaceOrder(o)) = agent.pop_action(&mut rng, &book) {
                let crosses = matches!(
                    (o.side, o.price),
                    (Side::Bid, 100_010) | (Side::Ask, 99_990)
                );
                if crosses {
                    assert!((10..=50).contains(&o.quantity));
                    crossing += 1;
                } else {
                    assert!((100..=200).contains(&o.quantity));
                    passive += 1;
                }
            }
        }
        assert!(passive > 1_000 && crossing > 200);
    }

    /// With size tables, passive orders take their sizes from the passive table and
    /// crossing orders from the crossing table, each a step draw that never reaches the
    /// last point; the uniform ranges are not used.
    #[test]
    fn size_tables_replace_the_ranges() {
        static PASSIVE: [u64; 3] = [100, 300, 9_999];
        static CROSSING: [u64; 3] = [1, 7, 9_999];
        let book = two_sided_book();
        let mut agent = NoiseTrader::new(HawkesSimulator::new(1.0, 0.5, 1.5), 0.5, 0.2, 10, 50, 1)
            .with_size_tables(&PASSIVE, &CROSSING);
        let mut rng = StdRng::seed_from_u64(6);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..2_000 {
            if let Some(AgentAction::PlaceOrder(o)) = agent.pop_action(&mut rng, &book) {
                let crosses = matches!(
                    (o.side, o.price),
                    (Side::Bid, 100_010) | (Side::Ask, 99_990)
                );
                assert!(
                    if crosses { [1, 7] } else { [100, 300] }.contains(&o.quantity),
                    "{crosses} {}",
                    o.quantity
                );
                seen.insert(o.quantity);
            }
        }
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), vec![1, 7, 100, 300]);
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
