//! The matching core behind the gateway: one order book, the map from each
//! client's order ids to the book's, and the reports each request produces.
//! Deterministic and without I/O: the same requests in the same order give
//! the same reports.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side, MAX_ORDER_QUANTITY};

use crate::gateway::{GatewayConfig, GatewayStats};
use crate::machine::Machine;
use crate::protocol::{RejectReason, Report, Request, SIDE_ASK, SIDE_BID};
use crate::risk::{Candidate, Risk, RiskConfig};
use crate::snapshot::{Dec, DecResult, Enc, MAX_COUNTER};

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

/// Used client order ids kept per client: with older ones forgotten, an id at
/// or below the largest forgotten one is refused, used or not. An id is never
/// accepted twice, and ids that go back less than this many used ones may
/// come in any order.
pub const USED_IDS_KEPT: usize = 1_024;

/// The client order ids a client has used.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct UsedIds {
    /// Ids below this one are refused.
    lowest: u64,
    /// The largest ids used, all at or above it.
    kept: BTreeSet<u64>,
}

impl UsedIds {
    /// Uses `id` up, if it is not already.
    fn take(&mut self, id: u64) -> Result<(), RejectReason> {
        if id < self.lowest {
            return Err(RejectReason::OrderIdTooOld);
        }
        if !self.kept.insert(id) {
            return Err(RejectReason::DuplicateClientOrderId);
        }
        if self.kept.len() > USED_IDS_KEPT {
            // More than one is kept, so the first is below another id.
            if let Some(dropped) = self.kept.pop_first() {
                self.lowest = dropped + 1;
            }
        }
        Ok(())
    }

    fn is_used(&self, id: u64) -> bool {
        id < self.lowest || self.kept.contains(&id)
    }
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
    /// Per client, the order ids that may not be used (again).
    used: BTreeMap<u32, UsedIds>,
    /// Requests in the order they were applied, when recording is on.
    log: Option<Vec<(u32, Request)>>,
    /// Trades and touched price levels (side code, price) since the last
    /// call of `take_market_data`.
    md_trades: Vec<MdTrade>,
    md_levels: Vec<(u8, i64)>,
    /// Pre-trade risk limits and what they need to remember.
    risk: Risk,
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

fn not_permitted(client: u32, target: u32) -> (u32, Report) {
    (
        client,
        Report::Reject {
            cl_ord_id: u64::from(target),
            reason: RejectReason::NotPermitted,
        },
    )
}

impl Exchange {
    pub fn new() -> Self {
        Self::default()
    }

    /// An exchange that applies `cfg`'s limits to every request.
    pub fn with_risk(cfg: RiskConfig) -> Self {
        let mut x = Self::default();
        x.risk.cfg = cfg;
        x
    }

    /// Sets the limits; for an exchange that has applied no request yet, or
    /// one rebuilt from a state with the same configuration.
    pub fn set_risk(&mut self, cfg: RiskConfig) {
        self.risk.cfg = cfg;
    }

    /// A client's net position in lots (bought minus sold).
    pub fn position(&self, client: u32) -> i64 {
        self.risk.clients.get(&client).map_or(0, |c| c.position)
    }

    /// A client's resting quantity on the bid and ask side, and whether it
    /// is killed.
    pub fn open_quantity(&self, client: u32) -> (u64, u64) {
        self.risk
            .clients
            .get(&client)
            .map_or((0, 0), |c| (c.open_bid, c.open_ask))
    }

    pub fn is_killed(&self, client: u32) -> bool {
        self.risk.clients.get(&client).is_some_and(|c| c.killed)
    }

    /// Keeps every applied request, in order (for tests and audits).
    pub fn with_log(mut self) -> Self {
        self.enable_log();
        self
    }

    /// Starts keeping every request applied from now on.
    pub fn enable_log(&mut self) {
        if self.log.is_none() {
            self.log = Some(Vec::new());
        }
    }

    /// The canonical encoding of the matching state: counters and clock,
    /// every resting order in priority order (bids from the best price, then
    /// asks) with its client order id, and per client the used client order
    /// ids in ascending order. The request log and undelivered market data are not
    /// part of it.
    pub(crate) fn encode_state(&self, e: &mut Enc) {
        e.u64(self.next_order_id);
        e.u64(self.next_match_id);
        e.u64(self.clock);
        let resting: Vec<Order> = [Side::Bid, Side::Ask]
            .into_iter()
            .flat_map(|side| self.book.levels(side))
            .flat_map(|(_, orders)| orders)
            .collect();
        e.u64(resting.len() as u64);
        for o in &resting {
            let cl_ord_id = self.by_order.get(&o.id).map_or(0, |l| l.cl_ord_id);
            e.u64(o.id);
            e.u32(o.agent_id);
            e.u64(cl_ord_id);
            e.u8(side_code(o.side));
            e.i64(o.price);
            e.u64(o.quantity);
            e.u64(o.timestamp);
        }
        e.u64(self.used.len() as u64);
        for (client, ids) in &self.used {
            e.u32(*client);
            e.u64(ids.lowest);
            e.u64(ids.kept.len() as u64);
            for &id in &ids.kept {
                e.u64(id);
            }
        }
        self.risk.encode(e);
    }

    /// Rebuilds the matching state from [`encode_state`](Self::encode_state).
    /// The resting orders are entered again in priority order; since they
    /// rested together they cannot cross, and a trade means corrupt input.
    pub(crate) fn decode_state(d: &mut Dec, risk: RiskConfig) -> DecResult<Exchange> {
        let mut x = Exchange {
            next_order_id: d.u64()?,
            next_match_id: d.u64()?,
            clock: d.u64()?,
            ..Exchange::default()
        };
        if x.next_order_id.max(x.next_match_id).max(x.clock) > MAX_COUNTER {
            return Err("counter out of range");
        }
        let n = d.count(45)?;
        for _ in 0..n {
            let id = d.u64()?;
            let client = d.u32()?;
            let cl_ord_id = d.u64()?;
            let side = d.u8()?;
            let price = d.i64()?;
            let quantity = d.u64()?;
            let timestamp = d.u64()?;
            let book_side = side_of(side).ok_or("bad side in state")?;
            if id > x.next_order_id || timestamp > x.clock {
                return Err("resting order newer than the state");
            }
            let trades = x
                .book
                .add_limit_order(Order {
                    id,
                    agent_id: client,
                    side: book_side,
                    price,
                    quantity,
                    timestamp,
                })
                .map_err(|_| "resting order rejected by the book")?;
            if !trades.is_empty() {
                return Err("resting orders cross");
            }
            if x.by_client.insert((client, cl_ord_id), id).is_some() {
                return Err("client order id rests twice");
            }
            x.by_order.insert(
                id,
                Live {
                    client,
                    cl_ord_id,
                    side,
                },
            );
        }
        // Each client has used at least one id.
        let n = d.count(28)?;
        let mut last_client = None;
        for _ in 0..n {
            let client = d.u32()?;
            if last_client.is_some_and(|p| p >= client) {
                return Err("clients of used ids not in ascending order");
            }
            last_client = Some(client);
            let mut ids = UsedIds {
                lowest: d.u64()?,
                kept: BTreeSet::new(),
            };
            let kept = d.count(8)?;
            if kept == 0 || kept > USED_IDS_KEPT || (ids.lowest > 0 && kept < USED_IDS_KEPT) {
                return Err("wrong number of used ids");
            }
            for _ in 0..kept {
                let id = d.u64()?;
                if id < ids.lowest || ids.kept.last().is_some_and(|&p| p >= id) {
                    return Err("used ids not in ascending order");
                }
                ids.kept.insert(id);
            }
            x.used.insert(client, ids);
        }
        let used = |(client, id): &(u32, u64)| x.used.get(client).is_some_and(|u| u.is_used(*id));
        if !x.by_client.keys().all(used) {
            return Err("resting order with an unused client order id");
        }
        x.risk = Risk::decode(d, risk)?;
        // Open quantities follow from the resting orders.
        for o in x
            .book
            .levels(Side::Bid)
            .into_iter()
            .chain(x.book.levels(Side::Ask))
        {
            for r in o.1 {
                x.add_open(r.agent_id, r.side == Side::Bid, r.price, r.quantity);
            }
        }
        Ok(x)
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
        self.risk.requests += 1;
        match request {
            Request::NewOrder {
                cl_ord_id,
                side,
                price,
                quantity,
            } => {
                if let Err(reason) = self
                    .check_new(client, cl_ord_id, side, price, quantity)
                    .and_then(|()| self.check_risk(client, side, price, quantity, None))
                {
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
                let old = self.book.order(order_id).map(|o| (o.price, o.quantity));
                if let Err(reason) = self
                    .check_new(client, new_cl_ord_id, side, price, quantity)
                    .and_then(|()| self.check_risk(client, side, price, quantity, old))
                {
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
            Request::Kill { target } => self.kill(client, target, &mut out),
            Request::Resume { target } => {
                if self.risk.cfg.operator == Some(client) {
                    self.risk.client_mut(target).killed = false;
                    self.prune(target);
                    out.push((
                        client,
                        Report::KillState {
                            target,
                            killed: 0,
                            orders: 0,
                            quantity: 0,
                        },
                    ));
                } else {
                    out.push(not_permitted(client, target));
                }
            }
            // Between the client and its session: nothing to match.
            Request::Confirm { .. } => {}
        }
        out
    }

    /// Cancels every resting order of `target` (lowest exchange id first, one
    /// cancel report each to the target) and refuses its new orders until
    /// it is resumed.
    fn kill(&mut self, client: u32, target: u32, out: &mut Vec<(u32, Report)>) {
        if client != target && self.risk.cfg.operator != Some(client) {
            out.push(not_permitted(client, target));
            return;
        }
        let mut ids: Vec<u64> = self
            .by_order
            .iter()
            .filter(|(_, l)| l.client == target)
            .map(|(&id, _)| id)
            .collect();
        ids.sort_unstable();
        let mut quantity = 0;
        for &id in &ids {
            let Some(cl_ord_id) = self.by_order.get(&id).map(|l| l.cl_ord_id) else {
                continue;
            };
            let cancelled = self.remove_resting(id);
            quantity += cancelled;
            out.push((
                target,
                Report::CancelAck {
                    cl_ord_id,
                    cancelled,
                },
            ));
        }
        self.risk.client_mut(target).killed = true;
        out.push((
            client,
            Report::KillState {
                target,
                killed: 1,
                orders: ids.len() as u64,
                quantity,
            },
        ));
    }

    fn check_risk(
        &mut self,
        client: u32,
        side: u8,
        price: i64,
        quantity: u64,
        replaced: Option<(i64, u64)>,
    ) -> Result<(), RejectReason> {
        let mid2 = match (self.book.best_bid(), self.book.best_ask()) {
            (Some(b), Some(a)) => Some(i128::from(b) + i128::from(a)),
            _ => None,
        };
        self.risk.check(
            &Candidate {
                client,
                is_bid: side == SIDE_BID,
                price,
                quantity,
                replaced,
            },
            mid2,
        )
    }

    fn add_open(&mut self, client: u32, is_bid: bool, price: i64, quantity: u64) {
        let s = self.risk.client_mut(client);
        if is_bid {
            s.open_bid += quantity;
        } else {
            s.open_ask += quantity;
        }
        s.open_notional += (price as u128) * u128::from(quantity);
    }

    fn sub_open(&mut self, client: u32, is_bid: bool, price: i64, quantity: u64) {
        let s = self.risk.client_mut(client);
        if is_bid {
            s.open_bid -= quantity;
        } else {
            s.open_ask -= quantity;
        }
        s.open_notional -= (price as u128) * u128::from(quantity);
        self.prune(client);
    }

    /// Forgets a client whose record has become blank.
    fn prune(&mut self, client: u32) {
        if self
            .risk
            .clients
            .get(&client)
            .is_some_and(|c| *c == crate::risk::ClientRisk::default())
        {
            self.risk.clients.remove(&client);
        }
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
        self.used.entry(client).or_default().take(cl_ord_id)
    }

    /// Removes a resting order from the book and the maps; returns the
    /// quantity it still had.
    fn remove_resting(&mut self, order_id: u64) -> u64 {
        let left = self.book.order(order_id).map_or(0, |o| o.quantity);
        if let Some(o) = self.book.order(order_id) {
            self.md_levels.push((side_code(o.side), o.price));
            let (owner, is_bid, price) = (o.agent_id, o.side == Side::Bid, o.price);
            self.sub_open(owner, is_bid, price, left);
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
            self.risk.last_trade = t.price;
            let signed = t.quantity as i64;
            self.risk.client_mut(client).position +=
                if side == SIDE_BID { signed } else { -signed };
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
                self.risk.client_mut(maker.client).position += if maker.side == SIDE_BID {
                    signed
                } else {
                    -signed
                };
                self.sub_open(maker.client, maker.side == SIDE_BID, t.price, t.quantity);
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
        self.prune(client);
        if remaining > 0 {
            self.add_open(client, side == SIDE_BID, price, remaining);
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

impl Machine for Exchange {
    type Request = Request;
    type Report = Report;

    fn start(cfg: &GatewayConfig) -> Self {
        let mut x = Exchange::new();
        x.set_risk(cfg.risk);
        x
    }

    fn apply(&mut self, client: u32, request: Request) -> Vec<(u32, Report)> {
        Exchange::apply(self, client, request)
    }

    fn encode(&self, e: &mut Enc) {
        self.encode_state(e);
    }

    fn decode(d: &mut Dec, cfg: &GatewayConfig) -> DecResult<Self> {
        Exchange::decode_state(d, cfg.risk)
    }

    fn discard_side_outputs(&mut self) {
        let _ = self.take_market_data();
    }

    fn count_request(stats: &mut GatewayStats, request: &Request) {
        stats.count_request(request);
    }

    fn count_report(stats: &mut GatewayStats, report: &Report) {
        stats.count_report(report);
    }
}
