use crate::order::{AgentId, BookError, Order, Side, Trade, MAX_ORDER_QUANTITY};
use std::collections::{BTreeMap, HashMap, VecDeque};

/// A single-threaded limit order book with price-time priority.
#[derive(Default)]
pub struct OrderBook {
    /// Bids ordered by price ascending (best bid is max price, accessed via iter().rev())
    bids: BTreeMap<i64, VecDeque<Order>>,
    /// Asks ordered by price ascending (best ask is min price, accessed via iter())
    asks: BTreeMap<i64, VecDeque<Order>>,
    /// Fast lookup to support cancellation
    orders: HashMap<u64, Order>,
}

impl OrderBook {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn best_bid(&self) -> Option<i64> {
        self.bids.keys().next_back().copied()
    }

    pub fn best_ask(&self) -> Option<i64> {
        self.asks.keys().next().copied()
    }

    pub fn spread(&self) -> Option<i64> {
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => Some(a - b),
            _ => None,
        }
    }

    /// The best bid among the orders of every agent other than `agent`: what
    /// that agent sees as the touch once its own orders are set aside. Walks
    /// the levels from the best price until one holds another agent's order.
    pub fn best_bid_excluding(&self, agent: AgentId) -> Option<i64> {
        self.bids
            .iter()
            .rev()
            .find(|(_, queue)| queue.iter().any(|o| o.agent_id != agent))
            .map(|(&price, _)| price)
    }

    /// The best ask among the orders of every agent other than `agent`.
    pub fn best_ask_excluding(&self, agent: AgentId) -> Option<i64> {
        self.asks
            .iter()
            .find(|(_, queue)| queue.iter().any(|o| o.agent_id != agent))
            .map(|(&price, _)| price)
    }

    /// Resting quantity on one side at prices within `ticks` of that side's
    /// best price (the best price included). With `exclude`, that agent's
    /// orders are left out and the range is measured from the best price
    /// among the other agents' orders. 0 when the side holds no such order.
    /// A negative `ticks` counts as 0. Reads the book only; linear in the
    /// orders within the range.
    pub fn depth_within(&self, side: Side, ticks: i64, exclude: Option<AgentId>) -> u64 {
        let counts = |o: &&Order| exclude != Some(o.agent_id);
        let ticks = ticks.max(0);
        match side {
            Side::Bid => {
                let best = match exclude {
                    Some(a) => self.best_bid_excluding(a),
                    None => self.best_bid(),
                };
                best.map_or(0, |b| {
                    self.bids
                        .range(b.saturating_sub(ticks)..=b)
                        .flat_map(|(_, q)| q.iter())
                        .filter(counts)
                        .map(|o| o.quantity)
                        .sum()
                })
            }
            Side::Ask => {
                let best = match exclude {
                    Some(a) => self.best_ask_excluding(a),
                    None => self.best_ask(),
                };
                best.map_or(0, |a| {
                    self.asks
                        .range(a..=a.saturating_add(ticks))
                        .flat_map(|(_, q)| q.iter())
                        .filter(counts)
                        .map(|o| o.quantity)
                        .sum()
                })
            }
        }
    }

    /// Order imbalance near the touch, (B − A) / (B + A), with B and A the
    /// bid and ask depth within `ticks` of each best price (see
    /// [`depth_within`](Self::depth_within)). In [−1, 1]; positive when more
    /// quantity rests on the bid side. None when both depths are 0.
    pub fn imbalance(&self, ticks: i64, exclude: Option<AgentId>) -> Option<f64> {
        let b = self.depth_within(Side::Bid, ticks, exclude) as f64;
        let a = self.depth_within(Side::Ask, ticks, exclude) as f64;
        if a + b > 0.0 {
            Some((b - a) / (b + a))
        } else {
            None
        }
    }

    /// The resting order with this id, with its remaining quantity.
    pub fn order(&self, order_id: u64) -> Option<&Order> {
        self.orders.get(&order_id)
    }

    /// Total quantity resting on one side, summed over the price-level
    /// queues (not the id index), so it can be checked against `order`.
    /// Linear in the number of resting orders on that side.
    pub fn resting_quantity(&self, side: Side) -> u64 {
        let levels = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        levels
            .values()
            .flat_map(|queue| queue.iter())
            .map(|o| o.quantity)
            .sum()
    }

    /// The resting orders of one side, level by level from the best price,
    /// each level in time priority, with their remaining quantities. A copy
    /// for inspection and tests: it allocates and is not used when matching.
    pub fn levels(&self, side: Side) -> Vec<(i64, Vec<Order>)> {
        let copy = |(&price, queue): (&i64, &VecDeque<Order>)| {
            (price, queue.iter().copied().collect::<Vec<Order>>())
        };
        match side {
            Side::Bid => self.bids.iter().rev().map(copy).collect(),
            Side::Ask => self.asks.iter().map(copy).collect(),
        }
    }

    pub fn add_limit_order(&mut self, mut order: Order) -> Result<Vec<Trade>, BookError> {
        if order.price <= 0 {
            return Err(BookError::InvalidPrice);
        }
        if order.quantity == 0 || order.quantity > MAX_ORDER_QUANTITY {
            return Err(BookError::InvalidQuantity);
        }
        if self.orders.contains_key(&order.id) {
            return Err(BookError::DuplicateOrderId);
        }

        let mut trades = Vec::new();

        // Attempt to match against resting opposite side orders
        match order.side {
            Side::Bid => {
                let mut prices_to_remove = Vec::new();
                for (&ask_price, queue) in self.asks.iter_mut() {
                    if order.price < ask_price || order.quantity == 0 {
                        break;
                    }

                    while let Some(mut resting_ask) = queue.pop_front() {
                        let fill_qty = std::cmp::min(order.quantity, resting_ask.quantity);

                        trades.push(Trade {
                            maker_order_id: resting_ask.id,
                            taker_order_id: order.id,
                            maker_agent_id: resting_ask.agent_id,
                            taker_agent_id: order.agent_id,
                            taker_side: order.side,
                            price: ask_price,
                            quantity: fill_qty,
                            timestamp: order.timestamp,
                        });

                        order.quantity -= fill_qty;
                        resting_ask.quantity -= fill_qty;

                        // If resting order is partially filled, put it back
                        if resting_ask.quantity > 0 {
                            queue.push_front(resting_ask);
                            // Also update the order in the hashmap to reflect new quantity
                            self.orders.insert(resting_ask.id, resting_ask);
                        } else {
                            // Order is fully filled, remove from hashmap
                            self.orders.remove(&resting_ask.id);
                        }

                        if order.quantity == 0 {
                            break;
                        }
                    }

                    if queue.is_empty() {
                        prices_to_remove.push(ask_price);
                    }

                    if order.quantity == 0 {
                        break;
                    }
                }

                // Cleanup empty price levels
                for price in prices_to_remove {
                    self.asks.remove(&price);
                }

                // Rest remaining quantity
                if order.quantity > 0 {
                    self.orders.insert(order.id, order);
                    self.bids.entry(order.price).or_default().push_back(order);
                }
            }
            Side::Ask => {
                let mut prices_to_remove = Vec::new();
                for (&bid_price, queue) in self.bids.iter_mut().rev() {
                    if order.price > bid_price || order.quantity == 0 {
                        break;
                    }

                    while let Some(mut resting_bid) = queue.pop_front() {
                        let fill_qty = std::cmp::min(order.quantity, resting_bid.quantity);

                        trades.push(Trade {
                            maker_order_id: resting_bid.id,
                            taker_order_id: order.id,
                            maker_agent_id: resting_bid.agent_id,
                            taker_agent_id: order.agent_id,
                            taker_side: order.side,
                            price: bid_price,
                            quantity: fill_qty,
                            timestamp: order.timestamp,
                        });

                        order.quantity -= fill_qty;
                        resting_bid.quantity -= fill_qty;

                        if resting_bid.quantity > 0 {
                            queue.push_front(resting_bid);
                            self.orders.insert(resting_bid.id, resting_bid);
                        } else {
                            self.orders.remove(&resting_bid.id);
                        }

                        if order.quantity == 0 {
                            break;
                        }
                    }

                    if queue.is_empty() {
                        prices_to_remove.push(bid_price);
                    }

                    if order.quantity == 0 {
                        break;
                    }
                }

                for price in prices_to_remove {
                    self.bids.remove(&price);
                }

                if order.quantity > 0 {
                    self.orders.insert(order.id, order);
                    self.asks.entry(order.price).or_default().push_back(order);
                }
            }
        }

        Ok(trades)
    }

    pub fn cancel_order(&mut self, order_id: u64) -> Result<(), BookError> {
        if let Some(order) = self.orders.remove(&order_id) {
            match order.side {
                Side::Bid => {
                    if let Some(queue) = self.bids.get_mut(&order.price) {
                        queue.retain(|o| o.id != order_id);
                        if queue.is_empty() {
                            self.bids.remove(&order.price);
                        }
                    }
                }
                Side::Ask => {
                    if let Some(queue) = self.asks.get_mut(&order.price) {
                        queue.retain(|o| o.id != order_id);
                        if queue.is_empty() {
                            self.asks.remove(&order.price);
                        }
                    }
                }
            }
            Ok(())
        } else {
            Err(BookError::OrderNotFound)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_order(id: u64, side: Side, price: i64, quantity: u64) -> Order {
        Order {
            id,
            agent_id: 1,
            side,
            price,
            quantity,
            timestamp: 1000 + id, // Mock timestamp
        }
    }

    #[test]
    fn test_empty_book_insert() {
        let mut book = OrderBook::new();
        let order = create_order(1, Side::Bid, 100, 10);
        let trades = book.add_limit_order(order).unwrap();
        assert!(trades.is_empty());
        assert_eq!(book.best_bid(), Some(100));
        assert_eq!(book.best_ask(), None);
    }

    #[test]
    fn test_invalid_orders() {
        let mut book = OrderBook::new();
        let bad_price = create_order(1, Side::Bid, 0, 10);
        assert_eq!(
            book.add_limit_order(bad_price),
            Err(BookError::InvalidPrice)
        );

        let bad_qty = create_order(2, Side::Bid, 100, 0);
        assert_eq!(
            book.add_limit_order(bad_qty),
            Err(BookError::InvalidQuantity)
        );

        let order = create_order(3, Side::Bid, 100, 10);
        book.add_limit_order(order).unwrap();
        let dup = create_order(3, Side::Ask, 101, 10);
        assert_eq!(book.add_limit_order(dup), Err(BookError::DuplicateOrderId));
    }

    /// Above the maximum an order is rejected; at it, the totals of a side
    /// still fit in u64 (four orders of u64::MAX / 4 used to overflow them).
    #[test]
    fn test_quantity_above_the_maximum_is_rejected() {
        let mut book = OrderBook::new();
        for (id, q) in [
            (1, MAX_ORDER_QUANTITY + 1),
            (2, u64::MAX / 4),
            (3, u64::MAX),
        ] {
            assert_eq!(
                book.add_limit_order(create_order(id, Side::Bid, 100, q)),
                Err(BookError::InvalidQuantity)
            );
        }
        for id in 4..8 {
            book.add_limit_order(create_order(id, Side::Bid, 100, MAX_ORDER_QUANTITY))
                .unwrap();
        }
        assert_eq!(book.resting_quantity(Side::Bid), 4 * MAX_ORDER_QUANTITY);
        assert_eq!(
            book.depth_within(Side::Bid, 0, None),
            4 * MAX_ORDER_QUANTITY
        );
        assert_eq!(book.imbalance(0, None), Some(1.0));
    }

    #[test]
    fn test_price_time_priority() {
        let mut book = OrderBook::new();

        // Add multiple resting asks at same price
        book.add_limit_order(create_order(1, Side::Ask, 100, 10))
            .unwrap();
        book.add_limit_order(create_order(2, Side::Ask, 100, 10))
            .unwrap();
        // Add ask at better (lower) price
        book.add_limit_order(create_order(3, Side::Ask, 99, 10))
            .unwrap();

        assert_eq!(book.best_ask(), Some(99));

        // Incoming bid crosses all of them
        let trades = book
            .add_limit_order(create_order(4, Side::Bid, 100, 30))
            .unwrap();

        assert_eq!(trades.len(), 3);
        // Should hit order 3 first (better price)
        assert_eq!(trades[0].maker_order_id, 3);
        assert_eq!(trades[0].price, 99);
        // Then order 1 (time priority over 2)
        assert_eq!(trades[1].maker_order_id, 1);
        assert_eq!(trades[1].price, 100);
        // Finally order 2
        assert_eq!(trades[2].maker_order_id, 2);
        assert_eq!(trades[2].price, 100);
    }

    #[test]
    fn test_partial_fill_and_rest() {
        let mut book = OrderBook::new();

        book.add_limit_order(create_order(1, Side::Ask, 100, 5))
            .unwrap();

        let trades = book
            .add_limit_order(create_order(2, Side::Bid, 100, 15))
            .unwrap();

        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].quantity, 5);

        // Remaining 10 should rest as bid
        assert_eq!(book.best_bid(), Some(100));
        assert_eq!(book.best_ask(), None);

        // Verify resting order details
        let resting = book.orders.get(&2).unwrap();
        assert_eq!(resting.quantity, 10);
    }

    #[test]
    fn test_cancel_order() {
        let mut book = OrderBook::new();

        // Cancel non-existent
        assert_eq!(book.cancel_order(999), Err(BookError::OrderNotFound));

        // Cancel existing
        book.add_limit_order(create_order(1, Side::Bid, 100, 10))
            .unwrap();
        assert_eq!(book.best_bid(), Some(100));

        book.cancel_order(1).unwrap();
        assert_eq!(book.best_bid(), None);
        assert!(!book.orders.contains_key(&1));

        // Verify it doesn't match after cancellation
        let trades = book
            .add_limit_order(create_order(2, Side::Ask, 100, 10))
            .unwrap();
        assert!(trades.is_empty());
    }
    #[test]
    fn test_full_fill_exact_match() {
        let mut book = OrderBook::new();
        book.add_limit_order(create_order(1, Side::Ask, 100, 10))
            .unwrap();

        let trades = book
            .add_limit_order(create_order(2, Side::Bid, 100, 10))
            .unwrap();

        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].quantity, 10);
        assert_eq!(book.best_bid(), None);
        assert_eq!(book.best_ask(), None);
        assert!(!book.orders.contains_key(&1));
        assert!(!book.orders.contains_key(&2));
    }

    #[test]
    fn test_trade_carries_owners_and_aggressor_side() {
        let mut book = OrderBook::new();
        let mut maker = create_order(1, Side::Bid, 100, 10);
        maker.agent_id = 7;
        book.add_limit_order(maker).unwrap();
        let mut taker = create_order(2, Side::Ask, 100, 4);
        taker.agent_id = 9;
        let trades = book.add_limit_order(taker).unwrap();
        assert_eq!(trades.len(), 1);
        assert_eq!(trades[0].maker_agent_id, 7);
        assert_eq!(trades[0].taker_agent_id, 9);
        assert_eq!(trades[0].taker_side, Side::Ask);
        assert_eq!(trades[0].maker_side(), Side::Bid);
        assert_eq!(book.order(1).map(|o| o.quantity), Some(6));
        assert_eq!(book.resting_quantity(Side::Bid), 6);
        assert_eq!(book.resting_quantity(Side::Ask), 0);
    }

    #[test]
    fn test_partial_fill_across_multiple_levels() {
        let mut book = OrderBook::new();
        book.add_limit_order(create_order(1, Side::Ask, 100, 10))
            .unwrap();
        book.add_limit_order(create_order(2, Side::Ask, 101, 10))
            .unwrap();

        // Incoming bid of 15 crosses 100 and partially fills 101
        let trades = book
            .add_limit_order(create_order(3, Side::Bid, 101, 15))
            .unwrap();

        assert_eq!(trades.len(), 2);
        assert_eq!(trades[0].price, 100);
        assert_eq!(trades[0].quantity, 10);
        assert_eq!(trades[1].price, 101);
        assert_eq!(trades[1].quantity, 5);

        // Remainder of order 2 should still rest
        assert_eq!(book.best_ask(), Some(101));
        let resting = book.orders.get(&2).unwrap();
        assert_eq!(resting.quantity, 5);
    }

    /// Levels run from the best price outwards, each in time priority, with
    /// partial fills shown and emptied levels gone.
    #[test]
    fn test_levels_in_priority_order() {
        let mut book = OrderBook::new();
        book.add_limit_order(create_order(1, Side::Bid, 99, 5))
            .unwrap();
        book.add_limit_order(create_order(2, Side::Bid, 100, 5))
            .unwrap();
        book.add_limit_order(create_order(3, Side::Bid, 100, 7))
            .unwrap();
        book.add_limit_order(create_order(4, Side::Ask, 102, 3))
            .unwrap();
        book.add_limit_order(create_order(5, Side::Ask, 101, 4))
            .unwrap();
        // Takes all of order 2 and 1 lot of order 3.
        book.add_limit_order(create_order(6, Side::Ask, 100, 6))
            .unwrap();
        let ids = |levels: Vec<(i64, Vec<Order>)>| -> Vec<(i64, Vec<(u64, u64)>)> {
            levels
                .into_iter()
                .map(|(p, q)| (p, q.iter().map(|o| (o.id, o.quantity)).collect()))
                .collect()
        };
        assert_eq!(
            ids(book.levels(Side::Bid)),
            vec![(100, vec![(3, 6)]), (99, vec![(1, 5)])]
        );
        assert_eq!(
            ids(book.levels(Side::Ask)),
            vec![(101, vec![(5, 4)]), (102, vec![(4, 3)])]
        );
        book.cancel_order(3).unwrap();
        assert_eq!(ids(book.levels(Side::Bid)), vec![(99, vec![(1, 5)])]);
        assert!(OrderBook::new().levels(Side::Ask).is_empty());
    }

    #[test]
    fn test_best_prices_excluding_one_agent() {
        let mut book = OrderBook::new();
        fn place(book: &mut OrderBook, id: u64, agent: AgentId, side: Side, price: i64) {
            let mut o = create_order(id, side, price, 1);
            o.agent_id = agent;
            book.add_limit_order(o).unwrap();
        }
        // Agent 5 alone at the best bid 101 and best ask 104; agent 1 behind it.
        place(&mut book, 1, 5, Side::Bid, 101);
        place(&mut book, 2, 1, Side::Bid, 100);
        place(&mut book, 3, 5, Side::Ask, 104);
        place(&mut book, 4, 1, Side::Ask, 106);
        // A level shared with another agent counts.
        place(&mut book, 5, 5, Side::Bid, 99);
        place(&mut book, 6, 2, Side::Bid, 99);
        assert_eq!(book.best_bid(), Some(101));
        assert_eq!(book.best_bid_excluding(5), Some(100));
        assert_eq!(book.best_ask(), Some(104));
        assert_eq!(book.best_ask_excluding(5), Some(106));
        assert_eq!(book.best_bid_excluding(1), Some(101));
        assert_eq!(book.best_ask_excluding(1), Some(104));

        place(&mut book, 7, 1, Side::Ask, 104);
        assert_eq!(book.best_ask_excluding(5), Some(104));
        book.cancel_order(4).unwrap();
        book.cancel_order(7).unwrap();
        assert_eq!(book.best_ask_excluding(5), None);
        assert_eq!(book.best_ask(), Some(104));
    }

    fn place_qty(book: &mut OrderBook, id: u64, agent: AgentId, side: Side, price: i64, q: u64) {
        let mut o = create_order(id, side, price, q);
        o.agent_id = agent;
        book.add_limit_order(o).unwrap();
    }

    /// Bids: 10 @ 100, 20 @ 98, 40 @ 94. Asks: 5 @ 103, 7 @ 105, 9 @ 109.
    /// Within 2 ticks of the best: bids 100 and 98 (30), asks 103 and 105 (12).
    #[test]
    fn test_depth_within_counts_levels_in_range() {
        let mut book = OrderBook::new();
        place_qty(&mut book, 1, 1, Side::Bid, 100, 10);
        place_qty(&mut book, 2, 1, Side::Bid, 98, 20);
        place_qty(&mut book, 3, 1, Side::Bid, 94, 40);
        place_qty(&mut book, 4, 1, Side::Ask, 103, 5);
        place_qty(&mut book, 5, 1, Side::Ask, 105, 7);
        place_qty(&mut book, 6, 1, Side::Ask, 109, 9);
        assert_eq!(book.depth_within(Side::Bid, 0, None), 10);
        assert_eq!(book.depth_within(Side::Bid, 2, None), 30);
        assert_eq!(book.depth_within(Side::Bid, 6, None), 70);
        assert_eq!(book.depth_within(Side::Ask, 0, None), 5);
        assert_eq!(book.depth_within(Side::Ask, 2, None), 12);
        assert_eq!(book.depth_within(Side::Ask, 5, None), 12);
        assert_eq!(book.depth_within(Side::Ask, 6, None), 21);
        // I = (30 − 12) / 42.
        let i = book.imbalance(2, None).unwrap();
        assert!((i - 18.0 / 42.0).abs() < 1e-12);
        assert_eq!(OrderBook::new().imbalance(2, None), None);
        assert_eq!(OrderBook::new().depth_within(Side::Bid, 5, None), 0);
    }

    /// With one agent left out, its orders do not count and the range starts
    /// at the best price of the others.
    #[test]
    fn test_depth_within_excluding_one_agent() {
        let mut book = OrderBook::new();
        place_qty(&mut book, 1, 5, Side::Bid, 101, 1);
        place_qty(&mut book, 2, 1, Side::Bid, 99, 10);
        place_qty(&mut book, 3, 5, Side::Bid, 99, 3);
        place_qty(&mut book, 4, 1, Side::Bid, 96, 20);
        place_qty(&mut book, 5, 1, Side::Ask, 104, 10);
        // All agents: best bid 101, within 2 ticks: 1 + 10 + 3.
        assert_eq!(book.depth_within(Side::Bid, 2, None), 14);
        // Without agent 5: best bid 99, within 3 ticks: 10 + 20.
        assert_eq!(book.depth_within(Side::Bid, 3, Some(5)), 30);
        assert_eq!(book.depth_within(Side::Bid, 2, Some(5)), 10);
        // I without agent 5 within 2 ticks = (10 − 10) / 20.
        assert_eq!(book.imbalance(2, Some(5)), Some(0.0));
        assert_eq!(book.depth_within(Side::Ask, 2, Some(1)), 0);
    }
}
