//! How well displayed depth foretells the price: the order imbalance at every
//! whole second of a run, with the mid and the direction of its next change.
//!
//! The definition is the one used on exchange data in
//! `docs/empirical-microstructure.md`: the state in force at a second, against
//! the first later change of the mid if it comes within `NEXT_MOVE_SECONDS`.
//! Recording changes nothing in a run.

use crate::action::IMBALANCE_TICKS;
use sentinel_core::book::OrderBook;
use sentinel_core::order::AgentId;

/// A change of the mid later than this many seconds after a sample is not its next move.
pub const NEXT_MOVE_SECONDS: f64 = 60.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SignalSample {
    /// Whole seconds since the start of the run.
    pub second: u64,
    /// The mid in force, in ticks.
    pub mid: f64,
    /// The fundamental value, in ticks.
    pub value: i64,
    /// (bid − ask) / (bid + ask) quantity at the best prices, every order
    /// counted; `None` while a side is empty.
    pub touch: Option<f64>,
    /// The same without the market maker's orders.
    pub touch_others: Option<f64>,
    /// Within `IMBALANCE_TICKS` of the best prices without the market maker's
    /// orders: what the market maker reads.
    pub near_others: Option<f64>,
    /// +1 if the next change of the mid is up, −1 if down, 0 if none came in time.
    pub next_move: i8,
}

/// Collects the samples of one run.
#[derive(Clone, Debug)]
pub(crate) struct SignalTracker {
    market_maker: AgentId,
    samples: Vec<SignalSample>,
    /// Samples before this one have their next move, or have none.
    resolved: usize,
    last_mid: f64,
}

/// The imbalance, or `None` unless both sides hold an order that counts.
fn two_sided(book: &OrderBook, ticks: i64, without: Option<AgentId>) -> Option<f64> {
    let (bid, ask) = match without {
        Some(a) => (book.best_bid_excluding(a), book.best_ask_excluding(a)),
        None => (book.best_bid(), book.best_ask()),
    };
    bid.and(ask)?;
    book.imbalance(ticks, without)
}

impl SignalTracker {
    pub(crate) fn new(market_maker: AgentId, mid: f64) -> Self {
        Self {
            market_maker,
            samples: Vec::new(),
            resolved: 0,
            last_mid: mid,
        }
    }

    /// Samples every whole second reached at grid time `time`, at which the
    /// value is `value`, from the book in force.
    pub(crate) fn sample_until(&mut self, time: f64, value: i64, book: &OrderBook, mid: f64) {
        loop {
            let second = self.samples.len() as u64 + 1;
            // The margin takes a grid time that is a whole second up to rounding.
            if second as f64 > time + 1e-9 {
                return;
            }
            self.samples.push(SignalSample {
                second,
                mid,
                value,
                touch: two_sided(book, 0, None),
                touch_others: two_sided(book, 0, Some(self.market_maker)),
                near_others: two_sided(book, IMBALANCE_TICKS, Some(self.market_maker)),
                next_move: 0,
            });
        }
    }

    /// The mid after an event at `time`. A change is the next move of every
    /// sample taken since the last one.
    pub(crate) fn on_mid(&mut self, time: f64, mid: f64) {
        if mid == self.last_mid {
            return;
        }
        let up = mid > self.last_mid;
        self.last_mid = mid;
        for s in self.samples.iter_mut().skip(self.resolved) {
            if time - s.second as f64 <= NEXT_MOVE_SECONDS {
                s.next_move = if up { 1 } else { -1 };
            }
        }
        self.resolved = self.samples.len();
    }

    pub(crate) fn finish(self) -> Vec<SignalSample> {
        self.samples
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_core::order::{Order, Side};

    fn book(orders: &[(AgentId, Side, i64, u64)]) -> OrderBook {
        let mut b = OrderBook::new();
        for (i, &(agent_id, side, price, quantity)) in orders.iter().enumerate() {
            b.add_limit_order(Order {
                id: i as u64 + 1,
                agent_id,
                side,
                price,
                quantity,
                timestamp: 0,
            })
            .unwrap();
        }
        b
    }

    /// Others: 30 bid at 99 and 10 at 97, 10 asked at 102. The market maker
    /// (5): 1 bid at 100, 1 asked at 101.
    #[test]
    fn the_three_imbalances_by_hand() {
        let b = book(&[
            (1, Side::Bid, 99, 30),
            (1, Side::Bid, 97, 10),
            (1, Side::Ask, 102, 10),
            (5, Side::Bid, 100, 1),
            (5, Side::Ask, 101, 1),
        ]);
        let mut t = SignalTracker::new(5, 100.5);
        t.sample_until(0.9, 101, &b, 100.5);
        assert!(t.samples.is_empty());
        t.sample_until(1.0 - 1e-12, 101, &b, 100.5);
        t.sample_until(3.5, 104, &b, 100.5);
        let s = t.finish();
        assert_eq!(s.iter().map(|x| x.second).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(s[0].touch, Some(0.0));
        assert_eq!(s[0].touch_others, Some(0.5));
        assert_eq!(s[0].near_others, Some(0.6));
        assert_eq!((s[0].mid, s[0].next_move), (100.5, 0));
        assert_eq!(
            s.iter().map(|x| x.value).collect::<Vec<_>>(),
            [101, 104, 104]
        );
    }

    #[test]
    fn an_empty_side_has_no_imbalance() {
        let b = book(&[(1, Side::Bid, 99, 30), (5, Side::Ask, 101, 1)]);
        let mut t = SignalTracker::new(5, 100.0);
        t.sample_until(1.0, 100, &b, 100.0);
        let s = t.finish()[0];
        assert_eq!(s.touch, Some(29.0 / 31.0));
        assert_eq!((s.touch_others, s.near_others), (None, None));
    }

    /// Samples at 1 and 2 s, up at 2.5; sample at 3, down at 3.2; samples at 4
    /// to 7, the next change at 65: too late for 4, in time for 5 to 7.
    #[test]
    fn the_next_move_is_the_first_later_change_within_a_minute() {
        let b = book(&[(1, Side::Bid, 99, 30), (1, Side::Ask, 101, 30)]);
        let mut t = SignalTracker::new(5, 100.0);
        t.sample_until(2.5, 100, &b, 100.0);
        t.on_mid(2.5, 100.0);
        assert_eq!(t.samples[0].next_move, 0, "no change is no move");
        t.on_mid(2.5, 100.5);
        t.sample_until(3.2, 100, &b, 100.5);
        t.on_mid(3.2, 99.0);
        t.sample_until(7.9, 100, &b, 99.0);
        t.on_mid(65.0, 99.5);
        let moves: Vec<i8> = t.finish().iter().map(|s| s.next_move).collect();
        assert_eq!(moves, [1, 1, -1, 0, 1, 1, 1]);
    }
}
