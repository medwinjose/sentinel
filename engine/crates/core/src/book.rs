use crate::order::{AgentId, BookError, Order, Side, Trade, MAX_ORDER_QUANTITY};
use std::collections::{BTreeMap, HashMap};

/// End of a list: no slot.
const NIL: usize = usize::MAX;

/// One resting order in the slab, linked to its neighbours in its price
/// level's queue (or, when free, to the next free slot through `next`).
#[derive(Clone, Copy)]
struct Node {
    order: Order,
    prev: usize,
    next: usize,
}

/// A price level: the first and last slot of its queue, in time priority.
#[derive(Clone, Copy)]
struct Level {
    head: usize,
    tail: usize,
}

impl Level {
    const EMPTY: Level = Level {
        head: NIL,
        tail: NIL,
    };

    fn is_empty(&self) -> bool {
        self.head == NIL
    }
}

/// Storage for every resting order: one copy each, addressed by slot, with
/// freed slots reused before the vector grows. It never shrinks.
struct Slab {
    nodes: Vec<Node>,
    free: usize,
}

impl Default for Slab {
    fn default() -> Self {
        Slab {
            nodes: Vec::new(),
            free: NIL,
        }
    }
}

impl Slab {
    /// Stores `order` at the end of `level`'s queue and returns its slot.
    fn push_back(&mut self, level: &mut Level, order: Order) -> usize {
        let node = Node {
            order,
            prev: level.tail,
            next: NIL,
        };
        let slot = if self.free == NIL {
            self.nodes.push(node);
            self.nodes.len() - 1
        } else {
            let slot = self.free;
            self.free = self.nodes[slot].next;
            self.nodes[slot] = node;
            slot
        };
        match level.tail {
            NIL => level.head = slot,
            tail => self.nodes[tail].next = slot,
        }
        level.tail = slot;
        slot
    }

    /// Takes the order at `slot` out of `level`'s queue and frees the slot.
    fn remove(&mut self, level: &mut Level, slot: usize) {
        let Node { prev, next, .. } = self.nodes[slot];
        match prev {
            NIL => level.head = next,
            p => self.nodes[p].next = next,
        }
        match next {
            NIL => level.tail = prev,
            n => self.nodes[n].prev = prev,
        }
        self.nodes[slot].next = self.free;
        self.free = slot;
    }

    /// The orders of `level` in time priority.
    fn iter<'a>(&'a self, level: &Level) -> impl Iterator<Item = &'a Order> + 'a {
        let mut slot = level.head;
        std::iter::from_fn(move || {
            let node = self.nodes.get(slot)?;
            slot = node.next;
            Some(&node.order)
        })
    }
}

/// Fills `order` against `level`'s queue from its head, at `price`, until
/// either is used up; appends one trade per fill, removes filled orders from
/// the slab and passes each one's id to `filled` (the book drops it from its
/// id index there; the proofs record it instead).
#[inline]
fn fill_level(
    slab: &mut Slab,
    mut filled: impl FnMut(u64),
    level: &mut Level,
    price: i64,
    order: &mut Order,
    trades: &mut Vec<Trade>,
) {
    while order.quantity > 0 && !level.is_empty() {
        let slot = level.head;
        let resting = &mut slab.nodes[slot].order;
        let fill_qty = std::cmp::min(order.quantity, resting.quantity);
        trades.push(Trade {
            maker_order_id: resting.id,
            taker_order_id: order.id,
            maker_agent_id: resting.agent_id,
            taker_agent_id: order.agent_id,
            taker_side: order.side,
            price,
            quantity: fill_qty,
            timestamp: order.timestamp,
        });
        order.quantity -= fill_qty;
        resting.quantity -= fill_qty;
        if resting.quantity == 0 {
            let id = resting.id;
            slab.remove(level, slot);
            filled(id);
        }
    }
}

/// Matches `order` against `levels` (the opposite side, best price first)
/// while their price is within `crosses`; records the prices of the levels
/// it empties in `emptied`.
fn match_levels<'a>(
    levels: impl Iterator<Item = (&'a i64, &'a mut Level)>,
    crosses: impl Fn(i64) -> bool,
    slab: &mut Slab,
    ids: &mut HashMap<u64, usize>,
    order: &mut Order,
    trades: &mut Vec<Trade>,
    emptied: &mut Vec<i64>,
) {
    for (&price, level) in levels {
        if order.quantity == 0 || !crosses(price) {
            break;
        }
        fill_level(
            slab,
            |id| {
                ids.remove(&id);
            },
            level,
            price,
            order,
            trades,
        );
        if level.is_empty() {
            emptied.push(price);
        }
    }
}

/// A single-threaded limit order book with price-time priority.
///
/// Each resting order is stored once, in a slab, and linked into the queue
/// of its price level; the id index maps an order id to its slot, so a
/// cancel takes constant time apart from removing an emptied level.
#[derive(Default)]
pub struct OrderBook {
    /// Bid levels by price ascending (the best bid is the last key).
    bids: BTreeMap<i64, Level>,
    /// Ask levels by price ascending (the best ask is the first key).
    asks: BTreeMap<i64, Level>,
    /// Slot of every resting order, by order id.
    orders: HashMap<u64, usize>,
    slab: Slab,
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
            .find(|(_, level)| self.slab.iter(level).any(|o| o.agent_id != agent))
            .map(|(&price, _)| price)
    }

    /// The best ask among the orders of every agent other than `agent`.
    pub fn best_ask_excluding(&self, agent: AgentId) -> Option<i64> {
        self.asks
            .iter()
            .find(|(_, level)| self.slab.iter(level).any(|o| o.agent_id != agent))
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
                        .flat_map(|(_, level)| self.slab.iter(level))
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
                        .flat_map(|(_, level)| self.slab.iter(level))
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
        let slot = *self.orders.get(&order_id)?;
        self.slab.nodes.get(slot).map(|node| &node.order)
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
            .flat_map(|level| self.slab.iter(level))
            .map(|o| o.quantity)
            .sum()
    }

    /// Total quantity resting at one price on one side; 0 when no order rests
    /// there. Reads the book only; linear in the orders at that price.
    pub fn level_quantity(&self, side: Side, price: i64) -> u64 {
        let levels = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        levels
            .get(&price)
            .map_or(0, |level| self.slab.iter(level).map(|o| o.quantity).sum())
    }

    /// The resting orders of one side, level by level from the best price,
    /// each level in time priority, with their remaining quantities. A copy
    /// for inspection and tests: it allocates and is not used when matching.
    pub fn levels(&self, side: Side) -> Vec<(i64, Vec<Order>)> {
        let copy = |(&price, level): (&i64, &Level)| {
            (
                price,
                self.slab.iter(level).copied().collect::<Vec<Order>>(),
            )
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
        let mut prices_to_remove = Vec::new();

        // Match against the opposite side from its best price, then rest
        // what remains on the order's own side.
        let limit = order.price;
        let (opposite, own) = match order.side {
            Side::Bid => (&mut self.asks, &mut self.bids),
            Side::Ask => (&mut self.bids, &mut self.asks),
        };
        let (slab, ids) = (&mut self.slab, &mut self.orders);
        match order.side {
            Side::Bid => match_levels(
                opposite.iter_mut(),
                |p| limit >= p,
                slab,
                ids,
                &mut order,
                &mut trades,
                &mut prices_to_remove,
            ),
            Side::Ask => match_levels(
                opposite.iter_mut().rev(),
                |p| limit <= p,
                slab,
                ids,
                &mut order,
                &mut trades,
                &mut prices_to_remove,
            ),
        }
        for price in prices_to_remove {
            opposite.remove(&price);
        }

        if order.quantity > 0 {
            let level = own.entry(order.price).or_insert(Level::EMPTY);
            let slot = slab.push_back(level, order);
            ids.insert(order.id, slot);
        }

        Ok(trades)
    }

    pub fn cancel_order(&mut self, order_id: u64) -> Result<(), BookError> {
        let slot = self
            .orders
            .remove(&order_id)
            .ok_or(BookError::OrderNotFound)?;
        let Order { side, price, .. } = self.slab.nodes[slot].order;
        let levels = match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };
        if let Some(level) = levels.get_mut(&price) {
            self.slab.remove(level, slot);
            if level.is_empty() {
                levels.remove(&price);
            }
        }
        Ok(())
    }
}

#[cfg(kani)]
mod proofs;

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
    fn test_level_quantity() {
        let mut book = OrderBook::new();
        book.add_limit_order(create_order(1, Side::Bid, 100, 10))
            .unwrap();
        book.add_limit_order(create_order(2, Side::Bid, 100, 5))
            .unwrap();
        book.add_limit_order(create_order(3, Side::Ask, 102, 7))
            .unwrap();
        assert_eq!(book.level_quantity(Side::Bid, 100), 15);
        assert_eq!(book.level_quantity(Side::Ask, 100), 0);
        assert_eq!(book.level_quantity(Side::Ask, 102), 7);
        // A sell of 12 at 100 fills order 1 and 2 of order 2.
        book.add_limit_order(create_order(4, Side::Ask, 100, 12))
            .unwrap();
        assert_eq!(book.level_quantity(Side::Bid, 100), 3);
        book.cancel_order(2).unwrap();
        assert_eq!(book.level_quantity(Side::Bid, 100), 0);
        assert_eq!(book.level_quantity(Side::Bid, 99), 0);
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
        let resting = book.order(2).unwrap();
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
        assert!(book.order(1).is_none());

        // Verify it doesn't match after cancellation
        let trades = book
            .add_limit_order(create_order(2, Side::Ask, 100, 10))
            .unwrap();
        assert!(trades.is_empty());
    }
    /// Slots of cancelled and filled orders are reused before the slab grows,
    /// and a level's queue stays in time priority across reuse.
    #[test]
    fn test_freed_slots_are_reused() {
        let mut book = OrderBook::new();
        for id in 1..=3 {
            book.add_limit_order(create_order(id, Side::Bid, 100, 10))
                .unwrap();
        }
        book.cancel_order(2).unwrap();
        book.add_limit_order(create_order(4, Side::Ask, 100, 10))
            .unwrap();
        assert_eq!(book.slab.nodes.len(), 3);
        book.add_limit_order(create_order(5, Side::Bid, 100, 10))
            .unwrap();
        book.add_limit_order(create_order(6, Side::Bid, 100, 10))
            .unwrap();
        assert_eq!(book.slab.nodes.len(), 3);
        let ids: Vec<u64> = book.levels(Side::Bid)[0].1.iter().map(|o| o.id).collect();
        assert_eq!(ids, vec![3, 5, 6]);
        book.add_limit_order(create_order(7, Side::Bid, 100, 10))
            .unwrap();
        assert_eq!(book.slab.nodes.len(), 4);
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
        assert!(book.order(1).is_none());
        assert!(book.order(2).is_none());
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
        let resting = book.order(2).unwrap();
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
