use crate::action::{
    join_ask, join_bid, micros, table_draw, take_ask, take_bid, AgentAction, IMBALANCE_TICKS,
};
use crate::hawkes::HawkesSimulator;
use rand::rngs::StdRng;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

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
///
/// With [`with_following`](Self::with_following), its quotes follow the
/// fundamental value V with a lag. At the times of a Poisson stream it compares
/// V with the book's mid and, if they differ, cancels all its resting orders and
/// places them again nearer to V, every one moved by the same number of ticks:
/// the book's shape is kept and its place changes. An order that joins the
/// touch while the spread is wider than one tick is then placed inside it, at
/// the tick next to V. Without it, resting orders stay where they were placed.
///
/// With [`with_informed_quotes`](Self::with_informed_quotes), resting orders of
/// people who observe V with an error arrive besides its own, on the side that
/// observation favours, so that displayed depth says something about V.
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
    /// Resting orders given a lifetime, with their expiry (the same bits).
    resting: BTreeMap<u64, u64>,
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
    following: Option<Following>,
    crossing_runs: Option<CrossingRuns>,
    informed: Option<InformedQuotes>,
}

/// Resting orders of people who observe V ([`NoiseTrader::with_informed_quotes`]).
struct InformedQuotes {
    /// Mean number per second.
    rate: f64,
    error: i64,
    /// Mean lifetime in seconds; `None`: that of the other orders.
    mean_lifetime: Option<f64>,
    next_time: f64,
    rng: StdRng,
}

impl InformedQuotes {
    fn draw_next(&mut self) {
        // Exponential by inversion, as the lifetimes.
        let u: f64 = self.rng.random();
        self.next_time += -(1.0 - u).ln() / self.rate;
    }

    /// True for a bid: V plus the error is above the mid. A fair coin when it is
    /// at the mid or the book lacks a side.
    fn is_bid(&mut self, book: &OrderBook, value: i64) -> bool {
        let coin = self.rng.random_bool(0.5);
        let observed = value + self.rng.random_range(-self.error..=self.error);
        let Some((bid, ask)) = book.best_bid().zip(book.best_ask()) else {
            return coin;
        };
        // Twice the distance from the mid, which can lie between two ticks.
        match (2 * observed).cmp(&(bid + ask)) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => coin,
        }
    }
}

/// Runs of crossing orders of one side ([`NoiseTrader::with_crossing_runs`]).
struct CrossingRuns {
    /// P(a run has at least n orders) = n^−`exponent`.
    exponent: f64,
    /// Side of the current run (true: buys) and orders left in it.
    is_bid: bool,
    left: u64,
    rng: StdRng,
}

impl CrossingRuns {
    /// The side of the next crossing order; `drawn` starts a new run.
    fn next_side(&mut self, drawn: bool) -> bool {
        if self.left == 0 {
            let u: f64 = self.rng.random();
            // 1 − u is in (0, 1]; the cast saturates.
            self.left = ((1.0 - u).powf(-1.0 / self.exponent) as u64).max(1);
            self.is_bid = drawn;
        }
        self.left -= 1;
        self.is_bid
    }
}

/// State of the following of V ([`NoiseTrader::with_following`]).
struct Following {
    /// Mean number of comparisons with V per second.
    rate: f64,
    /// Share of the distance to V closed at each, in whole ticks, at least one.
    fraction: f64,
    next_time: f64,
    rng: StdRng,
}

impl Following {
    fn draw_next(&mut self) {
        // Exponential by inversion, as the lifetimes.
        let u: f64 = self.rng.random();
        self.next_time += -(1.0 - u).ln() / self.rate;
    }

    /// Ticks to move for a distance `gap` from the mid to V.
    fn shift(&self, gap: i64) -> i64 {
        if gap == 0 {
            return 0;
        }
        let size = gap.abs();
        gap.signum() * ((self.fraction * size as f64).round() as i64).clamp(1, size)
    }
}

/// Ticks behind the best price: 0 with probability `touch_join`, else drawn from
/// the placement law's cumulative probabilities.
fn distance(cumulative: &[f64], touch_join: f64, rng: &mut StdRng) -> i64 {
    if touch_join > 0.0 && rng.random::<f64>() < touch_join {
        return 0;
    }
    let u: f64 = rng.random();
    // The last entry is 1 up to rounding; an index past it is D.
    cumulative
        .iter()
        .position(|&c| u < c)
        .unwrap_or(cumulative.len() - 1) as i64
}

/// Price of a passive order `d` ticks behind the best price on its side.
fn passive_price(book: &OrderBook, is_bid: bool, d: i64) -> i64 {
    if is_bid {
        (join_bid(book, 99_990) - d).max(1)
    } else {
        join_ask(book, 100_010) + d
    }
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
            resting: BTreeMap::new(),
            placement: None,
            touch_join: 0.0,
            passive_qty: None,
            size_tables: None,
            following: None,
            crossing_runs: None,
            informed: None,
        }
    }

    /// Keep the side of crossing orders for runs of L orders, P(L ≥ n) =
    /// n^−`exponent`, as when large orders are traded in pieces (Lillo and
    /// Farmer 2004); the side of a run is drawn as that of a single crossing
    /// order is without runs. `rng` draws the lengths only. An exponent of 0 or
    /// below leaves it off and draws nothing.
    pub fn with_crossing_runs(mut self, exponent: f64, rng: StdRng) -> Self {
        self.crossing_runs = (exponent > 0.0 && exponent.is_finite()).then_some(CrossingRuns {
            exponent,
            is_bid: true,
            left: 0,
            rng,
        });
        self
    }

    /// Add resting orders of people who observe V plus an error uniform on
    /// −`error` … `error`, `rate` per second as a Poisson stream: a bid if the
    /// observation is above the book's mid, an ask if below. Their sizes,
    /// distances and lifetimes follow the laws of the other passive orders.
    /// `rng` makes every draw for them, so the other orders keep their
    /// streams. A rate of 0 or below leaves it off and draws nothing.
    pub fn with_informed_quotes(mut self, rate: f64, error: i64, rng: StdRng) -> Self {
        self.informed = (rate > 0.0 && rate.is_finite()).then(|| {
            let mut q = InformedQuotes {
                rate,
                error: error.max(0),
                mean_lifetime: None,
                next_time: 0.0,
                rng,
            };
            q.draw_next();
            q
        });
        self
    }

    /// Give those orders lifetimes with a mean of their own, in seconds. 0 or
    /// below keeps the mean of the other orders. Needs
    /// [`with_cancellation`](Self::with_cancellation) as well.
    pub fn with_informed_lifetime(mut self, mean: f64) -> Self {
        if let Some(q) = self.informed.as_mut() {
            q.mean_lifetime = (mean > 0.0 && mean.is_finite()).then_some(mean);
        }
        self
    }

    /// Follow V: compare it with the mid at `rate` per second and move all
    /// resting orders towards it by `fraction` of the distance (0 … 1; at least
    /// one tick), using `rng` for the times only. Needs
    /// [`with_cancellation`](Self::with_cancellation), which tracks the resting
    /// orders. A rate of 0 or below leaves it off and draws nothing.
    pub fn with_following(mut self, rate: f64, fraction: f64, rng: StdRng) -> Self {
        self.following = (rate > 0.0 && rate.is_finite()).then(|| {
            let mut f = Following {
                rate,
                fraction: if fraction.is_finite() {
                    fraction.clamp(0.0, 1.0)
                } else {
                    1.0
                },
                next_time: 0.0,
                rng,
            };
            f.draw_next();
            f
        });
        self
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
            Some((cumulative, rng)) => distance(cumulative, self.touch_join, rng),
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
            if self.resting.get(&id) == Some(&bits) {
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

    /// Time of its next event: the next arrival, or an earlier expiry,
    /// comparison with V or informed order.
    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let t = self.next_order_time(rng);
        let t = match &self.following {
            Some(f) if f.next_time < t => f.next_time,
            _ => t,
        };
        match &self.informed {
            Some(q) if q.next_time < t => q.next_time,
            _ => t,
        }
    }

    fn next_order_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let arrival = self.next_arrival(rng);
        match self.next_expiry() {
            Some((expiry, _)) if expiry <= arrival => expiry,
            _ => arrival,
        }
    }

    /// The actions of its next event, given the fundamental value at its time:
    /// the one of [`pop_action`](Self::pop_action), or the moves of a
    /// comparison with V.
    pub fn pop_actions<R: RngExt>(
        &mut self,
        rng: &mut R,
        book: &OrderBook,
        fundamental: i64,
    ) -> Vec<AgentAction> {
        let t = self.next_event_time(rng);
        if self.informed.as_ref().is_some_and(|q| q.next_time == t) {
            return self.place_informed(book, fundamental).into_iter().collect();
        }
        let t = self.next_order_time(rng);
        if let Some(f) = self.following.as_mut().filter(|f| f.next_time < t) {
            let timestamp = micros(f.next_time);
            f.draw_next();
            let Some((bid, ask)) = book.best_bid().zip(book.best_ask()) else {
                return Vec::new();
            };
            let shift = f.shift(fundamental - (bid + ask).div_euclid(2));
            return self.move_orders(book, shift, timestamp);
        }
        self.pop(rng, book, Some(fundamental)).into_iter().collect()
    }

    /// The next order of someone who observes V.
    fn place_informed(&mut self, book: &OrderBook, value: i64) -> Option<AgentAction> {
        let q = self.informed.as_mut()?;
        let time = q.next_time;
        q.draw_next();
        let is_bid = q.is_bid(book, value);
        let (lo, hi) = self.passive_qty.unwrap_or((self.min_qty, self.max_qty));
        let quantity = match self.size_tables {
            Some((passive, _)) => table_draw(passive, q.rng.random()),
            None => q.rng.random_range(lo..=hi),
        };
        let d = match &self.placement {
            Some((cumulative, _)) => distance(cumulative, self.touch_join, &mut q.rng),
            None => 0,
        };
        let u: f64 = q.rng.random();
        let own_mean = q.mean_lifetime;
        let order = Order {
            id: order_id(self.agent_id, self.next_seq),
            agent_id: self.agent_id,
            side: if is_bid { Side::Bid } else { Side::Ask },
            price: passive_price(book, is_bid, d),
            quantity,
            timestamp: micros(time),
        };
        self.next_seq += 1;
        if let Some((mean, _)) = self.cancellation {
            let mean = own_mean.unwrap_or(mean);
            self.expire(order.id, time - mean * (1.0 - u).ln());
        }
        Some(AgentAction::PlaceOrder(order))
    }

    fn expire(&mut self, id: u64, at: f64) {
        self.expiries.push(Reverse((at.to_bits(), id)));
        self.resting.insert(id, at.to_bits());
    }

    /// Cancels every resting order and places it again `shift` ticks away, in
    /// order of age, with what is left of its quantity and its expiry. The new
    /// orders do not trade: a price that would reach the other agents' best
    /// opposite price stops one tick before it. An order whose price would fall
    /// below one tick is only cancelled.
    fn move_orders(&mut self, book: &OrderBook, shift: i64, timestamp: u64) -> Vec<AgentAction> {
        if shift == 0 {
            return Vec::new();
        }
        let highest_bid = book.best_ask_excluding(self.agent_id).map(|p| p - 1);
        let lowest_ask = book.best_bid_excluding(self.agent_id).map(|p| p + 1);
        let old = std::mem::take(&mut self.resting);
        let mut actions = Vec::with_capacity(2 * old.len());
        let mut placed = Vec::with_capacity(old.len());
        for (id, expiry) in old {
            let Some(order) = book.order(id) else {
                continue;
            };
            actions.push(AgentAction::CancelOrder {
                timestamp,
                order_id: id,
            });
            let moved = order.price + shift;
            let price = match order.side {
                Side::Bid => highest_bid.map_or(moved, |p| moved.min(p)),
                Side::Ask => lowest_ask.map_or(moved, |p| moved.max(p)),
            };
            if price < 1 {
                continue;
            }
            let id = order_id(self.agent_id, self.next_seq);
            self.next_seq += 1;
            self.resting.insert(id, expiry);
            self.expiries.push(Reverse((expiry, id)));
            placed.push(AgentAction::PlaceOrder(Order {
                id,
                price,
                timestamp,
                ..*order
            }));
        }
        // Every cancel first, so no order meets one of its own at an old price.
        actions.append(&mut placed);
        actions
    }

    /// The action of its next arrival or expiry: a cancel at an expiry,
    /// otherwise a new order.
    pub fn pop_action<R: RngExt>(&mut self, rng: &mut R, book: &OrderBook) -> Option<AgentAction> {
        self.pop(rng, book, None)
    }

    /// Price of a passive order that joins the touch while following V: inside
    /// a spread wider than one tick, the tick next to V (a bid at V, an ask at
    /// V + 1), otherwise `None`.
    fn price_inside(&self, book: &OrderBook, is_bid: bool, value: Option<i64>) -> Option<i64> {
        let value = value.filter(|_| self.following.is_some())?;
        let (bid, ask) = book.best_bid().zip(book.best_ask())?;
        if ask - bid < 2 {
            return None;
        }
        Some(if is_bid {
            value.clamp(bid, ask - 1)
        } else {
            (value + 1).clamp(bid + 1, ask)
        })
    }

    fn pop<R: RngExt>(
        &mut self,
        rng: &mut R,
        book: &OrderBook,
        value: Option<i64>,
    ) -> Option<AgentAction> {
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
        let drawn = rng.random_bool(p_bid);
        let is_bid = match self.crossing_runs.as_mut() {
            Some(runs) if crosses_spread => runs.next_side(drawn),
            _ => drawn,
        };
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
            (false, true) => take_bid(book, 100_000),
            (_, false) => {
                let d = self.passive_distance();
                match self.price_inside(book, is_bid, value).filter(|_| d == 0) {
                    Some(inside) => inside,
                    None => passive_price(book, is_bid, d),
                }
            }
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
            self.expire(order.id, expiry);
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

    fn rest(book: &mut OrderBook, id: u64, agent_id: u32, side: Side, price: i64, quantity: u64) {
        let order = Order {
            id,
            agent_id,
            side,
            price,
            quantity,
            timestamp: 0,
        };
        book.add_limit_order(order).unwrap();
    }

    /// A follower with two bids and an ask of its own (agent 1) resting.
    fn follower(fraction: f64) -> (NoiseTrader, StdRng, OrderBook) {
        let (agent, rng) = setup_agent();
        let mut agent = agent
            .with_cancellation(1e9, StdRng::seed_from_u64(1))
            .with_following(1e9, fraction, StdRng::seed_from_u64(2));
        let mut book = OrderBook::new();
        for (id, side, price, quantity) in [
            (1, Side::Bid, 100, 7),
            (2, Side::Bid, 97, 8),
            (3, Side::Ask, 101, 9),
        ] {
            rest(&mut book, id, 1, side, price, quantity);
            agent.resting.insert(id, 1e9f64.to_bits());
        }
        (agent, rng, book)
    }

    fn placed(actions: &[AgentAction]) -> Vec<(i64, u64)> {
        actions
            .iter()
            .filter_map(|a| match a {
                AgentAction::PlaceOrder(o) => Some((o.price, o.quantity)),
                AgentAction::CancelOrder { .. } => None,
            })
            .collect()
    }

    #[test]
    fn following_moves_every_order_by_the_same_ticks() {
        // Mid 100 (rounded down), V = 110: a fraction of 0.5 moves 5 ticks.
        for (fraction, value, shift) in [
            (1.0, 110, 10),
            (0.5, 110, 5),
            (0.5, 90, -5),
            (0.01, 110, 1), // at least one tick
            (0.01, 90, -1),
        ] {
            let (mut agent, mut rng, mut book) = follower(fraction);
            let actions = agent.pop_actions(&mut rng, &book, value);
            assert_eq!(
                placed(&actions),
                [(100 + shift, 7), (97 + shift, 8), (101 + shift, 9)]
            );
            // Cancels of all three old orders come first.
            for (a, id) in actions.iter().zip([1, 2, 3]) {
                assert!(matches!(a, AgentAction::CancelOrder { order_id, .. } if *order_id == id));
            }
            assert_eq!(actions.len(), 6);
            // The new orders are tracked, with the old expiries, and the next
            // comparison moves them, not the old ones.
            for a in &actions {
                match a {
                    AgentAction::PlaceOrder(o) => {
                        assert!(book.add_limit_order(*o).unwrap().is_empty());
                        assert_eq!(agent.resting.get(&o.id), Some(&1e9f64.to_bits()));
                    }
                    AgentAction::CancelOrder { order_id, .. } => {
                        book.cancel_order(*order_id).unwrap();
                    }
                }
            }
            assert_eq!(agent.resting.len(), 3);
        }
    }

    #[test]
    fn following_rests_when_the_mid_is_at_the_value_or_a_side_is_empty() {
        let (mut agent, mut rng, mut book) = follower(1.0);
        assert!(agent.pop_actions(&mut rng, &book, 100).is_empty());
        assert_eq!(agent.resting.len(), 3);
        book.cancel_order(3).unwrap();
        assert!(agent.pop_actions(&mut rng, &book, 150).is_empty());
        assert_eq!(agent.resting.len(), 3);
    }

    #[test]
    fn moved_orders_do_not_reach_the_other_agents_quotes() {
        let (mut agent, mut rng, mut book) = follower(1.0);
        rest(&mut book, 50, 5, Side::Ask, 104, 1);
        rest(&mut book, 51, 5, Side::Bid, 95, 1);
        let up = agent.pop_actions(&mut rng, &book, 110);
        assert_eq!(placed(&up), [(103, 7), (103, 8), (111, 9)]);
        let (mut agent, mut rng, mut book) = follower(1.0);
        rest(&mut book, 50, 5, Side::Ask, 104, 1);
        rest(&mut book, 51, 5, Side::Bid, 95, 1);
        let down = agent.pop_actions(&mut rng, &book, 90);
        assert_eq!(placed(&down), [(90, 7), (87, 8), (96, 9)]);
    }

    #[test]
    fn an_order_moved_below_one_tick_is_only_cancelled() {
        let (mut agent, mut rng, book) = follower(1.0);
        let actions = agent.pop_actions(&mut rng, &book, 3);
        // Shift −97: the bids would go to 3 and 0, the ask to 4.
        assert_eq!(placed(&actions), [(3, 7), (4, 9)]);
        assert_eq!(actions.len(), 5);
        assert_eq!(agent.resting.len(), 2);
    }

    #[test]
    fn a_follower_joins_inside_a_wide_spread_next_to_the_value() {
        let (agent, _, _) = follower(1.0);
        let mut book = OrderBook::new();
        rest(&mut book, 1, 0, Side::Bid, 100, 1);
        rest(&mut book, 2, 0, Side::Ask, 110, 1);
        for (value, bid, ask) in [(104, 104, 105), (90, 100, 101), (200, 109, 110)] {
            assert_eq!(agent.price_inside(&book, true, Some(value)), Some(bid));
            assert_eq!(agent.price_inside(&book, false, Some(value)), Some(ask));
        }
        assert_eq!(agent.price_inside(&book, true, None), None);
        let (plain, _) = setup_agent();
        assert_eq!(plain.price_inside(&book, true, Some(104)), None);
        rest(&mut book, 3, 0, Side::Ask, 101, 1);
        assert_eq!(agent.price_inside(&book, true, Some(104)), None);
    }

    #[test]
    fn comparisons_come_at_the_stated_rate_and_orders_are_unchanged_between_them() {
        let (plain, mut rng_plain) = setup_agent();
        let mut plain = plain.with_cancellation(0.5, StdRng::seed_from_u64(1));
        let (agent, mut rng) = setup_agent();
        let mut agent = agent
            .with_cancellation(0.5, StdRng::seed_from_u64(1))
            .with_following(4.0, 1.0, StdRng::seed_from_u64(2));
        let book = OrderBook::new();
        let (mut comparisons, mut t) = (0, 0.0);
        while t < 1_000.0 {
            t = agent.next_event_time(&mut rng);
            let order_time = agent.next_order_time(&mut rng);
            let actions = agent.pop_actions(&mut rng, &book, 5);
            if t < order_time {
                comparisons += 1;
                assert!(actions.is_empty()); // the book is empty
            } else {
                assert_eq!(
                    actions,
                    Vec::from_iter(plain.pop_action(&mut rng_plain, &book))
                );
            }
        }
        // Poisson with mean 4 000: 5 standard deviations are 316.
        assert!((3_684..=4_316).contains(&comparisons), "{comparisons}");
    }

    /// The sign autocorrelation of runs with P(L ≥ n) = n^−α is
    /// Σ_{n>l} n^−α / ζ(α); α = 2.5 has a finite variance of the run length.
    #[test]
    fn crossing_runs_have_the_stated_sign_autocorrelation() {
        let (mut agent, mut rng) = setup_agent();
        agent.p_cross_spread = 1.0;
        let mut agent = agent.with_crossing_runs(2.5, StdRng::seed_from_u64(3));
        let book = OrderBook::new();
        let n = 200_000;
        let signs: Vec<f64> = (0..n)
            .map(|_| match agent.pop_action(&mut rng, &book) {
                Some(AgentAction::PlaceOrder(o)) if o.side == Side::Bid => 1.0,
                _ => -1.0,
            })
            .collect();
        let tail = |from: u32| {
            (from..100_000)
                .map(|k| f64::from(k).powf(-2.5))
                .sum::<f64>()
        };
        for lag in [1usize, 3] {
            let c = signs
                .iter()
                .zip(&signs[lag..])
                .map(|(a, b)| a * b)
                .sum::<f64>()
                / (n - lag) as f64;
            let want = tail(lag as u32 + 1) / tail(1);
            assert!((c - want).abs() < 0.015, "lag {lag}: {c} against {want}");
        }
    }

    #[test]
    fn runs_leave_passive_orders_and_the_main_generator_unchanged() {
        let (plain, mut r1) = setup_agent();
        let mut plain = plain.with_crossing_runs(0.0, StdRng::seed_from_u64(3));
        let (runs, mut r2) = setup_agent();
        let mut runs = runs.with_crossing_runs(1.2, StdRng::seed_from_u64(3));
        let mut book = OrderBook::new();
        rest(&mut book, 1, 0, Side::Bid, 100, 1);
        rest(&mut book, 2, 0, Side::Ask, 103, 1);
        let mut changed = 0;
        for _ in 0..5_000 {
            let (a, b) = (
                plain.pop_action(&mut r1, &book),
                runs.pop_action(&mut r2, &book),
            );
            let (Some(AgentAction::PlaceOrder(a)), Some(AgentAction::PlaceOrder(b))) = (a, b)
            else {
                panic!("an order each time");
            };
            assert_eq!((a.timestamp, a.quantity), (b.timestamp, b.quantity));
            let crossing = (a.side == Side::Bid) == (a.price == 103);
            if crossing {
                changed += u32::from(a.side != b.side);
            } else {
                assert_eq!(a, b);
            }
        }
        assert!(changed > 100, "{changed}");
    }

    /// Bid 100, ask 103: the mid is 101.5.
    fn wide_book() -> OrderBook {
        let mut book = OrderBook::new();
        rest(&mut book, 1, 0, Side::Bid, 100, 1);
        rest(&mut book, 2, 0, Side::Ask, 103, 1);
        book
    }

    fn observers(rate: f64, error: i64) -> (NoiseTrader, StdRng) {
        let (a, rng) = setup_agent();
        let a = a
            .with_cancellation(5.0, StdRng::seed_from_u64(1))
            .with_placement(20, 0.6, StdRng::seed_from_u64(2))
            .with_informed_quotes(rate, error, StdRng::seed_from_u64(3));
        (a, rng)
    }

    fn first_order(actions: &[AgentAction]) -> Option<Order> {
        actions.iter().find_map(|a| match a {
            AgentAction::PlaceOrder(o) => Some(*o),
            AgentAction::CancelOrder { .. } => None,
        })
    }

    /// The orders of people who observe V, `n` of them, in a book that stays.
    fn informed_orders(error: i64, value: i64, book: &OrderBook, n: usize) -> Vec<Order> {
        // So many that the others hardly ever arrive between them.
        let (mut a, _) = observers(1e6, error);
        (0..n)
            .filter_map(|_| first_order(a.place_informed(book, value).as_slice()))
            .collect()
    }

    /// Without error only bids just above the mid and only asks just below it.
    /// With an error of 2 ticks and V at 102, 100 and 101 of the observations
    /// 100 ... 104 are below 101.5: 3 in 5 are bids.
    #[test]
    fn informed_quotes_rest_on_the_side_the_value_favours() {
        let book = wide_book();
        let bids = |error, value, book: &OrderBook| {
            let o = informed_orders(error, value, book, 4_000);
            assert_eq!(o.len(), 4_000);
            o.iter().filter(|o| o.side == Side::Bid).count() as f64 / 4_000.0
        };
        assert_eq!(bids(0, 102, &book), 1.0);
        assert_eq!(bids(0, 101, &book), 0.0);
        assert!((bids(2, 102, &book) - 0.6).abs() < 0.025);
        // At the mid, or without one, a fair coin.
        let mut even = OrderBook::new();
        rest(&mut even, 1, 0, Side::Bid, 100, 1);
        assert!((bids(0, 200, &even) - 0.5).abs() < 0.025);
        rest(&mut even, 2, 0, Side::Ask, 102, 1);
        assert!((bids(0, 101, &even) - 0.5).abs() < 0.025);
    }

    /// Informed orders can have a mean lifetime of their own, 0.5 s here
    /// beside 5 s: a tenth of the lifetime for the same draws.
    #[test]
    fn informed_quotes_can_live_shorter() {
        let lifetimes = |own: f64| {
            let (agent, _) = setup_agent();
            let mut a = agent
                .with_cancellation(5.0, StdRng::seed_from_u64(9))
                .with_informed_quotes(2.0, 2, StdRng::seed_from_u64(3))
                .with_informed_lifetime(own);
            let book = OrderBook::new();
            let mut out = Vec::new();
            for _ in 0..500 {
                let placed = a.informed.as_ref().unwrap().next_time;
                a.place_informed(&book, 100_000).unwrap();
                let id = order_id(1, a.next_seq - 1);
                out.push(f64::from_bits(a.resting[&id]) - placed);
            }
            out
        };
        let (same, own, short) = (lifetimes(0.0), lifetimes(5.0), lifetimes(0.5));
        assert_eq!(same, own);
        for (a, b) in same.iter().zip(&short) {
            assert!((a - 10.0 * b).abs() < 1e-9, "{a} {b}");
        }
    }

    /// Sizes, distances and lifetimes follow the laws of the other passive
    /// orders: uniform 10 ... 50, P(0) of the placement law, mean 5 s.
    #[test]
    fn informed_quotes_look_like_the_other_passive_orders() {
        let book = wide_book();
        let (mut a, _) = observers(2.0, 0);
        let weights: f64 = (0..=20).map(|d| f64::from(d + 1).powf(-1.6)).sum();
        let (mut size, mut at_best, mut life, mut last) = (0.0, 0.0, 0.0, 0.0);
        let n = 20_000;
        for _ in 0..n {
            let o = first_order(a.place_informed(&book, 90).as_slice()).unwrap();
            assert!((10..=50).contains(&o.quantity) && (103..=123).contains(&o.price));
            size += o.quantity as f64;
            at_best += f64::from(u8::from(o.price == 103));
            last = o.timestamp as f64 / 1e6;
            life += f64::from_bits(a.resting[&o.id]) - last;
        }
        let n = f64::from(n);
        assert!((size / n - 30.0).abs() < 0.3, "{}", size / n);
        assert!(
            (at_best / n - 1.0 / weights).abs() < 0.01,
            "{}",
            at_best / n
        );
        assert!((life / n - 5.0).abs() < 0.12, "{}", life / n);
        assert!((n / last - 2.0).abs() < 0.05, "{} per second", n / last);
    }

    /// They come besides the other orders, which stay as they are, in order of
    /// time, and are cancelled once at the end of their lifetimes.
    #[test]
    fn informed_quotes_leave_the_other_orders_alone() {
        let book = wide_book();
        let ((mut plain, mut r1), (mut both, mut r2)) = (observers(0.0, 2), observers(3.0, 2));
        assert!(plain.informed.is_none(), "a rate of 0 is off");
        let key = |o: &Order| (o.timestamp, o.side, o.price, o.quantity);
        let run = |a: &mut NoiseTrader, rng: &mut StdRng, until: f64| {
            let (mut orders, mut open, mut last) = (Vec::new(), BTreeMap::new(), 0.0);
            loop {
                let t = a.next_event_time(rng);
                assert!(t >= last, "event times do not decrease");
                last = t;
                if t > until {
                    return (orders, open.len());
                }
                for x in a.pop_actions(rng, &book, 104) {
                    assert_eq!(x.timestamp(), micros(t));
                    match x {
                        AgentAction::PlaceOrder(o) => {
                            orders.push(key(&o));
                            assert!(open.insert(o.id, t).is_none());
                        }
                        AgentAction::CancelOrder { order_id, .. } => {
                            assert!(open.remove(&order_id).is_some(), "cancelled once");
                        }
                    }
                }
            }
        };
        let (own, _) = run(&mut plain, &mut r1, 1_000.0);
        let (all, open) = run(&mut both, &mut r2, 1_000.0);
        let mut rest = own.iter().peekable();
        for o in &all {
            if rest.peek() == Some(&o) {
                rest.next();
            }
        }
        assert!(
            rest.next().is_none(),
            "every other order is there, in order"
        );
        let extra = all.len() - own.len();
        assert!((2_800..=3_200).contains(&extra), "{extra} at 3 per second");
        assert!(open < 80, "{open} still resting at the end");
    }
}
