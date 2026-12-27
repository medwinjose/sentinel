//! Trust weights for displayed depth.
//!
//! Depth is worth reading only if it stays. The weight of a resting order is
//! the chance that it is not cancelled over a horizon T, relative to ordinary
//! orders:
//!
//! ```text
//! w = exp(−(h − H)⁺ · T)
//! ```
//!
//! h is the cancel rate per second of orders like it and H the usual one.
//!
//! [`AnonymousTrust`] computes it from what an anonymous order-level feed
//! shows and nothing else: its input type, [`FeedMessage`], has no owner, and
//! the references in it are numbered by arrival ([`OrderFeed`]), because the
//! simulator's own order ids carry the owner. [`OwnerTrust`] scores owners
//! instead, which a trader cannot do; it is an upper bound to compare with.
//!
//! [`DepthTrust`] runs the scores beside each other in one simulation, gives
//! the market maker the order imbalance weighted by one of them, and can
//! record what each score said about every order.

use crate::action::IMBALANCE_TICKS;
use crate::sim::{Fill, MM_ID};
use sentinel_core::order::{AgentId, Order, Side};
use std::collections::{BTreeMap, HashMap};

/// An order's number in the anonymous feed, by arrival.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference(pub u64);

/// What an anonymous order-level feed shows. Times are the receiver's, in
/// whole microseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedMessage {
    Add {
        reference: Reference,
        side: Side,
        price: i64,
        quantity: u64,
    },
    Execute {
        reference: Reference,
        quantity: u64,
    },
    Delete {
        reference: Reference,
    },
}

/// Turns the exchange's orders into feed messages, replacing each order id
/// by the order's number of arrival in the book.
#[derive(Default)]
pub struct OrderFeed {
    next: u64,
    references: HashMap<u64, Reference>,
}

impl OrderFeed {
    /// `quantity` is what rests of the order.
    pub fn add(&mut self, order: &Order, quantity: u64) -> FeedMessage {
        let reference = Reference(self.next);
        self.next += 1;
        self.references.insert(order.id, reference);
        FeedMessage::Add {
            reference,
            side: order.side,
            price: order.price,
            quantity,
        }
    }

    /// None for an order that does not rest.
    pub fn execute(&mut self, order_id: u64, quantity: u64, done: bool) -> Option<FeedMessage> {
        let reference = *self.references.get(&order_id)?;
        if done {
            self.references.remove(&order_id);
        }
        Some(FeedMessage::Execute {
            reference,
            quantity,
        })
    }

    pub fn delete(&mut self, order_id: u64) -> Option<FeedMessage> {
        let reference = self.references.remove(&order_id)?;
        Some(FeedMessage::Delete { reference })
    }
}

/// Settings of the anonymous score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnonymousSetup {
    /// T, in seconds.
    pub horizon: f64,
    /// k: order-seconds at the usual rate added to every cell.
    pub prior_seconds: f64,
    /// τ: time constant with which counts fade, in seconds.
    pub memory_seconds: f64,
    /// Whether an order's quantity is one of the things that make orders alike.
    pub by_quantity: bool,
}

/// k and τ in seconds, chosen on pilot seeds 920 to 939 as the pair with the
/// largest gap between the mean weights of honest and spoofing depth.
pub const PRIOR_SECONDS: f64 = 5.0;
pub const MEMORY_SECONDS: f64 = 300.0;

pub(crate) const QUANTITY_CELLS: usize = 8;
pub(crate) const DISTANCE_CELLS: usize = 6;
pub(crate) const AGE_CELLS: usize = 4;
pub(crate) const CELLS: usize = QUANTITY_CELLS * DISTANCE_CELLS * AGE_CELLS;

/// Upper ends of the first age groups, in microseconds.
pub(crate) const AGE_ENDS: [u64; AGE_CELLS - 1] = [500_000, 2_000_000, 8_000_000];

/// Weights are multiples of 1 / 2²⁰, so that the last bit of `exp`, which
/// differs between platforms, does not reach them.
const WEIGHT_STEPS: f64 = 1_048_576.0;

pub(crate) fn rounded(w: f64) -> f64 {
    (w.clamp(0.0, 1.0) * WEIGHT_STEPS).round() / WEIGHT_STEPS
}

/// Groups by powers of 4: 1–3, 4–15, 16–63, …
pub(crate) fn quantity_cell(quantity: u64) -> usize {
    ((quantity.max(1).ilog2() / 2) as usize).min(QUANTITY_CELLS - 1)
}

/// Ticks behind the best price: 0 (or better), 1, 2, 3–4, 5–8, more.
pub(crate) fn distance_cell(ticks: i64) -> usize {
    match ticks {
        i64::MIN..=0 => 0,
        1 => 1,
        2 => 2,
        3..=4 => 3,
        5..=8 => 4,
        _ => 5,
    }
}

fn side_index(side: Side) -> usize {
    match side {
        Side::Bid => 0,
        Side::Ask => 1,
    }
}

pub(crate) fn age_cell(age_us: u64) -> usize {
    AGE_ENDS.iter().filter(|&&end| age_us >= end).count()
}

#[derive(Clone, Copy, Debug)]
struct Resting {
    side: Side,
    price: i64,
    quantity: u64,
    placed_us: u64,
    /// Ticks behind the best price of its side when it was placed.
    distance: i64,
    /// Its group by quantity and distance, without the age.
    group: usize,
}

/// Cancels and order-seconds of one cell, both fading.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Cell {
    pub(crate) cancels: f64,
    pub(crate) seconds: f64,
}

impl Cell {
    /// The weight of an order in this cell, `usual` being H.
    pub(crate) fn weight(&self, usual: f64, setup: &AnonymousSetup) -> f64 {
        let k = setup.prior_seconds;
        let rate = (self.cancels + k * usual) / (self.seconds + k);
        rounded((-(rate - usual).max(0.0) * setup.horizon).exp())
    }
}

/// H: the median cancel rate of the cells, each counted by its order-seconds.
/// None until `least` order-seconds have been seen.
pub(crate) fn median_rate(cells: &[Cell], least: f64) -> Option<f64> {
    let mut rates: Vec<(f64, f64)> = cells
        .iter()
        .filter(|c| c.seconds > 0.0)
        .map(|c| (c.cancels / c.seconds, c.seconds))
        .collect();
    let total: f64 = rates.iter().map(|(_, s)| s).sum();
    if rates.is_empty() || total < least {
        return None;
    }
    rates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1)));
    let mut seen = 0.0;
    for (rate, seconds) in &rates {
        seen += seconds;
        if seen >= total / 2.0 {
            return Some(*rate);
        }
    }
    rates.last().map(|(rate, _)| *rate)
}

/// The anonymous score. It sees feed messages and nothing else.
pub struct AnonymousTrust {
    setup: AnonymousSetup,
    resting: BTreeMap<Reference, Resting>,
    /// Number of resting orders at each price, bids and asks.
    prices: [BTreeMap<i64, usize>; 2],
    pub(crate) cells: [Cell; CELLS],
    now_us: u64,
    /// H and whether enough has been seen to score at all; set by `advance`.
    usual_rate: Option<f64>,
}

impl AnonymousTrust {
    pub fn new(setup: AnonymousSetup) -> Self {
        Self {
            setup,
            resting: BTreeMap::new(),
            prices: Default::default(),
            cells: [Cell::default(); CELLS],
            now_us: 0,
            usual_rate: None,
        }
    }

    /// Takes one message received at `now_us`. The reader does not pass on
    /// messages about its own orders.
    pub fn on_message(&mut self, message: FeedMessage, now_us: u64) {
        self.accrue(now_us);
        match message {
            FeedMessage::Add {
                reference,
                side,
                price,
                quantity,
            } => {
                let distance = match (side, self.best(side)) {
                    (_, None) => 0,
                    (Side::Bid, Some(best)) => best.saturating_sub(price),
                    (Side::Ask, Some(best)) => price.saturating_sub(best),
                };
                let q = if self.setup.by_quantity {
                    quantity_cell(quantity)
                } else {
                    0
                };
                *self.prices[side_index(side)].entry(price).or_default() += 1;
                self.resting.insert(
                    reference,
                    Resting {
                        side,
                        price,
                        quantity,
                        placed_us: now_us,
                        distance,
                        group: (q * DISTANCE_CELLS + distance_cell(distance)) * AGE_CELLS,
                    },
                );
            }
            FeedMessage::Execute {
                reference,
                quantity,
            } => {
                let done = match self.resting.get_mut(&reference) {
                    Some(o) => {
                        o.quantity = o.quantity.saturating_sub(quantity);
                        o.quantity == 0
                    }
                    None => false,
                };
                if done {
                    self.remove(reference);
                }
            }
            FeedMessage::Delete { reference } => {
                if let Some(o) = self.remove(reference) {
                    let age = now_us.saturating_sub(o.placed_us);
                    // Deleted in the instant it was added: never displayed.
                    if age > 0 {
                        self.cells[o.group + age_cell(age)].cancels += 1.0;
                    }
                }
            }
        }
    }

    fn remove(&mut self, reference: Reference) -> Option<Resting> {
        let o = self.resting.remove(&reference)?;
        let prices = &mut self.prices[side_index(o.side)];
        if let Some(n) = prices.get_mut(&o.price) {
            *n -= 1;
            if *n == 0 {
                prices.remove(&o.price);
            }
        }
        Some(o)
    }

    /// The best price among the orders it knows of.
    pub fn best(&self, side: Side) -> Option<i64> {
        let prices = &self.prices[side_index(side)];
        match side {
            Side::Bid => prices.last_key_value(),
            Side::Ask => prices.first_key_value(),
        }
        .map(|(&price, _)| price)
    }

    /// Adds the time since the last call to the cells of the resting orders,
    /// split where an order grows from one age group into the next.
    fn accrue(&mut self, now_us: u64) {
        let from = self.now_us;
        if now_us <= from {
            return;
        }
        let elapsed = (now_us - from) as f64 / 1e6;
        let keep = (1.0 - elapsed / self.setup.memory_seconds).max(0.0);
        for c in &mut self.cells {
            c.cancels *= keep;
            c.seconds *= keep;
        }
        for o in self.resting.values() {
            let end = now_us - o.placed_us;
            let mut at = from.max(o.placed_us) - o.placed_us;
            while at < end {
                let a = age_cell(at);
                let until = AGE_ENDS.get(a).map_or(end, |&e| e.min(end));
                self.cells[o.group + a].seconds += (until - at) as f64 / 1e6;
                at = until;
            }
        }
        self.now_us = now_us;
    }

    /// Brings the score up to `now_us`; call before reading weights.
    pub fn advance(&mut self, now_us: u64) {
        self.accrue(now_us);
        self.usual_rate = self.median_rate();
    }

    fn median_rate(&self) -> Option<f64> {
        median_rate(&self.cells, self.setup.prior_seconds)
    }

    /// The weight of a resting order, 1 for one it does not know.
    pub fn weight(&self, reference: Reference) -> f64 {
        let (Some(usual), Some(o)) = (self.usual_rate, self.resting.get(&reference)) else {
            return 1.0;
        };
        let cell = self.cells[o.group + age_cell(self.now_us.saturating_sub(o.placed_us))];
        cell.weight(usual, &self.setup)
    }

    /// The orders within `ticks` of the best price of their side.
    fn near(&self, ticks: i64) -> impl Iterator<Item = (Reference, &Resting)> {
        let (bid, ask) = (self.best(Side::Bid), self.best(Side::Ask));
        self.resting
            .iter()
            .filter(move |(_, o)| match o.side {
                Side::Bid => bid.is_some_and(|b| o.price >= b.saturating_sub(ticks)),
                Side::Ask => ask.is_some_and(|a| o.price <= a.saturating_add(ticks)),
            })
            .map(|(r, o)| (*r, o))
    }

    /// The order imbalance (B − A) / (B + A) within `ticks` of the best
    /// prices, each order's quantity counted at its weight. None when nothing
    /// is left to count.
    pub fn imbalance(&self, ticks: i64, weight: impl Fn(Reference) -> f64) -> Option<f64> {
        let (mut b, mut a) = (0.0, 0.0);
        for (reference, o) in self.near(ticks) {
            let q = weight(reference) * o.quantity as f64;
            match o.side {
                Side::Bid => b += q,
                Side::Ask => a += q,
            }
        }
        (a + b > 0.0).then_some((b - a) / (b + a))
    }
}

/// Lots at the usual share added to every owner's record.
const OWNER_PRIOR_LOTS: f64 = 100.0;

/// The score with owner ids: the share of an owner's ended orders, by
/// quantity, that traded, relative to the median owner. Unlike
/// [`crate::trust_scorer::TrustScorer`] it leaves out how much a
/// counterparty's trades cost and how often it crosses the spread: those say
/// how dangerous it is to trade with, not whether its displayed depth is meant.
#[derive(Default)]
pub struct OwnerTrust {
    /// Quantity traded and quantity of ended orders, in lots.
    owners: BTreeMap<AgentId, (f64, f64)>,
    usual_share: Option<f64>,
}

impl OwnerTrust {
    /// The number of owners it knows.
    pub fn len(&self) -> usize {
        self.owners.len()
    }

    pub fn is_empty(&self) -> bool {
        self.owners.is_empty()
    }

    pub fn traded(&mut self, owner: AgentId, quantity: u64) {
        self.owners.entry(owner).or_default().0 += quantity as f64;
    }

    /// An order of `quantity` lots was filled or cancelled.
    pub fn ended(&mut self, owner: AgentId, quantity: u64) {
        self.owners.entry(owner).or_default().1 += quantity as f64;
    }

    pub fn advance(&mut self) {
        let mut shares: Vec<f64> = self
            .owners
            .values()
            .filter(|(_, ended)| *ended > 0.0)
            .map(|(traded, ended)| (traded / ended).min(1.0))
            .collect();
        shares.sort_by(f64::total_cmp);
        let n = shares.len();
        self.usual_share = (n > 0).then(|| (shares[(n - 1) / 2] + shares[n / 2]) / 2.0);
    }

    pub fn weight(&self, owner: AgentId) -> f64 {
        let (Some(usual), Some((traded, ended))) = (self.usual_share, self.owners.get(&owner))
        else {
            return 1.0;
        };
        if usual <= 0.0 {
            return 1.0;
        }
        let share = (traded + OWNER_PRIOR_LOTS * usual) / (ended + OWNER_PRIOR_LOTS);
        rounded(share / usual)
    }
}

/// Which score weights the depth the market maker reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DepthWeights {
    /// Every order counts in full.
    None,
    Anonymous,
    /// The anonymous score without the orders' quantities.
    AnonymousNoQuantity,
    /// The upper bound, from owner ids.
    Owner,
}

/// Number of scores computed beside each other: anonymous, anonymous without
/// quantity, owner.
pub const SCORES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DepthTrustSetup {
    pub weights: DepthWeights,
    /// T, in seconds.
    pub horizon: f64,
    /// k and τ of the anonymous scores, in seconds.
    pub prior_seconds: f64,
    pub memory_seconds: f64,
    /// Whether to keep an [`OrderTrace`] of every order.
    pub record: bool,
}

/// What the scores said about one order while it was displayed near the best
/// price, sampled at the market maker's refreshes. Quantities in lots; the
/// scores in the order of [`SCORES`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OrderTrace {
    pub owner: AgentId,
    /// What rested of it when it was placed.
    pub quantity: u64,
    pub placed_us: u64,
    /// Ticks behind the best price of its side when it was placed.
    pub distance: i64,
    pub samples: u64,
    pub first_us: u64,
    pub first_weight: [f64; SCORES],
    pub weight_sum: [f64; SCORES],
    /// Its quantity summed over the samples, in full and at its weight.
    pub quantity_sum: f64,
    pub weighted_quantity_sum: [f64; SCORES],
}

/// Runs the scores beside a simulation. It knows the owners, for the owner
/// score and the traces; the anonymous scores only ever get feed messages.
pub struct DepthTrust {
    setup: DepthTrustSetup,
    feed: OrderFeed,
    anonymous: AnonymousTrust,
    no_quantity: AnonymousTrust,
    owner: OwnerTrust,
    /// Owner and quantity of every order resting in the book, by order id.
    placed: HashMap<u64, (AgentId, u64)>,
    owner_of: HashMap<Reference, AgentId>,
    traces: BTreeMap<Reference, OrderTrace>,
}

impl DepthTrust {
    pub fn new(setup: DepthTrustSetup) -> Self {
        let score = |by_quantity| {
            AnonymousTrust::new(AnonymousSetup {
                horizon: setup.horizon,
                prior_seconds: setup.prior_seconds,
                memory_seconds: setup.memory_seconds,
                by_quantity,
            })
        };
        Self {
            setup,
            feed: OrderFeed::default(),
            anonymous: score(true),
            no_quantity: score(false),
            owner: OwnerTrust::default(),
            placed: HashMap::new(),
            owner_of: HashMap::new(),
            traces: BTreeMap::new(),
        }
    }

    /// The score without quantities is kept only when something reads it.
    fn keeps_no_quantity(&self) -> bool {
        self.setup.record || self.setup.weights == DepthWeights::AnonymousNoQuantity
    }

    fn send(&mut self, message: FeedMessage, owner: AgentId, now_us: u64) {
        // The reader is the market maker: it leaves out its own orders.
        if owner != MM_ID {
            self.anonymous.on_message(message, now_us);
            if self.keeps_no_quantity() {
                self.no_quantity.on_message(message, now_us);
            }
        }
    }

    /// An order resting in the book before the run starts.
    pub fn resting(&mut self, order: &Order, now_us: u64) {
        self.placed(order, &[], order.quantity, now_us);
    }

    /// The exchange applied `order`; `fills` as [`Fill`] gives them, `rests`
    /// what is left of it in the book.
    pub fn placed(&mut self, order: &Order, fills: &[Fill], rests: u64, now_us: u64) {
        for f in fills {
            self.owner.traded(f.agent_id, f.quantity);
            if !f.maker {
                continue;
            }
            if let Some(m) = self.feed.execute(f.order_id, f.quantity, f.order_done) {
                self.send(m, f.agent_id, now_us);
            }
            if f.order_done {
                self.end(f.order_id);
            }
        }
        if rests == 0 {
            self.owner.ended(order.agent_id, order.quantity);
            return;
        }
        self.placed
            .insert(order.id, (order.agent_id, order.quantity));
        let m = self.feed.add(order, rests);
        if let FeedMessage::Add { reference, .. } = m {
            self.owner_of.insert(reference, order.agent_id);
        }
        self.send(m, order.agent_id, now_us);
    }

    pub fn cancelled(&mut self, order_id: u64, now_us: u64) {
        let owner = self.end(order_id);
        if let (Some(m), Some(owner)) = (self.feed.delete(order_id), owner) {
            self.send(m, owner, now_us);
        }
    }

    fn end(&mut self, order_id: u64) -> Option<AgentId> {
        let (owner, quantity) = self.placed.remove(&order_id)?;
        self.owner.ended(owner, quantity);
        Some(owner)
    }

    fn owner_weight(&self, reference: Reference) -> f64 {
        self.owner_of
            .get(&reference)
            .map_or(1.0, |&o| self.owner.weight(o))
    }

    /// Whether the market maker's depth is weighted by one of the scores.
    pub fn weights_depth(&self) -> bool {
        self.setup.weights != DepthWeights::None
    }

    /// The mean weight, by the score in use, of the orders of `owner` at rest.
    /// None when it has none.
    pub fn mean_weight(&self, owner: AgentId) -> Option<f64> {
        let (mut sum, mut n) = (0.0, 0u64);
        for &r in self.anonymous.resting.keys() {
            if self.owner_of.get(&r) == Some(&owner) {
                sum += match self.setup.weights {
                    DepthWeights::None => 1.0,
                    DepthWeights::Anonymous => self.anonymous.weight(r),
                    DepthWeights::AnonymousNoQuantity => self.no_quantity.weight(r),
                    DepthWeights::Owner => self.owner.weight(owner),
                };
                n += 1;
            }
        }
        (n > 0).then_some(sum / n as f64)
    }

    /// The imbalance the market maker reads at its refresh at `now_us`.
    pub fn imbalance(&mut self, now_us: u64) -> Option<f64> {
        self.anonymous.advance(now_us);
        if self.keeps_no_quantity() {
            self.no_quantity.advance(now_us);
        }
        self.owner.advance();
        if self.setup.record {
            self.sample(now_us);
        }
        let book = &self.anonymous;
        match self.setup.weights {
            DepthWeights::None => book.imbalance(IMBALANCE_TICKS, |_| 1.0),
            DepthWeights::Anonymous => {
                book.imbalance(IMBALANCE_TICKS, |r| self.anonymous.weight(r))
            }
            DepthWeights::AnonymousNoQuantity => {
                book.imbalance(IMBALANCE_TICKS, |r| self.no_quantity.weight(r))
            }
            DepthWeights::Owner => book.imbalance(IMBALANCE_TICKS, |r| self.owner_weight(r)),
        }
    }

    fn sample(&mut self, now_us: u64) {
        for (r, o) in self.anonymous.near(IMBALANCE_TICKS) {
            let w = [
                self.anonymous.weight(r),
                self.no_quantity.weight(r),
                self.owner_weight(r),
            ];
            let t = self.traces.entry(r).or_insert(OrderTrace {
                owner: self.owner_of.get(&r).copied().unwrap_or(AgentId::MAX),
                quantity: o.quantity,
                placed_us: o.placed_us,
                distance: o.distance,
                samples: 0,
                first_us: now_us,
                first_weight: w,
                weight_sum: [0.0; SCORES],
                quantity_sum: 0.0,
                weighted_quantity_sum: [0.0; SCORES],
            });
            t.samples += 1;
            t.quantity_sum += o.quantity as f64;
            for (i, w) in w.into_iter().enumerate() {
                t.weight_sum[i] += w;
                t.weighted_quantity_sum[i] += w * o.quantity as f64;
            }
        }
    }

    /// The traces, in the order the orders were placed.
    pub fn into_traces(self) -> Vec<OrderTrace> {
        self.traces.into_values().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentinel_core::order::order_id;

    const S: u64 = 1_000_000;

    fn score(prior_seconds: f64, memory_seconds: f64, by_quantity: bool) -> AnonymousTrust {
        AnonymousTrust::new(AnonymousSetup {
            horizon: 5.0,
            prior_seconds,
            memory_seconds,
            by_quantity,
        })
    }

    fn add(n: u64, side: Side, price: i64, quantity: u64) -> FeedMessage {
        FeedMessage::Add {
            reference: Reference(n),
            side,
            price,
            quantity,
        }
    }

    fn delete(n: u64) -> FeedMessage {
        FeedMessage::Delete {
            reference: Reference(n),
        }
    }

    fn order(agent: AgentId, seq: u64, side: Side, price: i64, quantity: u64) -> Order {
        Order {
            id: order_id(agent, seq),
            agent_id: agent,
            side,
            price,
            quantity,
            timestamp: 0,
        }
    }

    /// Memory so long that fading does not matter.
    const FOREVER: f64 = 1e15;

    #[test]
    fn groups_split_where_they_say() {
        let q: Vec<usize> = [1, 3, 4, 15, 16, 63, 64, 255, 256, 1023, u64::MAX]
            .map(quantity_cell)
            .to_vec();
        assert_eq!(q, [0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 7]);
        let d: Vec<usize> = [-3, 0, 1, 2, 3, 4, 5, 8, 9, i64::MAX]
            .map(distance_cell)
            .to_vec();
        assert_eq!(d, [0, 0, 1, 2, 3, 3, 4, 4, 5, 5]);
        let a: Vec<usize> = [0, 499_999, 500_000, 1_999_999, 2_000_000, 8_000_000]
            .map(age_cell)
            .to_vec();
        assert_eq!(a, [0, 0, 1, 1, 2, 3]);
    }

    /// Honest orders of 20 lots rest 10 s and are cancelled; large orders are
    /// cancelled after 0.25 s. By hand, for the large cell at age 0: 4 cancels
    /// in 1 order-second.
    fn trained(by_quantity: bool) -> AnonymousTrust {
        let mut t = score(5.0, FOREVER, by_quantity);
        for i in 0..4 {
            t.on_message(add(2 * i, Side::Bid, 100, 20), i * 10 * S);
            t.on_message(add(2 * i + 1, Side::Ask, 105, 500), i * 10 * S);
            t.on_message(delete(2 * i + 1), i * 10 * S + S / 4);
            t.on_message(delete(2 * i), (i + 1) * 10 * S);
        }
        t
    }

    #[test]
    fn orders_like_cancelled_ones_lose_weight_and_others_keep_it() {
        let mut t = trained(true);
        t.on_message(add(100, Side::Ask, 105, 600), 40 * S);
        t.on_message(add(101, Side::Bid, 100, 30), 40 * S);
        t.advance(40 * S);
        // Small orders: 2 of each 10 s are spent past the age of 8 s, where
        // all four are cancelled; 6 s at ages 2 to 8, without a cancel. Cells
        // by rate: 0 (2 s), 0 (6 s), 0 (24 s) … the median by seconds is 0.
        assert_eq!(t.usual_rate, Some(0.0));
        // (4 + 5 · 0) / (1 + 5) per second over 5 s.
        let expected = (-4.0f64 / 6.0 * 5.0).exp();
        assert!((t.weight(Reference(100)) - expected).abs() < 1e-6);
        assert_eq!(t.weight(Reference(101)), 1.0);
        // An order it never saw.
        assert_eq!(t.weight(Reference(999)), 1.0);
    }

    #[test]
    fn without_the_quantity_large_and_small_orders_are_alike() {
        let mut t = trained(false);
        t.on_message(add(100, Side::Ask, 105, 600), 40 * S);
        t.on_message(add(101, Side::Bid, 100, 30), 40 * S);
        t.advance(40 * S);
        let w = t.weight(Reference(100));
        assert!(w < 1.0);
        assert_eq!(w, t.weight(Reference(101)));
    }

    /// The same order regains its weight once it has outlived the age at
    /// which orders like it are cancelled.
    #[test]
    fn weight_follows_the_age_of_an_order() {
        let mut t = trained(true);
        t.on_message(add(100, Side::Ask, 105, 600), 40 * S);
        t.advance(40 * S);
        assert!(t.weight(Reference(100)) < 0.1);
        t.advance(43 * S);
        assert_eq!(t.weight(Reference(100)), 1.0);
    }

    #[test]
    fn a_fill_is_not_a_cancel() {
        let mut filled = score(1.0, FOREVER, true);
        filled.on_message(add(0, Side::Bid, 100, 20), 0);
        filled.on_message(
            FeedMessage::Execute {
                reference: Reference(0),
                quantity: 5,
            },
            S,
        );
        assert_eq!(filled.resting[&Reference(0)].quantity, 15);
        filled.on_message(
            FeedMessage::Execute {
                reference: Reference(0),
                quantity: 15,
            },
            2 * S,
        );
        assert!(filled.resting.is_empty());
        assert_eq!(filled.cells.iter().map(|c| c.cancels).sum::<f64>(), 0.0);
        let seconds: f64 = filled.cells.iter().map(|c| c.seconds).sum();
        assert!((seconds - 2.0).abs() < 1e-9, "{seconds}");
    }

    /// 0.5 s, 1.5 s, 6 s and 2 s of a 10 s life fall in the four age groups.
    #[test]
    fn time_at_rest_is_split_by_age() {
        for steps in [1, 7, 100] {
            let mut t = score(1.0, FOREVER, true);
            t.on_message(add(0, Side::Bid, 100, 20), S);
            for i in 1..=steps {
                t.advance(S + 10 * S * i / steps);
            }
            let g = t.resting[&Reference(0)].group;
            let got: Vec<f64> = (0..AGE_CELLS).map(|a| t.cells[g + a].seconds).collect();
            for (x, y) in got.iter().zip([0.5, 1.5, 6.0, 2.0]) {
                assert!((x - y).abs() < 1e-9, "{steps} steps: {got:?}");
            }
        }
    }

    #[test]
    fn an_order_deleted_at_once_was_never_displayed() {
        let mut t = score(1.0, FOREVER, true);
        t.on_message(add(0, Side::Bid, 100, 20), S);
        t.on_message(delete(0), S);
        t.advance(2 * S);
        assert!(t.cells.iter().all(|c| c.cancels == 0.0 && c.seconds == 0.0));
    }

    /// After 100 s with a memory of 300 s in one step, 2/3 of a count is left.
    #[test]
    fn counts_fade() {
        let mut t = score(1.0, 300.0, true);
        t.on_message(add(0, Side::Bid, 100, 20), 0);
        t.on_message(delete(0), S);
        t.advance(101 * S);
        let left: f64 = t.cells.iter().map(|c| c.cancels).sum();
        assert!((left - 2.0 / 3.0).abs() < 1e-12, "{left}");
    }

    #[test]
    fn nothing_is_scored_before_enough_is_seen() {
        let mut t = score(5.0, FOREVER, true);
        t.on_message(add(0, Side::Bid, 100, 20), 0);
        t.advance(4 * S);
        assert_eq!(t.usual_rate, None);
        t.advance(6 * S);
        assert_eq!(t.usual_rate, Some(0.0));
    }

    /// The distance counts from the best price before the order, on its side.
    #[test]
    fn distance_is_measured_behind_the_best_price() {
        let mut t = score(5.0, FOREVER, true);
        for (n, side, price) in [
            (0, Side::Bid, 100),
            (1, Side::Bid, 97),
            (2, Side::Bid, 101),
            (3, Side::Ask, 105),
            (4, Side::Ask, 107),
        ] {
            t.on_message(add(n, side, price, 1), 0);
        }
        let d: Vec<i64> = t.resting.values().map(|o| o.distance).collect();
        assert_eq!(d, [0, 3, -1, 0, 2]);
    }

    /// Bids 10 × 1 and 40 × 0.25, asks 10 × 1 and 20 × 0.5, one bid too far.
    #[test]
    fn imbalance_counts_both_sides_at_their_weights() {
        let mut t = score(5.0, FOREVER, true);
        for (n, side, price, q) in [
            (0, Side::Bid, 100, 10),
            (1, Side::Bid, 95, 40),
            (2, Side::Bid, 94, 1_000),
            (3, Side::Ask, 103, 10),
            (4, Side::Ask, 108, 20),
        ] {
            t.on_message(add(n, side, price, q), 0);
        }
        let full = t.imbalance(5, |_| 1.0);
        assert_eq!(full, Some((50.0 - 30.0) / 80.0));
        let w = |r: Reference| [1.0, 0.25, 1.0, 1.0, 0.5][r.0 as usize];
        assert_eq!(t.imbalance(5, w), Some(0.0));
        let asks = |r: Reference| if r.0 >= 3 { 0.0 } else { 1.0 };
        assert_eq!(t.imbalance(5, asks), Some(1.0));
        assert_eq!(t.imbalance(5, |_| 0.0), None);
    }

    /// References are numbers of arrival: nothing of the order id, whose high
    /// bits are the owner, is left in them.
    #[test]
    fn the_feed_hides_the_owner() {
        let mut f = OrderFeed::default();
        for (i, agent) in [7, 3, 900].into_iter().enumerate() {
            let m = f.add(&order(agent, 5, Side::Bid, 10, 4), 4);
            assert_eq!(m, add(i as u64, Side::Bid, 10, 4));
        }
        let e = f.execute(order_id(3, 5), 4, true);
        assert!(matches!(
            e,
            Some(FeedMessage::Execute {
                reference: Reference(1),
                quantity: 4
            })
        ));
        assert_eq!(f.delete(order_id(3, 5)), None);
        assert_eq!(f.delete(order_id(900, 5)), Some(delete(2)));
    }

    /// Shares 0.8, 0.5 and 0.01 of 1,000 lots each; the median is 0.5.
    #[test]
    fn owners_are_scored_by_the_share_of_their_orders_that_trades() {
        let mut o = OwnerTrust::default();
        assert_eq!(o.weight(1), 1.0);
        for (owner, traded) in [(1, 500), (2, 800), (3, 10)] {
            o.ended(owner, 1_000);
            o.traded(owner, traded);
        }
        o.advance();
        assert_eq!(o.weight(1), 1.0);
        assert_eq!(o.weight(2), 1.0);
        let expected = (10.0 + 50.0) / 1_100.0 / 0.5;
        assert!((o.weight(3) - expected).abs() < 1e-6);
        assert_eq!(o.weight(4), 1.0);
    }

    /// Rates 0.1, 1 and 2 over 10, 1 and 1 order-seconds: the middle second
    /// lies in the first cell, although the middle cell is the second.
    #[test]
    fn the_usual_rate_counts_cells_by_their_time() {
        let mut t = score(5.0, FOREVER, true);
        for (i, (cancels, seconds)) in [(1.0, 10.0), (1.0, 1.0), (2.0, 1.0)].iter().enumerate() {
            t.cells[i] = Cell {
                cancels: *cancels,
                seconds: *seconds,
            };
        }
        assert_eq!(t.median_rate(), Some(0.1));
    }

    /// Owner 2 buys owner 1's 6 lots with an order of 8 and later cancels the
    /// 2 left: both traded 6; ended orders are 6 and 8 lots.
    #[test]
    fn both_owners_of_a_trade_are_credited() {
        let mut d = DepthTrust::new(DepthTrustSetup {
            weights: DepthWeights::Owner,
            horizon: 5.0,
            prior_seconds: 5.0,
            memory_seconds: FOREVER,
            record: false,
        });
        let mut x = crate::sim::Exchange::new();
        let (ask, bid) = (order(1, 1, Side::Ask, 50, 6), order(2, 1, Side::Bid, 50, 8));
        for o in [ask, bid] {
            let fills = x.place(o).unwrap();
            let rests = x.book().order(o.id).map_or(0, |r| r.quantity);
            d.placed(&o, &fills, rests, 0);
        }
        assert_eq!(d.owner.owners[&1], (6.0, 6.0));
        assert_eq!(d.owner.owners[&2], (6.0, 0.0));
        d.cancelled(bid.id, S);
        assert_eq!(d.owner.owners[&2], (6.0, 8.0));
    }
}
