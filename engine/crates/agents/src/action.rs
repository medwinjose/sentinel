use sentinel_core::book::OrderBook;
use sentinel_core::order::Order;

/// Converts simulation time in seconds to the timestamp unit every agent
/// and the trust scorer use: whole microseconds since the start of the run.
pub fn micros(seconds: f64) -> u64 {
    (seconds * 1_000_000.0) as u64
}

/// Ticks from each best price within which the agents that react to depth
/// (the noise trader and the market maker) measure the order imbalance.
pub const IMBALANCE_TICKS: i64 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentAction {
    PlaceOrder(Order),
    CancelOrder { timestamp: u64, order_id: u64 },
}

impl AgentAction {
    pub fn timestamp(&self) -> u64 {
        match self {
            AgentAction::PlaceOrder(o) => o.timestamp,
            AgentAction::CancelOrder { timestamp, .. } => *timestamp,
        }
    }
}

/// Price for a bid that joins the best bid: the best bid, or one tick below the
/// best ask when no bid rests, or `empty` on an empty book. With only the
/// opposite side present, a fixed level could cross the whole of that side.
pub fn join_bid(book: &OrderBook, empty: i64) -> i64 {
    book.best_bid()
        .or_else(|| book.best_ask().map(|a| (a - 1).max(1)))
        .unwrap_or(empty)
}

/// Price for an ask that joins the best ask: the best ask, or one tick above
/// the best bid when no ask rests, or `empty` on an empty book.
pub fn join_ask(book: &OrderBook, empty: i64) -> i64 {
    book.best_ask()
        .or_else(|| book.best_bid().map(|b| b + 1))
        .unwrap_or(empty)
}

/// Price for a bid that takes the best ask: the best ask, or the best bid when
/// no ask rests (there is nothing to take), or `empty` on an empty book.
pub fn take_ask(book: &OrderBook, empty: i64) -> i64 {
    book.best_ask().or_else(|| book.best_bid()).unwrap_or(empty)
}

/// Price for an ask that takes the best bid: the best bid, or the best ask when
/// no bid rests, or `empty` on an empty book.
pub fn take_bid(book: &OrderBook, empty: i64) -> i64 {
    book.best_bid().or_else(|| book.best_ask()).unwrap_or(empty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_core::order::Side;

    fn book_with(side: Side, price: i64) -> OrderBook {
        let mut book = OrderBook::new();
        book.add_limit_order(Order {
            id: 1,
            agent_id: 0,
            side,
            price,
            quantity: 5,
            timestamp: 0,
        })
        .unwrap();
        book
    }

    /// With only bids resting at 130,000, a joining ask is priced above them and
    /// a taking bid joins them; neither is priced from the empty-book level.
    #[test]
    fn one_sided_book_prices_from_the_side_present() {
        let bids_only = book_with(Side::Bid, 130_000);
        assert_eq!(join_ask(&bids_only, 100_010), 130_001);
        assert_eq!(join_bid(&bids_only, 99_990), 130_000);
        assert_eq!(take_ask(&bids_only, 100_000), 130_000);
        assert_eq!(take_bid(&bids_only, 100_000), 130_000);

        let asks_only = book_with(Side::Ask, 70_000);
        assert_eq!(join_bid(&asks_only, 99_990), 69_999);
        assert_eq!(join_ask(&asks_only, 100_010), 70_000);
        assert_eq!(take_bid(&asks_only, 100_000), 70_000);
        assert_eq!(take_ask(&asks_only, 100_000), 70_000);

        let empty = OrderBook::new();
        assert_eq!(join_bid(&empty, 99_990), 99_990);
        assert_eq!(join_ask(&empty, 100_010), 100_010);
    }

    /// A joining order never trades on arrival against the side present.
    #[test]
    fn joining_order_does_not_cross() {
        let mut bids_only = book_with(Side::Bid, 130_000);
        let ask = Order {
            id: 2,
            agent_id: 1,
            side: Side::Ask,
            price: join_ask(&bids_only, 100_010),
            quantity: 5,
            timestamp: 1,
        };
        assert!(bids_only.add_limit_order(ask).unwrap().is_empty());
    }
}
