use proptest::collection::vec;
use proptest::prelude::*;
use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Debug)]
enum Action {
    Insert {
        trader_id: u64,
        side: Side,
        price: i64,
        quantity: u64,
    },
    Cancel {
        order_id: u64,
    },
}

// Strategy to generate random LOB actions
fn action_strategy() -> impl Strategy<Value = Action> {
    prop_oneof![
        3 => (1..10u64, prop_oneof![Just(Side::Bid), Just(Side::Ask)], 50..150i64, 1..100u64).prop_map(|(trader_id, side, price, quantity)| Action::Insert { trader_id, side, price, quantity }),
        1 => (1..1000u64).prop_map(|order_id| Action::Cancel { order_id }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    #[test]
    fn test_conservation(actions in vec(action_strategy(), 1..100)) {
        let mut book = OrderBook::new();
        let mut order_id_counter = 1;

        let mut total_submitted_bids = 0;
        let mut total_submitted_asks = 0;
        let mut total_canceled_bids = 0;
        let mut total_canceled_asks = 0;
        let mut total_traded_quantity = 0;
        let mut order_sides = std::collections::HashMap::new();
        let mut order_quantities = std::collections::HashMap::new();

        for action in actions {
            match action {
                Action::Insert { side, price, quantity, .. } => {
                    let order = Order {
                        id: order_id_counter,
                        agent_id: 1,
                        side,
                        price,
                        quantity,
                        timestamp: order_id_counter,
                    };
                    order_sides.insert(order.id, side);
                    order_quantities.insert(order.id, quantity);
                    order_id_counter += 1;

                    if side == Side::Bid { total_submitted_bids += quantity; }
                    else { total_submitted_asks += quantity; }

                    let trades = book.add_limit_order(order).unwrap();

                    for trade in trades {
                        total_traded_quantity += trade.quantity;
                        *order_quantities.get_mut(&trade.maker_order_id).unwrap() -= trade.quantity;
                        *order_quantities.get_mut(&trade.taker_order_id).unwrap() -= trade.quantity;
                    }
                }
                Action::Cancel { order_id } => {
                    if book.cancel_order(order_id).is_ok() {
                        let q = *order_quantities.get(&order_id).unwrap();
                        let side = *order_sides.get(&order_id).unwrap();
                        if side == Side::Bid { total_canceled_bids += q; }
                        else { total_canceled_asks += q; }
                        *order_quantities.get_mut(&order_id).unwrap() -= q;
                    }
                }
            }
        }

        // Every order the model expects to rest must rest in the book with
        // the same remaining quantity, and every other order must be gone.
        for (id, qty) in order_quantities.iter() {
            let in_book = book.order(*id).map(|o| o.quantity);
            if *qty > 0 {
                prop_assert_eq!(in_book, Some(*qty), "order {} remaining quantity", id);
            } else {
                prop_assert_eq!(in_book, None, "order {} should not rest", id);
            }
        }

        // Quantities read from the book's own price levels.
        let resting_bids = book.resting_quantity(Side::Bid);
        let resting_asks = book.resting_quantity(Side::Ask);

        prop_assert_eq!(total_submitted_bids, total_traded_quantity + resting_bids + total_canceled_bids);
        prop_assert_eq!(total_submitted_asks, total_traded_quantity + resting_asks + total_canceled_asks);
    }

    #[test]
    fn test_no_negative_cash_and_assets(actions in vec(action_strategy(), 1..100)) {
        let mut book = OrderBook::new();
        let mut cash_ledger: HashMap<u64, i64> = HashMap::new();
        let mut position_ledger: HashMap<u64, i64> = HashMap::new();
        let mut order_owners: HashMap<u64, u64> = HashMap::new();
        let mut order_id_counter = 1;

        // Give each trader 100,000 starting cash and 1,000 starting shares
        for t in 1..10 {
            cash_ledger.insert(t, 100_000);
            position_ledger.insert(t, 1_000);
        }

        for action in actions {
            match action {
                Action::Insert { trader_id, side, price, quantity } => {
                    let cost = price * (quantity as i64);
                    let cash = *cash_ledger.get(&trader_id).unwrap_or(&0);
                    let pos = *position_ledger.get(&trader_id).unwrap_or(&0);

                    // Skip orders the trader cannot afford (prevent negative cash/assets going into a fill)
                    if side == Side::Bid && cash < cost {
                        continue;
                    }
                    if side == Side::Ask && pos < (quantity as i64) {
                        continue;
                    }

                    // Reserve assets (assume fully executed at limit price for reservation)
                    if side == Side::Bid {
                        *cash_ledger.get_mut(&trader_id).unwrap() -= cost;
                    } else {
                        *position_ledger.get_mut(&trader_id).unwrap() -= quantity as i64;
                    }

                    let order = Order {
                        id: order_id_counter,
                        agent_id: 1,
                        side,
                        price,
                        quantity,
                        timestamp: order_id_counter,
                    };
                    order_owners.insert(order_id_counter, trader_id);
                    order_id_counter += 1;

                    let trades = book.add_limit_order(order).unwrap();

                    for trade in trades {
                        let maker = *order_owners.get(&trade.maker_order_id).unwrap();
                        let taker = *order_owners.get(&trade.taker_order_id).unwrap();
                        let trade_val = trade.price * (trade.quantity as i64);

                        if side == Side::Bid {
                            // Taker is buyer, Maker is seller
                            *position_ledger.get_mut(&taker).unwrap() += trade.quantity as i64;
                            let refund = (price - trade.price) * (trade.quantity as i64);
                            *cash_ledger.get_mut(&taker).unwrap() += refund;

                            // Maker (seller) gets cash
                            *cash_ledger.get_mut(&maker).unwrap() += trade_val;
                        } else {
                            // Taker is seller, Maker is buyer
                            *cash_ledger.get_mut(&taker).unwrap() += trade_val;

                            // Maker (buyer) gets shares
                            *position_ledger.get_mut(&maker).unwrap() += trade.quantity as i64;
                        }
                    }
                }
                Action::Cancel { order_id } => {
                    let _ = book.cancel_order(order_id);
                }
            }
        }

        // INVARIANT 2: No negative cash or positions
        for (trader, cash) in cash_ledger.iter() {
            prop_assert!(*cash >= 0, "Trader {} has negative cash: {}", trader, cash);
        }
        for (trader, pos) in position_ledger.iter() {
            prop_assert!(*pos >= 0, "Trader {} has negative position: {}", trader, pos);
        }
    }

    #[test]
    fn test_price_time_priority(actions in vec(action_strategy(), 1..100)) {
        let mut book = OrderBook::new();
        let mut order_id_counter = 1;
        // Map from price -> Queue of (order_id, remaining_qty)
        let mut price_levels: HashMap<i64, VecDeque<(u64, u64)>> = HashMap::new();

        for action in actions {
            match action {
                Action::Insert { side, price, quantity, .. } => {
                    let order = Order {
                        id: order_id_counter,
                        agent_id: 1,
                        side,
                        price,
                        quantity,
                        timestamp: order_id_counter,
                    };
                    order_id_counter += 1;

                    let trades = book.add_limit_order(order).unwrap();

                    let mut remaining_qty = quantity;
                    for trade in trades {
                        // The maker MUST be the front of the queue for `trade.price`
                        let level_queue = price_levels.get_mut(&trade.price).unwrap();
                        let (expected_maker, expected_qty) = level_queue.front_mut().unwrap();

                        prop_assert_eq!(
                            trade.maker_order_id,
                            *expected_maker,
                            "Price-time priority violated! Expected order {} to fill first at price {}, but got {}",
                            expected_maker, trade.price, trade.maker_order_id
                        );

                        // Deduct from maker's resting quantity
                        *expected_qty -= trade.quantity;
                        if *expected_qty == 0 {
                            level_queue.pop_front();
                        }

                        remaining_qty -= trade.quantity;
                    }

                    // If order has remaining quantity, it rests in the book
                    if remaining_qty > 0 {
                        price_levels.entry(price).or_default().push_back((order.id, remaining_qty));
                    }
                },
                Action::Cancel { order_id } => {
                    if book.cancel_order(order_id).is_ok() {
                        // Remove it from our mock queues too
                        for queue in price_levels.values_mut() {
                            queue.retain(|&(id, _)| id != order_id);
                        }
                    }
                }
            }
        }
    }
}
