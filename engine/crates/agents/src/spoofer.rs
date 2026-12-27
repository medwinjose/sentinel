use crate::action::{join_ask, join_bid, micros, AgentAction};
use crate::hawkes::HawkesSimulator;
use rand::RngExt;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{order_id, AgentId, Order, Side};

/// Spoofer.
///
/// NOTE: This models a manipulative order pattern so that its effect on the
/// market maker and on the trust scorer can be measured in simulation. It is
/// not an endorsement of, or a guide to, market manipulation.
///
/// It runs a cycle over two arrivals. At an arrival with nothing armed it
/// picks a side S (bid with probability `p_bid`) and places a layer: a large
/// order `layer_distance` ticks behind the best price of the other agents on
/// S, close enough to the touch to change the order imbalance that the noise
/// trader and the market maker react to, and far enough behind it that it is
/// unlikely to trade. At its next arrival it cancels the layer and then trades
/// on the opposite side of S: if the layer was a bid it sells at the best bid,
/// if an ask it buys at the best ask, taking at most the quantity resting at
/// that one price, so the order fills at that price and nothing of it rests.
/// A layer not cancelled by then is cancelled `max_layer_seconds` after it was
/// placed.
///
/// With `layer_orders` above 1 the layer is that many orders of nearly equal
/// size at the same price and time, together of the size one would have had.
///
/// With `pause` it works for the first number of seconds and is idle for the
/// second, over and over, as one that waits for its victim to calm down.
///
/// With `layering` false it runs the same cycle and trades the same way but
/// places no layer: the control for the effect of the layer.
pub struct SpooferConfig {
    pub p_bid: f64,
    pub layer_distance: i64,
    pub layer_min_qty: u64,
    pub layer_max_qty: u64,
    pub layer_orders: u64,
    pub trade_min_qty: u64,
    pub trade_max_qty: u64,
    pub max_layer_seconds: f64,
    pub layering: bool,
    pub pause: Option<(f64, f64)>,
    pub agent_id: AgentId,
}

pub struct Spoofer {
    hawkes: HawkesSimulator,
    cfg: SpooferConfig,
    next_seq: u64,
    /// The side of the layer of the current cycle, set at the arrival that
    /// starts it (also when no layer is placed).
    armed: Option<Side>,
    /// The orders of the resting layer and the time at which they are
    /// cancelled if still there.
    layer: Option<(Vec<u64>, f64)>,
    next_arrival_time: Option<f64>,
    layers_placed: u64,
    trades_sent: u64,
}

impl Spoofer {
    pub fn new(hawkes: HawkesSimulator, cfg: SpooferConfig) -> Self {
        Self {
            hawkes,
            cfg,
            next_seq: 0,
            armed: None,
            layer: None,
            next_arrival_time: None,
            layers_placed: 0,
            trades_sent: 0,
        }
    }

    /// Layers placed and trading orders sent so far.
    pub fn counts(&self) -> (u64, u64) {
        (self.layers_placed, self.trades_sent)
    }

    pub fn next_event_time<R: RngExt>(&mut self, rng: &mut R) -> f64 {
        let pause = self.cfg.pause;
        let arrival = *self.next_arrival_time.get_or_insert_with(|| {
            let t = self.hawkes.next_arrival(rng);
            // Its own clock stands still while it is idle.
            pause.map_or(t, |(work, idle)| t + (t / work).floor() * idle)
        });
        match self.layer {
            Some((_, expiry)) if expiry < arrival => expiry,
            _ => arrival,
        }
    }

    /// A fill of one of its orders; a layer with nothing left no longer rests.
    pub fn on_fill(&mut self, order_id: u64, order_done: bool) {
        if order_done {
            self.forget(order_id);
        }
    }

    /// The book rejected one of its orders.
    pub fn on_reject(&mut self, order_id: u64) {
        self.forget(order_id);
    }

    fn forget(&mut self, order_id: u64) {
        if let Some((ids, _)) = self.layer.as_mut() {
            ids.retain(|&id| id != order_id);
            if ids.is_empty() {
                self.layer = None;
            }
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = order_id(self.cfg.agent_id, self.next_seq);
        self.next_seq += 1;
        id
    }

    /// Cancels of every order of the layer that still rests.
    fn cancel_layer(&mut self, timestamp: u64) -> Vec<AgentAction> {
        let ids = self.layer.take().map(|(ids, _)| ids).unwrap_or_default();
        ids.into_iter()
            .map(|order_id| AgentAction::CancelOrder {
                timestamp,
                order_id,
            })
            .collect()
    }

    pub fn pop_actions<R: RngExt>(&mut self, rng: &mut R, book: &OrderBook) -> Vec<AgentAction> {
        let current_time = self.next_event_time(rng);
        let timestamp = micros(current_time);

        // A layer whose time is up is cancelled; the cycle starts over.
        let expired = self.layer.as_ref().is_some_and(|(_, expiry)| {
            *expiry <= current_time && self.next_arrival_time.is_some_and(|a| *expiry < a)
        });
        if expired {
            self.armed = None;
            return self.cancel_layer(timestamp);
        }
        self.next_arrival_time = None;
        let me = self.cfg.agent_id;

        match self.armed.take() {
            None => {
                let side = if rng.random_bool(self.cfg.p_bid) {
                    Side::Bid
                } else {
                    Side::Ask
                };
                self.armed = Some(side);
                if !self.cfg.layering {
                    return Vec::new();
                }
                let quantity = rng.random_range(self.cfg.layer_min_qty..=self.cfg.layer_max_qty);
                let price = match side {
                    Side::Bid => book
                        .best_bid_excluding(me)
                        .unwrap_or_else(|| join_bid(book, 99_990))
                        .saturating_sub(self.cfg.layer_distance),
                    Side::Ask => book
                        .best_ask_excluding(me)
                        .unwrap_or_else(|| join_ask(book, 100_010))
                        .saturating_add(self.cfg.layer_distance),
                };
                // Behind a best bid close to zero the price would be invalid.
                if price < 1 {
                    self.armed = None;
                    return Vec::new();
                }
                let n = self.cfg.layer_orders.clamp(1, quantity.max(1));
                let mut ids = Vec::with_capacity(n as usize);
                let mut actions = Vec::with_capacity(n as usize);
                for i in 0..n {
                    let id = self.next_id();
                    ids.push(id);
                    actions.push(AgentAction::PlaceOrder(Order {
                        id,
                        agent_id: me,
                        side,
                        price,
                        // The first `quantity % n` orders are one lot larger.
                        quantity: quantity / n + u64::from(i < quantity % n),
                        timestamp,
                    }));
                }
                self.layer = Some((ids, current_time + self.cfg.max_layer_seconds));
                self.layers_placed += 1;
                actions
            }
            Some(layer_side) => {
                // Cancel first, so that the trade cannot meet its own layer.
                let mut actions = self.cancel_layer(timestamp);
                let wanted = rng.random_range(self.cfg.trade_min_qty..=self.cfg.trade_max_qty);
                // Sell into the bids after layering bids; buy the asks after
                // layering asks.
                let side = layer_side.opposite();
                let target = match side {
                    Side::Ask => book.best_bid_excluding(me),
                    Side::Bid => book.best_ask_excluding(me),
                };
                if let Some(price) = target {
                    let at_price = book.depth_within(side.opposite(), 0, Some(me));
                    let quantity = wanted.min(at_price);
                    if quantity > 0 {
                        let id = self.next_id();
                        self.trades_sent += 1;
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    fn config(layering: bool) -> SpooferConfig {
        SpooferConfig {
            p_bid: 1.0,
            layer_distance: 2,
            layer_min_qty: 500,
            layer_max_qty: 500,
            layer_orders: 1,
            trade_min_qty: 30,
            trade_max_qty: 30,
            max_layer_seconds: 1.0,
            layering,
            pause: None,
            agent_id: 3,
        }
    }

    /// Bid 20 lots at 99,995 and 10 at 99,990; ask 20 at 100,005.
    fn book() -> OrderBook {
        let mut b = OrderBook::new();
        for (id, side, price, quantity) in [
            (1, Side::Bid, 99_995, 20),
            (2, Side::Bid, 99_990, 10),
            (3, Side::Ask, 100_005, 20),
        ] {
            b.add_limit_order(Order {
                id,
                agent_id: 1,
                side,
                price,
                quantity,
                timestamp: 0,
            })
            .unwrap();
        }
        b
    }

    fn placed(actions: &[AgentAction]) -> Vec<Order> {
        actions
            .iter()
            .filter_map(|a| match a {
                AgentAction::PlaceOrder(o) => Some(*o),
                _ => None,
            })
            .collect()
    }

    /// First arrival: a 500-lot bid 2 ticks behind the best bid. Second: the
    /// layer is cancelled first, then it sells 20 lots, all that rests at the
    /// best bid, at that price.
    #[test]
    fn layers_then_trades_on_the_other_side() {
        let mut cfg = config(true);
        cfg.max_layer_seconds = 1_000.0;
        let mut s = Spoofer::new(HawkesSimulator::new(1.0, 0.0, 1.0), cfg);
        let mut rng = StdRng::seed_from_u64(1);
        let mut b = book();
        let first = s.pop_actions(&mut rng, &b);
        let layer = placed(&first)[0];
        assert_eq!(
            (layer.side, layer.price, layer.quantity),
            (Side::Bid, 99_993, 500)
        );
        b.add_limit_order(layer).unwrap();
        assert!(b.imbalance(5, None).unwrap() > 0.9);

        // Its next arrival comes before the layer's time limit.
        let t = s.next_event_time(&mut rng);
        assert!(t < s.layer.as_ref().unwrap().1, "arrival {t}");
        let second = s.pop_actions(&mut rng, &b);
        assert_eq!(
            second[0],
            AgentAction::CancelOrder {
                timestamp: second[0].timestamp(),
                order_id: layer.id
            }
        );
        let trade = placed(&second)[0];
        assert_eq!(
            (trade.side, trade.price, trade.quantity),
            (Side::Ask, 99_995, 20)
        );
        assert_eq!(s.counts(), (1, 1));
    }

    /// The control places no layer and trades the same way.
    #[test]
    fn control_trades_without_a_layer() {
        let mut s = Spoofer::new(HawkesSimulator::new(1.0, 0.0, 1.0), config(false));
        let mut rng = StdRng::seed_from_u64(1);
        let b = book();
        assert!(s.pop_actions(&mut rng, &b).is_empty());
        let second = s.pop_actions(&mut rng, &b);
        assert_eq!(second.len(), 1);
        let trade = placed(&second)[0];
        assert_eq!(
            (trade.side, trade.price, trade.quantity),
            (Side::Ask, 99_995, 20)
        );
        assert_eq!(s.counts(), (0, 1));
    }

    /// A layer still resting `max_layer_seconds` after it was placed is
    /// cancelled at that time, before any later arrival.
    #[test]
    fn stale_layer_is_cancelled_at_its_limit() {
        let mut cfg = config(true);
        cfg.max_layer_seconds = 1e-6;
        let mut s = Spoofer::new(HawkesSimulator::new(1.0, 0.0, 1.0), cfg);
        let mut rng = StdRng::seed_from_u64(2);
        let b = book();
        let layer = placed(&s.pop_actions(&mut rng, &b))[0];
        let expiry = s.layer.as_ref().unwrap().1;
        assert_eq!(s.next_event_time(&mut rng), expiry);
        assert_eq!(
            s.pop_actions(&mut rng, &b),
            vec![AgentAction::CancelOrder {
                timestamp: micros(expiry),
                order_id: layer.id
            }]
        );
        // The next arrival starts a new cycle with a new layer.
        assert_eq!(placed(&s.pop_actions(&mut rng, &b)).len(), 1);
    }

    #[test]
    fn test_never_places_non_positive_price() {
        let mut s = Spoofer::new(HawkesSimulator::new(1.0, 0.5, 1.5), config(true));
        let mut rng = StdRng::seed_from_u64(42);
        let mut b = OrderBook::new();
        // Best bid 1 tick: a layer 2 ticks behind it would be priced at -1.
        b.add_limit_order(Order {
            id: 1,
            agent_id: 0,
            side: Side::Bid,
            price: 1,
            quantity: 1,
            timestamp: 0,
        })
        .unwrap();
        for _ in 0..500 {
            for o in placed(&s.pop_actions(&mut rng, &b)) {
                assert!(o.price >= 1, "price {}", o.price);
            }
        }
    }

    /// 500 lots in 7 orders: three of 72 and four of 71, at one price, all
    /// cancelled at the next arrival but the one that was filled.
    #[test]
    fn a_split_layer_adds_up_to_the_whole() {
        let mut cfg = config(true);
        cfg.layer_orders = 7;
        let mut s = Spoofer::new(HawkesSimulator::new(1.0, 0.5, 1.5), cfg);
        let mut rng = StdRng::seed_from_u64(1);
        let actions = s.pop_actions(&mut rng, &OrderBook::new());
        let orders: Vec<Order> = actions
            .iter()
            .filter_map(|a| match a {
                AgentAction::PlaceOrder(o) => Some(*o),
                _ => None,
            })
            .collect();
        let sizes: Vec<u64> = orders.iter().map(|o| o.quantity).collect();
        assert_eq!(sizes, [72, 72, 72, 71, 71, 71, 71]);
        assert!(orders.iter().all(|o| o.price == orders[0].price));
        s.on_fill(orders[2].id, true);
        let cancels = s
            .pop_actions(&mut rng, &OrderBook::new())
            .iter()
            .filter(|a| matches!(a, AgentAction::CancelOrder { .. }))
            .count();
        assert_eq!(cancels, 6);
    }

    /// Working 2 s and idle for 10, it acts at the same times on its own clock:
    /// nothing falls into the idle time, and as much is done.
    #[test]
    fn pauses_move_its_arrivals_and_drop_none() {
        let times = |pause| {
            let mut cfg = config(true);
            cfg.pause = pause;
            cfg.max_layer_seconds = 1e-9;
            let mut s = Spoofer::new(HawkesSimulator::new(1.0, 0.5, 1.5), cfg);
            let mut rng = StdRng::seed_from_u64(4);
            let mut out = Vec::new();
            for _ in 0..200 {
                out.push(s.next_event_time(&mut rng));
                let _ = s.pop_actions(&mut rng, &OrderBook::new());
            }
            out
        };
        let (steady, paused) = (times(None), times(Some((2.0, 10.0))));
        assert!(paused.iter().all(|t| t % 12.0 < 2.0 + 1e-6));
        for (s, p) in steady.iter().zip(&paused) {
            assert!((p - (s + (s / 2.0).floor() * 10.0)).abs() < 1e-6);
        }
        assert!(paused.windows(2).any(|w| w[1] - w[0] > 10.0));
    }
}
