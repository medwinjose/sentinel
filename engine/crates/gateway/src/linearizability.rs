//! A check that what clients observed of the exchange could have come from one
//! exchange applying their requests one at a time, in an order that respects
//! real time (linearizability), against a sequential model of the exchange
//! written separately from `sentinel-core` and [`crate::exchange`].
//!
//! A history holds, per operation, the client, the request, the event at which
//! the client first sent it and the event at which its answer (`Ack`, `Reject`
//! or `CancelAck`) arrived, and per client every report it received, in order.
//! It is linearizable if some order of all operations puts an operation before
//! every operation invoked after its answer arrived, and applying them to the
//! model in that order gives each client exactly the reports it received, in
//! order. A client may not yet have received the last reports the model gives
//! it (delivery is a prefix), but every report it received must be explained.
//!
//! The search tries, at each point, every operation that no unplaced
//! operation's answer precedes (Wing and Gong), backtracks when the model's
//! reports disagree with what was received, and does not visit a state (placed
//! operations, model, positions in the report streams) twice.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};

use sentinel_core::order::MAX_ORDER_QUANTITY;

use crate::protocol::{RejectReason, Report, Request, SIDE_ASK, SIDE_BID};

/// One client operation: a request and the events that bound it. Events are
/// numbered in the order the simulation processed them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Operation {
    pub client: u32,
    pub request: Request,
    pub invoked: u64,
    pub answered: u64,
}

/// Operations of every client and the reports each client received.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    pub ops: Vec<Operation>,
    pub reports: BTreeMap<u32, Vec<Report>>,
}

/// Work done by a successful check.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckStats {
    /// Operations applied to the model, including those undone.
    pub applied: u64,
    /// Operations undone because a later one could not be placed.
    pub backtracks: u64,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
struct Resting {
    order_id: u64,
    client: u32,
    cl_ord_id: u64,
    quantity: u64,
}

/// The exchange as a sequential object: price-time priority, trades at the
/// resting order's price, one exchange order id per accepted order and one
/// match id per trade, both counting from 1; a request's reports are the
/// acknowledgement or rejection, then per trade the resting order's fill and
/// the incoming order's fill. A client may trade with itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    next_order_id: u64,
    next_match_id: u64,
    bids: BTreeMap<i64, VecDeque<Resting>>,
    asks: BTreeMap<i64, VecDeque<Resting>>,
    /// (client, client order id) → (side, price) of a resting order.
    live: HashMap<(u32, u64), (u8, i64)>,
    /// Every client order id ever used up.
    used: BTreeSet<(u32, u64)>,
    /// Per client: requests, reports, and reports it no longer needs.
    sessions: BTreeMap<u32, [u64; 3]>,
    /// Clients killed and not resumed (no operator is modelled: a client
    /// kills itself, and a resume is never permitted).
    killed: BTreeSet<u32>,
}

fn refused(client: u32, target: u32) -> (u32, Report) {
    (
        client,
        Report::Reject {
            cl_ord_id: u64::from(target),
            reason: RejectReason::NotPermitted,
        },
    )
}

impl Model {
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies one request; returns each report with its client, in order.
    pub fn apply(&mut self, client: u32, request: Request) -> Vec<(u32, Report)> {
        self.sessions.entry(client).or_default()[0] += 1;
        let out = self.answer(client, request);
        for (to, _) in &out {
            self.sessions.entry(*to).or_default()[1] += 1;
        }
        out
    }

    fn answer(&mut self, client: u32, request: Request) -> Vec<(u32, Report)> {
        let mut out = Vec::new();
        match request {
            Request::Confirm { through } => {
                let s = self.sessions.entry(client).or_default();
                s[2] = through.min(s[1]).max(s[2]);
                let (through, request) = (s[2], s[0]);
                out.push((client, Report::Confirmed { through, request }));
            }
            Request::NewOrder {
                cl_ord_id,
                side,
                price,
                quantity,
            } => match self.admit(client, cl_ord_id, side, price, quantity) {
                Err(reason) => out.push((client, Report::Reject { cl_ord_id, reason })),
                Ok(()) => self.enter(client, cl_ord_id, side, price, quantity, &mut out),
            },
            Request::Cancel { cl_ord_id } => match self.take(client, cl_ord_id) {
                Some((_, left)) => out.push((
                    client,
                    Report::CancelAck {
                        cl_ord_id,
                        cancelled: left,
                    },
                )),
                None => out.push((
                    client,
                    Report::Reject {
                        cl_ord_id,
                        reason: RejectReason::UnknownClientOrderId,
                    },
                )),
            },
            Request::Kill { target } => {
                if target != client {
                    out.push(refused(client, target));
                    return out;
                }
                let mut mine: Vec<(u64, u64)> = Vec::new();
                for queue in self.bids.values().chain(self.asks.values()) {
                    for r in queue.iter().filter(|r| r.client == target) {
                        mine.push((r.order_id, r.cl_ord_id));
                    }
                }
                mine.sort_unstable();
                let mut quantity = 0;
                for &(_, cl_ord_id) in &mine {
                    let left = self.take(target, cl_ord_id).map_or(0, |t| t.1);
                    quantity += left;
                    out.push((
                        target,
                        Report::CancelAck {
                            cl_ord_id,
                            cancelled: left,
                        },
                    ));
                }
                self.killed.insert(target);
                out.push((
                    client,
                    Report::KillState {
                        target,
                        killed: 1,
                        orders: mine.len() as u64,
                        quantity,
                    },
                ));
            }
            Request::Resume { target } => out.push(refused(client, target)),
            Request::Replace {
                cl_ord_id,
                new_cl_ord_id,
                price,
                quantity,
            } => {
                let Some(&(side, _)) = self.live.get(&(client, cl_ord_id)) else {
                    out.push((
                        client,
                        Report::Reject {
                            cl_ord_id,
                            reason: RejectReason::UnknownClientOrderId,
                        },
                    ));
                    return out;
                };
                if let Err(reason) = self.admit(client, new_cl_ord_id, side, price, quantity) {
                    out.push((
                        client,
                        Report::Reject {
                            cl_ord_id: new_cl_ord_id,
                            reason,
                        },
                    ));
                    return out;
                }
                let left = self.take(client, cl_ord_id).map_or(0, |t| t.1);
                out.push((
                    client,
                    Report::CancelAck {
                        cl_ord_id,
                        cancelled: left,
                    },
                ));
                self.enter(client, new_cl_ord_id, side, price, quantity, &mut out);
            }
        }
        out
    }

    fn admit(
        &mut self,
        client: u32,
        cl_ord_id: u64,
        side: u8,
        price: i64,
        quantity: u64,
    ) -> Result<(), RejectReason> {
        if side != SIDE_BID && side != SIDE_ASK {
            return Err(RejectReason::InvalidSide);
        }
        if price <= 0 {
            return Err(RejectReason::InvalidPrice);
        }
        if quantity == 0 || quantity > MAX_ORDER_QUANTITY {
            return Err(RejectReason::InvalidQuantity);
        }
        // An id is remembered while fewer than 1,024 larger ones are used;
        // below that nothing is known and everything is refused.
        let larger = match cl_ord_id.checked_add(1) {
            Some(next) => {
                let above = self.used.range((client, next)..=(client, u64::MAX));
                above.take(1_025).count()
            }
            None => 0,
        };
        let known = self.used.contains(&(client, cl_ord_id));
        if larger > 1_024 || (known && larger == 1_024) {
            return Err(RejectReason::OrderIdTooOld);
        }
        if known {
            return Err(RejectReason::DuplicateClientOrderId);
        }
        self.used.insert((client, cl_ord_id));
        if self.killed.contains(&client) {
            return Err(RejectReason::KillSwitchActive);
        }
        Ok(())
    }

    /// Removes a resting order; returns its side and remaining quantity.
    fn take(&mut self, client: u32, cl_ord_id: u64) -> Option<(u8, u64)> {
        let (side, price) = self.live.remove(&(client, cl_ord_id))?;
        let levels = if side == SIDE_BID {
            &mut self.bids
        } else {
            &mut self.asks
        };
        let queue = levels.get_mut(&price)?;
        let at = queue
            .iter()
            .position(|r| r.client == client && r.cl_ord_id == cl_ord_id)?;
        let r = queue.remove(at)?;
        if queue.is_empty() {
            levels.remove(&price);
        }
        Some((side, r.quantity))
    }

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
        let order_id = self.next_order_id;
        out.push((
            client,
            Report::Ack {
                cl_ord_id,
                order_id,
            },
        ));
        let buy = side == SIDE_BID;
        let mut remaining = quantity;
        while remaining > 0 {
            let opposite = if buy { &mut self.asks } else { &mut self.bids };
            let best = if buy {
                opposite.keys().next().copied()
            } else {
                opposite.keys().next_back().copied()
            };
            let Some(level) = best else { break };
            if (buy && level > price) || (!buy && level < price) {
                break;
            }
            let Some(queue) = opposite.get_mut(&level) else {
                break;
            };
            let Some(maker) = queue.front_mut() else {
                break;
            };
            let traded = remaining.min(maker.quantity);
            maker.quantity -= traded;
            remaining -= traded;
            self.next_match_id += 1;
            let made = *maker;
            out.push((
                made.client,
                Report::Fill {
                    cl_ord_id: made.cl_ord_id,
                    order_id: made.order_id,
                    side: if buy { SIDE_ASK } else { SIDE_BID },
                    price: level,
                    quantity: traded,
                    leaves: made.quantity,
                    liquidity: 0,
                    match_id: self.next_match_id,
                },
            ));
            out.push((
                client,
                Report::Fill {
                    cl_ord_id,
                    order_id,
                    side,
                    price: level,
                    quantity: traded,
                    leaves: remaining,
                    liquidity: 1,
                    match_id: self.next_match_id,
                },
            ));
            if made.quantity == 0 {
                queue.pop_front();
                if queue.is_empty() {
                    opposite.remove(&level);
                }
                self.live.remove(&(made.client, made.cl_ord_id));
            }
        }
        if remaining > 0 {
            let levels = if buy { &mut self.bids } else { &mut self.asks };
            levels.entry(price).or_default().push_back(Resting {
                order_id,
                client,
                cl_ord_id,
                quantity: remaining,
            });
            self.live.insert((client, cl_ord_id), (side, price));
        }
    }

    fn fingerprint<H: Hasher>(&self, h: &mut H) {
        self.next_order_id.hash(h);
        self.next_match_id.hash(h);
        self.bids.hash(h);
        self.asks.hash(h);
        self.killed.hash(h);
        self.sessions.hash(h);
        // `live` follows from the levels; `used` grows with the placed
        // operations, which the caller hashes.
    }
}

/// One point of the search: what is placed, the model after it, how far
/// each client's reports are explained, and the candidates still to try.
struct Frame {
    placed: Vec<bool>,
    model: Model,
    pos: BTreeMap<u32, usize>,
    candidates: Vec<usize>,
    next: usize,
}

/// Operations that may be placed next: unplaced, and invoked before the
/// earliest answer among the unplaced operations.
fn candidates(ops: &[Operation], order: &[usize], placed: &[bool]) -> Vec<usize> {
    let first_answer = ops
        .iter()
        .zip(placed)
        .filter(|(_, p)| !**p)
        .map(|(o, _)| o.answered)
        .min()
        .unwrap_or(u64::MAX);
    order
        .iter()
        .copied()
        .filter(|&i| !placed[i])
        .take_while(|&i| ops[i].invoked < first_answer)
        .collect()
}

fn state_key(placed: &[bool], model: &Model, pos: &BTreeMap<u32, usize>) -> u64 {
    let mut h = DefaultHasher::new();
    placed.hash(&mut h);
    model.fingerprint(&mut h);
    pos.hash(&mut h);
    h.finish()
}

/// Applies `op` to a copy of `model`; the copy and the new positions if its
/// reports match the next ones each client received.
fn try_place(
    model: &Model,
    pos: &BTreeMap<u32, usize>,
    op: &Operation,
    reports: &BTreeMap<u32, Vec<Report>>,
) -> Option<(Model, BTreeMap<u32, usize>)> {
    let mut m = model.clone();
    let mut p = pos.clone();
    for (client, report) in m.apply(op.client, op.request) {
        let at = p.entry(client).or_insert(0);
        let received = reports.get(&client).map_or(&[][..], Vec::as_slice);
        match received.get(*at) {
            Some(r) if *r == report => *at += 1,
            // Not yet delivered: allowed, but nothing after it can be.
            None => *at = usize::MAX,
            Some(_) => return None,
        }
    }
    Some((m, p))
}

/// Checks that `h` is linearizable; on failure, says how far the search got.
/// `limit` bounds the operations applied to the model.
pub fn check(h: &History, limit: u64) -> Result<CheckStats, String> {
    let ops = &h.ops;
    for o in ops {
        if o.answered <= o.invoked {
            return Err(format!("operation answered before it was invoked: {o:?}"));
        }
    }
    let mut order: Vec<usize> = (0..ops.len()).collect();
    order.sort_by_key(|&i| (ops[i].invoked, i));
    let placed = vec![false; ops.len()];
    let pos: BTreeMap<u32, usize> = BTreeMap::new();
    let first = candidates(ops, &order, &placed);
    let mut stack = vec![Frame {
        placed,
        model: Model::new(),
        pos,
        candidates: first,
        next: 0,
    }];
    let mut seen: HashSet<u64> = HashSet::new();
    let mut stats = CheckStats::default();
    let mut deepest = 0usize;
    while let Some(top) = stack.last_mut() {
        let depth = top.placed.iter().filter(|p| **p).count();
        deepest = deepest.max(depth);
        if depth == ops.len() {
            // A position of usize::MAX marks undelivered reports, which is
            // allowed; anything short of the stream's end is unexplained.
            for (client, received) in &h.reports {
                let at = top.pos.get(client).copied().unwrap_or(0);
                if at != usize::MAX && at < received.len() {
                    return Err(format!(
                        "client {client}: reports {at}.. of {} are explained by no operation",
                        received.len()
                    ));
                }
            }
            return Ok(stats);
        }
        if top.next >= top.candidates.len() {
            stack.pop();
            stats.backtracks += 1;
            continue;
        }
        let i = top.candidates[top.next];
        top.next += 1;
        stats.applied += 1;
        if stats.applied > limit {
            return Err(format!(
                "search limit of {limit} reached; deepest point {deepest} of {}",
                ops.len()
            ));
        }
        let Some((model, pos)) = try_place(&top.model, &top.pos, &ops[i], &h.reports) else {
            continue;
        };
        let mut placed = top.placed.clone();
        placed[i] = true;
        if !seen.insert(state_key(&placed, &model, &pos)) {
            continue;
        }
        let next = candidates(ops, &order, &placed);
        stack.push(Frame {
            placed,
            model,
            pos,
            candidates: next,
            next: 0,
        });
    }
    Err(format!(
        "not linearizable: no order places more than {deepest} of {} operations",
        ops.len()
    ))
}
