//! The matching core behind the gateway: one order book, the map from each
//! client's order ids to the book's, and the reports each request produces.
//! Deterministic and without I/O: the same requests in the same order give
//! the same reports.

use std::collections::{HashMap, HashSet};

use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side, MAX_ORDER_QUANTITY};

use crate::protocol::{RejectReason, Report, Request, SIDE_ASK, SIDE_BID};

/// A trade as the market-data feed reports it: price and quantity, the
/// incoming order's side and the match id the fills carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MdTrade {
    pub price: i64,
    pub quantity: u64,
    pub aggressor: u8,
    pub match_id: u64,
}

/// A client's resting order.
#[derive(Clone, Copy, Debug)]
struct Live {
    client: u32,
    cl_ord_id: u64,
    side: u8,
}

#[derive(Default)]
pub struct Exchange {
    book: OrderBook,
    next_order_id: u64,
    next_match_id: u64,
    /// Logical time: one step per accepted order, stamped on its book entry.
    clock: u64,
    /// (client, client order id) → book order id, for resting orders.
    by_client: HashMap<(u32, u64), u64>,
    /// Book order id → owner, for resting orders.
    by_order: HashMap<u64, Live>,
    /// Every client order id ever accepted or rejected as a duplicate
    /// check; ids are never reused within a session's lifetime.
    used: HashSet<(u32, u64)>,
    /// Requests in the order they were applied, when recording is on.
    log: Option<Vec<(u32, Request)>>,
    /// Trades and touched price levels (side code, price) since the last
    /// call of `take_market_data`.
    md_trades: Vec<MdTrade>,
    md_levels: Vec<(u8, i64)>,
}

fn side_of(code: u8) -> Option<Side> {
    match code {
        SIDE_BID => Some(Side::Bid),
        SIDE_ASK => Some(Side::Ask),
        _ => None,
    }
}

fn side_code(side: Side) -> u8 {
    match side {
        Side::Bid => SIDE_BID,
        Side::Ask => SIDE_ASK,
    }
}

impl Exchange {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keeps every applied request, in order (for tests and audits).
    pub fn with_log(mut self) -> Self {
        self.log = Some(Vec::new());
        self
    }

    pub fn log(&self) -> &[(u32, Request)] {
        self.log.as_deref().unwrap_or(&[])
    }

    pub fn book(&self) -> &OrderBook {
        &self.book
    }

    /// The trades and the price levels touched since the last call, for the
    /// market-data feed; the levels' totals are to be read from the book.
    pub fn take_market_data(&mut self) -> (Vec<MdTrade>, Vec<(u8, i64)>) {
        (
            std::mem::take(&mut self.md_trades),
            std::mem::take(&mut self.md_levels),
        )
    }

    /// Applies one request of `client`; returns the reports, each addressed
    /// to its client, in the order they are to be sent.
    pub fn apply(&mut self, client: u32, request: Request) -> Vec<(u32, Report)> {
        if let Some(log) = self.log.as_mut() {
            log.push((client, request));
        }
        let mut out = Vec::new();
        match request {
            Request::NewOrder {
                cl_ord_id,
                side,
                price,
                quantity,
            } => {
                if let Err(reason) = self.check_new(client, cl_ord_id, side, price, quantity) {
                    out.push((client, Report::Reject { cl_ord_id, reason }));
                } else {
                    self.enter(client, cl_ord_id, side, price, quantity, &mut out);
                }
            }
            Request::Cancel { cl_ord_id } => match self.by_client.get(&(client, cl_ord_id)) {
                Some(&order_id) => {
                    let cancelled = self.remove_resting(order_id);
                    out.push((
                        client,
                        Report::CancelAck {
                            cl_ord_id,
                            cancelled,
                        },
                    ));
                }
                None => out.push((
                    client,
                    Report::Reject {
                        cl_ord_id,
                        reason: RejectReason::UnknownClientOrderId,
                    },
                )),
            },
            Request::Replace {
                cl_ord_id,
                new_cl_ord_id,
                price,
                quantity,
            } => {
                let Some(&order_id) = self.by_client.get(&(client, cl_ord_id)) else {
                    out.push((
                        client,
                        Report::Reject {
                            cl_ord_id,
                            reason: RejectReason::UnknownClientOrderId,
                        },
                    ));
                    return out;
                };
                let side = self.by_order.get(&order_id).map_or(SIDE_BID, |l| l.side);
                if let Err(reason) = self.check_new(client, new_cl_ord_id, side, price, quantity) {
                    out.push((
                        client,
                        Report::Reject {
                            cl_ord_id: new_cl_ord_id,
                            reason,
                        },
                    ));
                    return out;
                }
                let cancelled = self.remove_resting(order_id);
                out.push((
                    client,
                    Report::CancelAck {
                        cl_ord_id,
                        cancelled,
                    },
                ));
                self.enter(client, new_cl_ord_id, side, price, quantity, &mut out);
            }
        }
        out
    }

    fn check_new(
        &mut self,
        client: u32,
        cl_ord_id: u64,
        side: u8,
        price: i64,
        quantity: u64,
    ) -> Result<(), RejectReason> {
        if side_of(side).is_none() {
            return Err(RejectReason::InvalidSide);
        }
        if price <= 0 {
            return Err(RejectReason::InvalidPrice);
        }
        if quantity == 0 || quantity > MAX_ORDER_QUANTITY {
            return Err(RejectReason::InvalidQuantity);
        }
        if !self.used.insert((client, cl_ord_id)) {
            return Err(RejectReason::DuplicateClientOrderId);
        }
        Ok(())
    }

    /// Removes a resting order from the book and the maps; returns the
    /// quantity it still had.
    fn remove_resting(&mut self, order_id: u64) -> u64 {
        let left = self.book.order(order_id).map_or(0, |o| o.quantity);
        if let Some(o) = self.book.order(order_id) {
            self.md_levels.push((side_code(o.side), o.price));
        }
        // The maps only hold resting orders, so the cancel finds it.
        let _ = self.book.cancel_order(order_id);
        if let Some(live) = self.by_order.remove(&order_id) {
            self.by_client.remove(&(live.client, live.cl_ord_id));
        }
        left
    }

    /// Enters a checked order: acknowledgement, then for each trade the
    /// resting order's fill and the incoming order's fill.
    fn enter(
        &mut self,
        client: u32,
        cl_ord_id: u64,
        side: u8,
        price: i64,
        quantity: u64,
        out: &mut Vec<(u32, Report)>,
    ) {
        self.next_order_id += 1;
        self.clock += 1;
        let order_id = self.next_order_id;
        out.push((
            client,
            Report::Ack {
                cl_ord_id,
                order_id,
            },
        ));
        let Some(book_side) = side_of(side) else {
            return;
        };
        let trades = match self.book.add_limit_order(Order {
            id: order_id,
            agent_id: client,
            side: book_side,
            price,
            quantity,
            timestamp: self.clock,
        }) {
            Ok(trades) => trades,
            // Checked above; the book's own checks are the same.
            Err(_) => return,
        };
        let mut remaining = quantity;
        self.md_levels.push((side, price));
        for t in &trades {
            self.next_match_id += 1;
            remaining -= t.quantity;
            self.md_levels
                .push((side_code(book_side.opposite()), t.price));
            self.md_trades.push(MdTrade {
                price: t.price,
                quantity: t.quantity,
                aggressor: side,
                match_id: self.next_match_id,
            });
            if let Some(maker) = self.by_order.get(&t.maker_order_id).copied() {
                let maker_left = self.book.order(t.maker_order_id).map_or(0, |o| o.quantity);
                out.push((
                    maker.client,
                    Report::Fill {
                        cl_ord_id: maker.cl_ord_id,
                        order_id: t.maker_order_id,
                        side: maker.side,
                        price: t.price,
                        quantity: t.quantity,
                        leaves: maker_left,
                        liquidity: 0,
                        match_id: self.next_match_id,
                    },
                ));
                if maker_left == 0 {
                    self.by_order.remove(&t.maker_order_id);
                    self.by_client.remove(&(maker.client, maker.cl_ord_id));
                }
            }
            out.push((
                client,
                Report::Fill {
                    cl_ord_id,
                    order_id,
                    side,
                    price: t.price,
                    quantity: t.quantity,
                    leaves: remaining,
                    liquidity: 1,
                    match_id: self.next_match_id,
                },
            ));
        }
        if remaining > 0 {
            self.by_client.insert((client, cl_ord_id), order_id);
            self.by_order.insert(
                order_id,
                Live {
                    client,
                    cl_ord_id,
                    side,
                },
            );
        }
    }
}
