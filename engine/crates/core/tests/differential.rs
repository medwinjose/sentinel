//! Differential test of the order book against a reference implementation.
//!
//! The reference keeps every resting order in one vector, in the order the
//! orders came to rest, and finds each match by a linear scan: the best
//! price on the other side that the incoming order accepts, and at that
//! price the order that came to rest first. A partly filled order keeps its
//! place. It is slow, and short enough to check by reading.
//!
//! The rules both books follow: a price must be positive and a quantity
//! between 1 and `MAX_ORDER_QUANTITY` (checked in that order); an id is a duplicate only while an
//! order with that id rests, so an id can be used again once its order has
//! filled or been cancelled; a trade is at the resting order's price and
//! carries the incoming order's timestamp; an agent's orders may trade with
//! each other.
//!
//! After every action the two books must return the same result, the same
//! trades in the same order or the same error, and after every action (in
//! the long run, every few actions) they must agree on every read-only
//! query: each side level by level, best prices with and without each
//! agent, depth and imbalance at several distances, and each id's order.

use proptest::prelude::*;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{AgentId, BookError, Order, Side, Trade, MAX_ORDER_QUANTITY};

/// Agents 0..AGENTS own the orders; every query is also asked without each.
const AGENTS: AgentId = 4;
/// Distances for `depth_within` and `imbalance`, negative and extreme included.
const TICKS: [i64; 7] = [-1, 0, 1, 2, 5, 1_000, i64::MAX];

#[derive(Default)]
struct RefBook {
    /// Resting orders in the order they came to rest.
    resting: Vec<Order>,
}

impl RefBook {
    fn add(&mut self, mut order: Order) -> Result<Vec<Trade>, BookError> {
        if order.price <= 0 {
            return Err(BookError::InvalidPrice);
        }
        if order.quantity == 0 || order.quantity > MAX_ORDER_QUANTITY {
            return Err(BookError::InvalidQuantity);
        }
        if self.resting.iter().any(|o| o.id == order.id) {
            return Err(BookError::DuplicateOrderId);
        }
        let mut trades = Vec::new();
        while order.quantity > 0 {
            let Some(i) = self.next_maker(&order) else {
                break;
            };
            let maker = &mut self.resting[i];
            let quantity = order.quantity.min(maker.quantity);
            trades.push(Trade {
                maker_order_id: maker.id,
                taker_order_id: order.id,
                maker_agent_id: maker.agent_id,
                taker_agent_id: order.agent_id,
                taker_side: order.side,
                price: maker.price,
                quantity,
                timestamp: order.timestamp,
            });
            maker.quantity -= quantity;
            order.quantity -= quantity;
            if maker.quantity == 0 {
                self.resting.remove(i);
            }
        }
        if order.quantity > 0 {
            self.resting.push(order);
        }
        Ok(trades)
    }

    /// The resting order the incoming one trades with next: on the other
    /// side, at a price it accepts, the best such price, and at that price
    /// the earliest to rest (a later order replaces the choice only at a
    /// strictly better price).
    fn next_maker(&self, taker: &Order) -> Option<usize> {
        let mut best: Option<usize> = None;
        for (i, o) in self.resting.iter().enumerate() {
            let accepted = match taker.side {
                Side::Bid => o.side == Side::Ask && o.price <= taker.price,
                Side::Ask => o.side == Side::Bid && o.price >= taker.price,
            };
            if !accepted {
                continue;
            }
            let better = match best {
                None => true,
                Some(b) => match taker.side {
                    Side::Bid => o.price < self.resting[b].price,
                    Side::Ask => o.price > self.resting[b].price,
                },
            };
            if better {
                best = Some(i);
            }
        }
        best
    }

    fn cancel(&mut self, id: u64) -> Result<(), BookError> {
        match self.resting.iter().position(|o| o.id == id) {
            Some(i) => {
                self.resting.remove(i);
                Ok(())
            }
            None => Err(BookError::OrderNotFound),
        }
    }

    /// Orders of one side, without `exclude`'s, in the order they came to rest.
    fn side(&self, side: Side, exclude: Option<AgentId>) -> impl Iterator<Item = &Order> {
        self.resting
            .iter()
            .filter(move |o| o.side == side && exclude != Some(o.agent_id))
    }

    fn best(&self, side: Side, exclude: Option<AgentId>) -> Option<i64> {
        let prices = self.side(side, exclude).map(|o| o.price);
        match side {
            Side::Bid => prices.max(),
            Side::Ask => prices.min(),
        }
    }

    fn depth_within(&self, side: Side, ticks: i64, exclude: Option<AgentId>) -> u64 {
        let Some(best) = self.best(side, exclude) else {
            return 0;
        };
        let ticks = i128::from(ticks.max(0));
        self.side(side, exclude)
            .filter(|o| (i128::from(o.price) - i128::from(best)).abs() <= ticks)
            .map(|o| o.quantity)
            .sum()
    }

    fn imbalance(&self, ticks: i64, exclude: Option<AgentId>) -> Option<f64> {
        let b = self.depth_within(Side::Bid, ticks, exclude) as f64;
        let a = self.depth_within(Side::Ask, ticks, exclude) as f64;
        (a + b > 0.0).then_some((b - a) / (b + a))
    }

    fn levels(&self, side: Side) -> Vec<(i64, Vec<Order>)> {
        let mut prices: Vec<i64> = self.side(side, None).map(|o| o.price).collect();
        prices.sort_unstable();
        prices.dedup();
        if side == Side::Bid {
            prices.reverse();
        }
        prices
            .into_iter()
            .map(|p| {
                (
                    p,
                    self.side(side, None)
                        .filter(|o| o.price == p)
                        .copied()
                        .collect(),
                )
            })
            .collect()
    }
}

/// Every read-only query of the two books, compared. `ids` are the order
/// ids the run can use.
fn compare(book: &OrderBook, model: &RefBook, ids: u64) -> Result<(), String> {
    fn same<T: PartialEq + std::fmt::Debug>(what: &str, got: T, want: T) -> Result<(), String> {
        if got == want {
            Ok(())
        } else {
            Err(format!("{what}: book {got:?}, reference {want:?}"))
        }
    }
    for side in [Side::Bid, Side::Ask] {
        same(
            &format!("levels {side:?}"),
            book.levels(side),
            model.levels(side),
        )?;
        same(
            &format!("resting quantity {side:?}"),
            book.resting_quantity(side),
            model.side(side, None).map(|o| o.quantity).sum(),
        )?;
    }
    same("best bid", book.best_bid(), model.best(Side::Bid, None))?;
    same("best ask", book.best_ask(), model.best(Side::Ask, None))?;
    let spread = match (model.best(Side::Bid, None), model.best(Side::Ask, None)) {
        (Some(b), Some(a)) => Some(a - b),
        _ => None,
    };
    same("spread", book.spread(), spread)?;
    let excludes = std::iter::once(None).chain((0..AGENTS).map(Some));
    for exclude in excludes {
        if let Some(agent) = exclude {
            same(
                &format!("best bid without {agent}"),
                book.best_bid_excluding(agent),
                model.best(Side::Bid, exclude),
            )?;
            same(
                &format!("best ask without {agent}"),
                book.best_ask_excluding(agent),
                model.best(Side::Ask, exclude),
            )?;
        }
        for ticks in TICKS {
            for side in [Side::Bid, Side::Ask] {
                same(
                    &format!("depth {side:?} within {ticks} without {exclude:?}"),
                    book.depth_within(side, ticks, exclude),
                    model.depth_within(side, ticks, exclude),
                )?;
            }
            same(
                &format!("imbalance within {ticks} without {exclude:?}"),
                book.imbalance(ticks, exclude).map(f64::to_bits),
                model.imbalance(ticks, exclude).map(f64::to_bits),
            )?;
        }
    }
    for id in 0..ids {
        same(
            &format!("order {id}"),
            book.order(id).copied(),
            model.resting.iter().find(|o| o.id == id).copied(),
        )?;
    }
    Ok(())
}

/// Applies one action to both books and compares what they return.
fn step(
    book: &mut OrderBook,
    model: &mut RefBook,
    action: &Action,
    tally: &mut Tally,
) -> Result<(), String> {
    match *action {
        Action::Place(order) => {
            let got = book.add_limit_order(order);
            let want = model.add(order);
            if got != want {
                return Err(format!("{order:?}: book {got:?}, reference {want:?}"));
            }
            match want {
                Ok(trades) => {
                    tally.trades += trades.len();
                    tally.multi_trade_orders += usize::from(trades.len() > 1);
                }
                Err(BookError::DuplicateOrderId) => tally.duplicates += 1,
                Err(_) => tally.invalid += 1,
            }
        }
        Action::Cancel(id) => {
            let got = book.cancel_order(id);
            let want = model.cancel(id);
            if got != want {
                return Err(format!("cancel {id}: book {got:?}, reference {want:?}"));
            }
            match want {
                Ok(()) => tally.cancels += 1,
                Err(_) => tally.missed_cancels += 1,
            }
        }
    }
    Ok(())
}

/// What a run exercised.
#[derive(Debug, Default)]
struct Tally {
    trades: usize,
    multi_trade_orders: usize,
    duplicates: usize,
    invalid: usize,
    cancels: usize,
    missed_cancels: usize,
}

#[derive(Clone, Debug)]
enum Action {
    Place(Order),
    Cancel(u64),
}

/// Ids in 0..IDS: small enough that ids are often used again, both while
/// their order rests (a duplicate) and after it has left the book.
const IDS: u64 = 48;

fn side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Bid), Just(Side::Ask)]
}

/// Mostly prices within a few ticks of each other, so that orders cross and
/// levels fill and empty; sometimes invalid or extreme prices.
fn price() -> impl Strategy<Value = i64> {
    prop_oneof![
        20 => 96..=104i64,
        1 => prop_oneof![Just(i64::MIN), Just(-1i64), Just(0i64), Just(1i64), Just(i64::MAX)],
    ]
}

/// Mostly small quantities; sometimes zero, large, at the maximum or above it.
fn quantity() -> impl Strategy<Value = u64> {
    prop_oneof![
        20 => 1..=12u64,
        1 => prop_oneof![
            Just(0u64),
            1_000u64..=1_000_000,
            Just(MAX_ORDER_QUANTITY),
            Just(MAX_ORDER_QUANTITY + 1),
            Just(u64::MAX),
        ],
    ]
}

fn actions() -> impl Strategy<Value = Vec<Action>> {
    let place = (0..IDS, 0..AGENTS, side(), price(), quantity());
    let action = prop_oneof![
        3 => place.prop_map(|(id, agent_id, side, price, quantity)| Action::Place(Order {
            id,
            agent_id,
            side,
            price,
            quantity,
            timestamp: 0,
        })),
        1 => (0..IDS).prop_map(Action::Cancel),
    ];
    proptest::collection::vec(action, 1..200).prop_map(|mut list| {
        // Timestamps in action order, as an exchange would stamp them.
        for (t, a) in list.iter_mut().enumerate() {
            if let Action::Place(o) = a {
                o.timestamp = t as u64;
            }
        }
        list
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1_000))]

    /// Short random sequences, full comparison after every action.
    #[test]
    fn book_matches_reference(actions in actions()) {
        let mut book = OrderBook::new();
        let mut model = RefBook::default();
        let mut tally = Tally::default();
        for (i, action) in actions.iter().enumerate() {
            let checked = step(&mut book, &mut model, action, &mut tally)
                .and_then(|()| compare(&book, &model, IDS));
            prop_assert!(checked.is_ok(), "action {}: {}", i, checked.unwrap_err());
        }
    }
}

/// One long seeded sequence over a deeper book: results compared after
/// every action, every query after every 25th and at the end. Also counts
/// what the run exercised, so a generator that stopped crossing or
/// cancelling would show.
#[test]
fn book_matches_reference_on_a_long_seeded_run() {
    const ACTIONS: usize = 20_000;
    const LONG_IDS: u64 = 1_500;
    let mut rng = StdRng::seed_from_u64(25);
    let mut book = OrderBook::new();
    let mut model = RefBook::default();
    let mut tally = Tally::default();
    for t in 0..ACTIONS {
        let id = rng.random_range(0..LONG_IDS);
        let action = if rng.random_bool(0.7) {
            let side = if rng.random_bool(0.5) {
                Side::Bid
            } else {
                Side::Ask
            };
            Action::Place(Order {
                id,
                agent_id: rng.random_range(0..AGENTS),
                side,
                price: rng.random_range(80..=120),
                quantity: rng.random_range(1..=50),
                timestamp: t as u64,
            })
        } else {
            Action::Cancel(id)
        };
        if let Err(e) = step(&mut book, &mut model, &action, &mut tally) {
            panic!("action {t}: {e}");
        }
        if t % 25 == 0 || t + 1 == ACTIONS {
            if let Err(e) = compare(&book, &model, LONG_IDS) {
                panic!("after action {t}: {e}");
            }
        }
    }
    println!("{tally:?}, resting at the end: {}", model.resting.len());
    assert!(tally.trades > 1_000 && tally.multi_trade_orders > 100);
    assert!(tally.cancels > 1_000 && tally.missed_cancels > 1_000);
    assert!(tally.duplicates > 100);
}
