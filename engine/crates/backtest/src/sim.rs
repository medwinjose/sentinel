//! The simulated exchange around one strategy: own orders against the replayed level book.
//!
//! Own orders never change the replayed data (no market impact). Fill rules:
//! 1. a resting order joins the back of its level: the volume ahead of it is the displayed
//!    size at its price (adjusted for book changes not yet matched, below), and never less
//!    than that of an own order placed before it at the same price;
//! 2. a trade at the order's price, aggressor on the other side, consumes the volume ahead
//!    first, then own orders in queue order;
//! 3. a trade strictly through the order's price fills it up to the trade's quantity;
//! 4. displayed opposite quantity at or through a resting order's price fills it;
//! 5. a size decrease is matched against trade volume at its level within a window W; an
//!    unmatched decrease becomes a cancellation after W and moves the volume ahead by the
//!    cancel model;
//! 6. a snapshot block (resynchronisation after a feed gap) cancels every own order;
//! 7. the marketable part of an incoming order takes displayed opposite levels within its
//!    limit; quantity taken by rules 4 and 7 is remembered per level so that one displayed
//!    lot is not taken twice.
//!
//! One clock: the collector's receive time. An action decided at time t takes effect at
//! t + latency, after all data received at or before that time.

use std::collections::{BTreeMap, HashMap, VecDeque};

use sentinel_metrics::{
    FeeRate, Fill, Inventory, InventorySummary, Liquidity, MetricError, Summary, Tracker,
};

use crate::book::{LevelBook, Top, NO_PRICE};
use crate::tardis::{BookSide, TakerSide, TradeRow};

pub type OrderId = u64;

/// Side of an own order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    fn book_side(self) -> BookSide {
        match self {
            Side::Buy => BookSide::Bid,
            Side::Sell => BookSide::Ask,
        }
    }

    /// +1 for a buy, −1 for a sell.
    pub fn sign(self) -> i64 {
        match self {
            Side::Buy => 1,
            Side::Sell => -1,
        }
    }

    fn metric_side(self) -> sentinel_metrics::Side {
        match self {
            Side::Buy => sentinel_metrics::Side::Buy,
            Side::Sell => sentinel_metrics::Side::Sell,
        }
    }
}

/// Where cancellations at an own order's level are assumed to come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelModel {
    /// From behind the order: the volume ahead does not move.
    Back,
    /// In proportion to the volume ahead of and behind the order.
    Proportional,
    /// From ahead of the order.
    Front,
}

impl CancelModel {
    pub fn name(self) -> &'static str {
        match self {
            CancelModel::Back => "back",
            CancelModel::Proportional => "proportional",
            CancelModel::Front => "front",
        }
    }

    /// Volume ahead after `cancelled` lots leave a level whose size is now `level_after`.
    pub fn after_cancel(self, ahead: i64, cancelled: i64, level_after: i64) -> i64 {
        match self {
            CancelModel::Back => ahead,
            CancelModel::Front => (ahead - cancelled).max(0),
            CancelModel::Proportional => {
                // Share of the cancelled volume that was ahead: ahead / volume before. The
                // reduction is rounded down and never exceeds the cancelled quantity.
                let before = (level_after + cancelled).max(ahead).max(1);
                let cut = (i128::from(cancelled) * i128::from(ahead)) / i128::from(before);
                ahead - i64::try_from(cut).unwrap_or(ahead)
            }
        }
    }
}

/// How P&L is computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Contract {
    /// Quantity in units of the asset, P&L in the quote currency.
    Linear,
    /// Quantity in quote currency (Deribit BTC-PERPETUAL: USD), P&L in the asset (BTC).
    Inverse,
}

impl Contract {
    /// The same contract for the metrics library: prices in half-units are marks of a
    /// quarter of a unit, 4 marks per unit of price.
    pub fn metrics(self) -> sentinel_metrics::Contract {
        match self {
            Contract::Linear => sentinel_metrics::Contract::Linear { marks_per_unit: 4 },
            Contract::Inverse => sentinel_metrics::Contract::Inverse { marks_per_unit: 4 },
        }
    }
}

/// Parameters of one simulated exchange.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SimConfig {
    /// Delay between a decision and its effect at the exchange, microseconds.
    pub latency_us: i64,
    /// Window for matching size decreases with trades, microseconds.
    pub window_us: i64,
    pub cancel_model: CancelModel,
    /// Fee on maker fills, basis points of notional; negative is a rebate.
    pub maker_fee_bp: f64,
    /// Fee on taker fills, basis points of notional.
    pub taker_fee_bp: f64,
    pub contract: Contract,
}

impl Default for SimConfig {
    fn default() -> Self {
        SimConfig {
            latency_us: 0,
            window_us: 0,
            cancel_model: CancelModel::Proportional,
            maker_fee_bp: 0.0,
            taker_fee_bp: 0.0,
            contract: Contract::Linear,
        }
    }
}

/// Order types.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderKind {
    /// Rests after taking what is marketable; post-only rejects a marketable order instead.
    Limit { post_only: bool },
    /// Takes what is marketable, the rest is cancelled.
    ImmediateOrCancel,
}

/// An instruction from the strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Place {
        id: OrderId,
        side: Side,
        price2: i64,
        qty: i64,
        kind: OrderKind,
    },
    Cancel {
        id: OrderId,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RejectReason {
    /// Quantity or price not positive.
    Invalid,
    /// A post-only order that would have taken liquidity.
    WouldCross,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    Requested,
    /// A snapshot block replaced the book (the feed had a gap).
    Resync,
    /// The unfilled rest of an immediate-or-cancel order.
    ImmediateOrCancel,
}

/// What the exchange tells the strategy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    Accepted {
        id: OrderId,
        /// Volume ahead of the order when it started to rest.
        ahead: i64,
    },
    Rejected {
        id: OrderId,
        reason: RejectReason,
    },
    Fill {
        id: OrderId,
        side: Side,
        price2: i64,
        qty: i64,
        maker: bool,
        local_ts: i64,
    },
    Cancelled {
        id: OrderId,
        reason: CancelReason,
        qty_left: i64,
    },
    /// A cancel for an order that is no longer live (filled or already cancelled).
    CancelRejected {
        id: OrderId,
    },
}

/// Collects a strategy's actions and assigns order ids.
#[derive(Default)]
pub struct Orders {
    next_id: OrderId,
    actions: Vec<Action>,
}

impl Orders {
    pub fn place(&mut self, side: Side, price2: i64, qty: i64, kind: OrderKind) -> OrderId {
        self.next_id += 1;
        let id = self.next_id;
        self.actions.push(Action::Place {
            id,
            side,
            price2,
            qty,
            kind,
        });
        id
    }

    pub fn cancel(&mut self, id: OrderId) {
        self.actions.push(Action::Cancel { id });
    }

    /// The actions collected so far, in order (for tests and inspection).
    pub fn actions(&self) -> &[Action] {
        &self.actions
    }
}

/// What a strategy sees at the end of a message group.
pub struct View<'a> {
    pub top: Top,
    pub book: &'a LevelBook,
    pub segment: i64,
}

/// A trading strategy. Every callback may place or cancel orders through `out`.
pub trait Strategy {
    fn on_book(&mut self, _now: i64, _view: &View<'_>, _out: &mut Orders) {}
    fn on_trade(&mut self, _now: i64, _trade: &TradeRow, _out: &mut Orders) {}
    fn on_report(&mut self, _now: i64, _report: &Report, _out: &mut Orders) {}
}

/// Cash, position and fees.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Account {
    pub position: i64,
    pub max_abs_position: i64,
    /// Quote currency (linear) or asset (inverse).
    pub cash: f64,
    /// Fees paid, same unit as `cash`, already subtracted from it.
    pub fees: f64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub maker_qty: i64,
    pub taker_qty: i64,
    pub bought_qty: i64,
    pub sold_qty: i64,
}

impl Account {
    fn fill(&mut self, cfg: &SimConfig, side: Side, price2: i64, qty: i64, maker: bool) {
        let rate = if maker {
            cfg.maker_fee_bp
        } else {
            cfg.taker_fee_bp
        } / 10_000.0;
        let q = qty as f64;
        let price = price2 as f64 / 2.0;
        let (flow, notional) = match cfg.contract {
            Contract::Linear => (-(side.sign() as f64) * q * price, q * price),
            Contract::Inverse => ((side.sign() as f64) * q / price, q / price),
        };
        let fee = notional * rate;
        self.cash += flow - fee;
        self.fees += fee;
        self.position += side.sign() * qty;
        self.max_abs_position = self.max_abs_position.max(self.position.abs());
        if maker {
            self.maker_fills += 1;
            self.maker_qty += qty;
        } else {
            self.taker_fills += 1;
            self.taker_qty += qty;
        }
        match side {
            Side::Buy => self.bought_qty += qty,
            Side::Sell => self.sold_qty += qty,
        }
    }

    /// Cash plus the position marked at `mark2` (half-units); `None` without a mark.
    pub fn equity(&self, contract: Contract, mark2: Option<i64>) -> Option<f64> {
        let m = mark2.filter(|m| *m > 0)? as f64 / 2.0;
        Some(match contract {
            Contract::Linear => self.cash + self.position as f64 * m,
            Contract::Inverse => self.cash - self.position as f64 / m,
        })
    }
}

/// Counts of order handling.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OrderCounts {
    pub placed: u64,
    pub accepted: u64,
    pub rejected: u64,
    pub cancelled: u64,
    pub resync_cancelled: u64,
    pub cancel_rejected: u64,
}

#[derive(Clone, Debug)]
struct Resting {
    side: Side,
    price2: i64,
    qty_left: i64,
    ahead: i64,
    joined_seq: u64,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    seq: u64,
    ts: i64,
    qty: i64,
    /// A trade printed at the best price of its side (for [`MatchStats`]).
    at_touch: bool,
}

#[derive(Default)]
struct LevelMatch {
    pending: VecDeque<Entry>,
    credit: VecDeque<Entry>,
}

impl LevelMatch {
    fn pending_total(&self) -> i64 {
        self.pending.iter().map(|e| e.qty).sum()
    }
    fn credit_total(&self) -> i64 {
        self.credit.iter().map(|e| e.qty).sum()
    }
}

/// Takes up to `qty` from the front of `queue`, oldest first; returns what was taken and
/// how much of it came from entries marked `at_touch`.
fn take_front(queue: &mut VecDeque<Entry>, mut qty: i64) -> (i64, i64) {
    let (mut taken, mut touch) = (0, 0);
    while qty > 0 {
        let Some(front) = queue.front_mut() else {
            break;
        };
        let t = front.qty.min(qty);
        front.qty -= t;
        qty -= t;
        taken += t;
        if front.at_touch {
            touch += t;
        }
        if front.qty == 0 {
            queue.pop_front();
        }
    }
    (taken, touch)
}

/// How much trade volume printed at the best price was matched to a decrease of its level
/// within the window (the diagnostic for choosing the window).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MatchStats {
    pub trade_qty_at_touch: i64,
    pub matched_qty_at_touch: i64,
}

type Key = (BookSide, i64);

/// One simulated exchange with its strategy.
pub struct Simulator {
    pub cfg: SimConfig,
    strategy: Box<dyn Strategy>,
    orders: Orders,
    due: VecDeque<(i64, Action)>,
    resting: BTreeMap<OrderId, Resting>,
    /// Own order ids per price, in placement order.
    own_bids: BTreeMap<i64, Vec<OrderId>>,
    own_asks: BTreeMap<i64, Vec<OrderId>>,
    matches: HashMap<Key, LevelMatch>,
    /// Levels with matching entries, oldest first, for expiry.
    timeline: VecDeque<(i64, BookSide, i64)>,
    consumed: HashMap<Key, i64>,
    seq: u64,
    reports: Vec<Report>,
    pub account: Account,
    pub counts: OrderCounts,
    pub match_stats: MatchStats,
    /// Every fill in order, if kept.
    pub fills: Option<Vec<Report>>,
    /// Markouts and P&L attribution of the fills, if enabled ([`Simulator::with_metrics`]).
    metrics: Option<Tracker>,
    inventory: Option<Inventory>,
    /// First and last time this simulator saw, microseconds.
    first_now: Option<i64>,
    last_now: i64,
}

impl Simulator {
    pub fn new(cfg: SimConfig, strategy: Box<dyn Strategy>) -> Simulator {
        Simulator {
            cfg,
            strategy,
            orders: Orders::default(),
            due: VecDeque::new(),
            resting: BTreeMap::new(),
            own_bids: BTreeMap::new(),
            own_asks: BTreeMap::new(),
            matches: HashMap::new(),
            timeline: VecDeque::new(),
            consumed: HashMap::new(),
            seq: 0,
            reports: Vec::new(),
            account: Account::default(),
            counts: OrderCounts::default(),
            match_stats: MatchStats::default(),
            fills: None,
            metrics: None,
            inventory: None,
            first_now: None,
            last_now: i64::MIN,
        }
    }

    /// Measures markouts at `horizons_us` and the P&L attribution at `horizons_us[primary]`.
    /// The mid is the replayed book's (other participants' orders) at the end of each message
    /// group; a fill's reference mid is the one before its own message.
    pub fn with_metrics(
        mut self,
        horizons_us: &[i64],
        primary: usize,
    ) -> Result<Simulator, MetricError> {
        self.metrics = Some(Tracker::new(
            self.cfg.contract.metrics(),
            horizons_us,
            primary,
        )?);
        Ok(self)
    }

    /// The markout and attribution summary and the time-weighted position, once the data
    /// has ended ([`crate::Driver::finish`]); `None` without [`Simulator::with_metrics`].
    /// The position is in quantity units over the span from the first to the last event.
    pub fn take_metrics(&mut self) -> Option<(Summary, InventorySummary)> {
        let t = self.metrics.take()?;
        let start = self.first_now.unwrap_or(0);
        let end = self.last_now.max(start);
        let inv = self
            .inventory
            .take()
            .unwrap_or_else(|| Inventory::new(start));
        Some((t.finish(end), inv.finish(end)))
    }

    fn clock(&mut self, now: i64) {
        if self.first_now.is_none() {
            self.first_now = Some(now);
            if self.metrics.is_some() {
                self.inventory = Some(Inventory::new(now));
            }
        }
        self.last_now = self.last_now.max(now);
    }

    fn record_fill(&mut self, now: i64, side: Side, price2: i64, qty: i64, maker: bool) {
        self.clock(now);
        let Some(t) = self.metrics.as_mut() else {
            return;
        };
        let bp = if maker {
            self.cfg.maker_fee_bp
        } else {
            self.cfg.taker_fee_bp
        };
        t.record_fill(Fill {
            time: now,
            side: side.metric_side(),
            mark: price2.saturating_mul(2),
            qty,
            liquidity: if maker {
                Liquidity::Maker
            } else {
                Liquidity::Taker
            },
            fee: FeeRate::from_bp(bp),
        });
        if let Some(inv) = self.inventory.as_mut() {
            inv.update(now, self.account.position);
        }
    }

    /// Keeps every fill report in `fills`.
    pub fn keep_fills(mut self) -> Simulator {
        self.fills = Some(Vec::new());
        self
    }

    /// Volume ahead of a live own order.
    pub fn ahead(&self, id: OrderId) -> Option<i64> {
        self.resting.get(&id).map(|r| r.ahead)
    }

    /// Unfilled quantity of a live own order.
    pub fn qty_left(&self, id: OrderId) -> Option<i64> {
        self.resting.get(&id).map(|r| r.qty_left)
    }

    pub fn live_orders(&self) -> usize {
        self.resting.len()
    }

    // -- driving -------------------------------------------------------------------------

    /// Applies actions due before `now` and resolves matching entries older than the window.
    pub fn advance_to(&mut self, now: i64, book: &LevelBook) {
        self.clock(now);
        while let Some(&(due, _)) = self.due.front() {
            if due >= now {
                break;
            }
            self.expire(due, book);
            if let Some((due, action)) = self.due.pop_front() {
                self.apply_action(due, action, book);
                self.deliver(due);
            }
        }
        self.expire(now, book);
    }

    /// Applies every remaining action and resolves every entry (end of data).
    pub fn finish(&mut self, book: &LevelBook) {
        while let Some((due, action)) = self.due.pop_front() {
            self.expire(due, book);
            self.apply_action(due, action, book);
            self.deliver(due);
        }
        self.expire(i64::MAX, book);
    }

    /// A level changed size outside a snapshot.
    pub fn on_level(&mut self, side: BookSide, price2: i64, old: i64, new: i64, now: i64) {
        let key = (side, price2);
        if let Some(c) = self.consumed.get_mut(&key) {
            *c = (*c).min(new);
            if *c <= 0 {
                self.consumed.remove(&key);
            }
        }
        if new < old {
            let m = self.matches.entry(key).or_default();
            let (taken, touch) = take_front(&mut m.credit, old - new);
            self.match_stats.matched_qty_at_touch += touch;
            let rest = (old - new) - taken;
            if rest > 0 {
                self.seq += 1;
                m.pending.push_back(Entry {
                    seq: self.seq,
                    ts: now,
                    qty: rest,
                    at_touch: false,
                });
                self.timeline.push_back((now, side, price2));
            }
            if m.pending.is_empty() && m.credit.is_empty() {
                self.matches.remove(&key);
            }
            let own_side = if side == BookSide::Bid {
                Side::Buy
            } else {
                Side::Sell
            };
            self.fix_level(own_side, price2, new);
        }
    }

    /// A snapshot block replaced the book: every own order is cancelled.
    pub fn on_resync(&mut self, now: i64) {
        self.clock(now);
        let ids: Vec<OrderId> = self.resting.keys().copied().collect();
        for id in ids {
            if let Some(r) = self.remove_resting(id) {
                self.counts.cancelled += 1;
                self.counts.resync_cancelled += 1;
                self.reports.push(Report::Cancelled {
                    id,
                    reason: CancelReason::Resync,
                    qty_left: r.qty_left,
                });
            }
        }
        self.matches.clear();
        self.timeline.clear();
        self.consumed.clear();
        self.deliver(now);
    }

    /// A trade was received.
    pub fn on_trade(&mut self, t: &TradeRow, book: &LevelBook) {
        let now = t.local_ts;
        self.clock(now);
        // A print off the book's grid is a block trade: it hit no displayed level.
        let Some(price2) = t.price2 else {
            self.strategy.on_trade(now, t, &mut self.orders);
            self.collect(now);
            return;
        };
        let (best_bid, best_ask) = touch(book.top());
        // The aggressor sells into bids (or buys from asks).
        let (hit_side, own_side) = match t.side {
            TakerSide::Sell => (BookSide::Bid, Side::Buy),
            TakerSide::Buy => (BookSide::Ask, Side::Sell),
        };
        // Rule 3: own orders at better prices than the print, best price first.
        let through: Vec<OrderId> = match own_side {
            Side::Buy => self
                .own_bids
                .range(price2 + 1..)
                .rev()
                .flat_map(|(_, ids)| ids.iter().copied())
                .collect(),
            Side::Sell => self
                .own_asks
                .range(..price2)
                .flat_map(|(_, ids)| ids.iter().copied())
                .collect(),
        };
        let mut left = t.amount;
        for id in through {
            if left == 0 {
                break;
            }
            let q = self.resting.get(&id).map_or(0, |r| r.qty_left.min(left));
            if q > 0 {
                left -= q;
                self.fill_resting(id, q, now);
            }
        }
        // Rule 2: the queue at the print's price.
        self.consume_queue(own_side, price2, t.amount, left, now);
        // Matching: the trade explains decreases of its level, before or after it.
        let at_touch = match hit_side {
            BookSide::Bid => best_bid == Some(price2),
            _ => best_ask == Some(price2),
        };
        if at_touch {
            self.match_stats.trade_qty_at_touch += t.amount;
        }
        let key = (hit_side, price2);
        let m = self.matches.entry(key).or_default();
        let (taken, _) = take_front(&mut m.pending, t.amount);
        if at_touch {
            self.match_stats.matched_qty_at_touch += taken;
        }
        let rest = t.amount - taken;
        if rest > 0 {
            self.seq += 1;
            m.credit.push_back(Entry {
                seq: self.seq,
                ts: now,
                qty: rest,
                at_touch,
            });
            self.timeline.push_back((now, hit_side, price2));
        }
        if m.pending.is_empty() && m.credit.is_empty() {
            self.matches.remove(&key);
        }
        self.fix_level(own_side, price2, book.size(hit_side, price2));
        self.deliver(now);
        self.strategy.on_trade(now, t, &mut self.orders);
        self.collect(now);
    }

    /// End of a message group at time `now`: crossing fills, then the strategy's turn.
    pub fn on_group_end(&mut self, now: i64, book: &LevelBook, segment: i64) {
        self.clock(now);
        self.cross_fills(book, now);
        self.deliver(now);
        // The group's fills used the mid before it; the group sets the new mid.
        if let (Some(t), (Some(b), Some(a))) = (self.metrics.as_mut(), touch(book.top())) {
            t.set_mid(now, b + a);
        }
        let view = View {
            top: book.top(),
            book,
            segment,
        };
        self.strategy.on_book(now, &view, &mut self.orders);
        self.collect(now);
    }

    // -- internals -----------------------------------------------------------------------

    fn collect(&mut self, now: i64) {
        for a in self.orders.actions.drain(..) {
            self.due.push_back((now + self.cfg.latency_us, a));
        }
    }

    /// Hands queued reports to the strategy (which may act on them).
    fn deliver(&mut self, now: i64) {
        while !self.reports.is_empty() {
            let reports = std::mem::take(&mut self.reports);
            for r in &reports {
                if let (Some(f), Report::Fill { .. }) = (&mut self.fills, r) {
                    f.push(*r);
                }
                self.strategy.on_report(now, r, &mut self.orders);
            }
            self.collect(now);
        }
    }

    fn own_level(&self, side: Side, price2: i64) -> Option<&Vec<OrderId>> {
        match side {
            Side::Buy => self.own_bids.get(&price2),
            Side::Sell => self.own_asks.get(&price2),
        }
    }

    fn remove_resting(&mut self, id: OrderId) -> Option<Resting> {
        let r = self.resting.remove(&id)?;
        let map = match r.side {
            Side::Buy => &mut self.own_bids,
            Side::Sell => &mut self.own_asks,
        };
        if let Some(ids) = map.get_mut(&r.price2) {
            ids.retain(|x| *x != id);
            if ids.is_empty() {
                map.remove(&r.price2);
            }
        }
        Some(r)
    }

    fn fill_resting(&mut self, id: OrderId, qty: i64, now: i64) {
        let Some(r) = self.resting.get_mut(&id) else {
            return;
        };
        let q = qty.min(r.qty_left);
        if q <= 0 {
            return;
        }
        r.qty_left -= q;
        let (side, price2, done) = (r.side, r.price2, r.qty_left == 0);
        self.account.fill(&self.cfg, side, price2, q, true);
        self.record_fill(now, side, price2, q, true);
        self.reports.push(Report::Fill {
            id,
            side,
            price2,
            qty: q,
            maker: true,
            local_ts: now,
        });
        if done {
            self.remove_resting(id);
        }
    }

    /// Rule 2: a print of `amount` at `price2` against own orders of `side` there. The
    /// volume ahead moves by the whole print; own fills from it are capped at `cap`.
    fn consume_queue(&mut self, side: Side, price2: i64, amount: i64, cap: i64, now: i64) {
        let Some(ids) = self.own_level(side, price2).cloned() else {
            return;
        };
        let mut remaining = amount;
        let mut market_used = 0i64;
        let mut cap_left = cap;
        let mut fills = Vec::new();
        for id in &ids {
            let Some(r) = self.resting.get(id) else {
                continue;
            };
            let gap = (r.ahead - market_used).max(0);
            let take = remaining.min(gap);
            remaining -= take;
            market_used += take;
            if remaining == 0 {
                break;
            }
            let f = remaining.min(r.qty_left);
            remaining -= f;
            let f_capped = f.min(cap_left);
            cap_left -= f_capped;
            if f_capped > 0 {
                fills.push((*id, f_capped));
            }
        }
        for id in &ids {
            if let Some(r) = self.resting.get_mut(id) {
                r.ahead -= r.ahead.min(market_used);
            }
        }
        for (id, q) in fills {
            self.fill_resting(id, q, now);
        }
    }

    /// Keeps every own order's volume ahead within the level's displayed size plus its
    /// unresolved decreases, and never below that of an own order placed before it.
    fn fix_level(&mut self, side: Side, price2: i64, size: i64) {
        let Some(ids) = self.own_level(side, price2).cloned() else {
            return;
        };
        let key = (side.book_side(), price2);
        let cap = size + self.matches.get(&key).map_or(0, LevelMatch::pending_total);
        let mut floor = 0;
        for id in ids {
            if let Some(r) = self.resting.get_mut(&id) {
                r.ahead = r.ahead.min(cap).max(floor);
                floor = r.ahead;
            }
        }
    }

    /// Resolves matching entries older than the window at time `now`.
    fn expire(&mut self, now: i64, book: &LevelBook) {
        let w = self.cfg.window_us;
        while let Some(&(ts, side, price2)) = self.timeline.front() {
            if ts.saturating_add(w) >= now {
                break;
            }
            self.timeline.pop_front();
            let key = (side, price2);
            let Some(m) = self.matches.get_mut(&key) else {
                continue;
            };
            let mut cancels = Vec::new();
            while m
                .pending
                .front()
                .is_some_and(|e| e.ts.saturating_add(w) < now)
            {
                if let Some(e) = m.pending.pop_front() {
                    cancels.push(e);
                }
            }
            let mut unmatched_trades = Vec::new();
            while m
                .credit
                .front()
                .is_some_and(|e| e.ts.saturating_add(w) < now)
            {
                if let Some(e) = m.credit.pop_front() {
                    unmatched_trades.push(e);
                }
            }
            if m.pending.is_empty() && m.credit.is_empty() {
                self.matches.remove(&key);
            }
            let own_side = match side {
                BookSide::Bid => Side::Buy,
                BookSide::Ask => Side::Sell,
                BookSide::Unknown => continue,
            };
            let Some(ids) = self.own_level(own_side, price2).cloned() else {
                continue;
            };
            let level_after = book.size(side, price2);
            for e in &cancels {
                for id in &ids {
                    if let Some(r) = self.resting.get_mut(id) {
                        r.ahead = if r.joined_seq > e.seq {
                            // Counted when the order arrived, gone before it: remove.
                            r.ahead - r.ahead.min(e.qty)
                        } else {
                            self.cfg
                                .cancel_model
                                .after_cancel(r.ahead, e.qty, level_after)
                        };
                    }
                }
            }
            for e in &unmatched_trades {
                for id in &ids {
                    if let Some(r) = self.resting.get_mut(id) {
                        if r.joined_seq > e.seq {
                            // Subtracted when the order arrived, but the level never fell.
                            r.ahead += e.qty;
                        }
                    }
                }
            }
            self.fix_level(own_side, price2, level_after);
        }
    }

    fn apply_action(&mut self, now: i64, action: Action, book: &LevelBook) {
        self.clock(now);
        match action {
            Action::Cancel { id } => match self.remove_resting(id) {
                Some(r) => {
                    self.counts.cancelled += 1;
                    self.reports.push(Report::Cancelled {
                        id,
                        reason: CancelReason::Requested,
                        qty_left: r.qty_left,
                    });
                }
                None => {
                    self.counts.cancel_rejected += 1;
                    self.reports.push(Report::CancelRejected { id });
                }
            },
            Action::Place {
                id,
                side,
                price2,
                qty,
                kind,
            } => self.place(now, id, side, price2, qty, kind, book),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn place(
        &mut self,
        now: i64,
        id: OrderId,
        side: Side,
        price2: i64,
        qty: i64,
        kind: OrderKind,
        book: &LevelBook,
    ) {
        self.counts.placed += 1;
        if qty <= 0 || price2 <= 0 {
            self.counts.rejected += 1;
            self.reports.push(Report::Rejected {
                id,
                reason: RejectReason::Invalid,
            });
            return;
        }
        // Opposite levels within the limit, best first.
        let (opp, levels): (BookSide, Vec<(i64, i64)>) = match side {
            Side::Buy => (
                BookSide::Ask,
                book.asks.range(..=price2).map(|(p, s)| (*p, *s)).collect(),
            ),
            Side::Sell => (
                BookSide::Bid,
                book.bids
                    .range(price2..)
                    .rev()
                    .map(|(p, s)| (*p, *s))
                    .collect(),
            ),
        };
        let marketable = levels
            .iter()
            .any(|(p, s)| s - self.consumed.get(&(opp, *p)).copied().unwrap_or(0) > 0);
        if marketable && kind == (OrderKind::Limit { post_only: true }) {
            self.counts.rejected += 1;
            self.reports.push(Report::Rejected {
                id,
                reason: RejectReason::WouldCross,
            });
            return;
        }
        self.counts.accepted += 1;
        let mut left = qty;
        for (p, s) in levels {
            if left == 0 {
                break;
            }
            let used = self.consumed.get(&(opp, p)).copied().unwrap_or(0);
            let take = (s - used).max(0).min(left);
            if take > 0 {
                left -= take;
                self.consumed.insert((opp, p), used + take);
                self.account.fill(&self.cfg, side, p, take, false);
                self.record_fill(now, side, p, take, false);
                self.reports.push(Report::Fill {
                    id,
                    side,
                    price2: p,
                    qty: take,
                    maker: false,
                    local_ts: now,
                });
            }
        }
        if left == 0 {
            return;
        }
        if kind == OrderKind::ImmediateOrCancel {
            self.counts.cancelled += 1;
            self.reports.push(Report::Cancelled {
                id,
                reason: CancelReason::ImmediateOrCancel,
                qty_left: left,
            });
            return;
        }
        // Rule 1: join the back of the level.
        let key = (side.book_side(), price2);
        let (pending, credit) = self
            .matches
            .get(&key)
            .map_or((0, 0), |m| (m.pending_total(), m.credit_total()));
        let mut ahead = (book.size(side.book_side(), price2) + pending - credit).max(0);
        if let Some(ids) = self.own_level(side, price2) {
            for other in ids {
                if let Some(r) = self.resting.get(other) {
                    ahead = ahead.max(r.ahead);
                }
            }
        }
        self.seq += 1;
        self.resting.insert(
            id,
            Resting {
                side,
                price2,
                qty_left: left,
                ahead,
                joined_seq: self.seq,
            },
        );
        let map = match side {
            Side::Buy => &mut self.own_bids,
            Side::Sell => &mut self.own_asks,
        };
        map.entry(price2).or_default().push(id);
        self.reports.push(Report::Accepted { id, ahead });
    }

    /// Rule 4: displayed opposite quantity at or through own resting prices.
    fn cross_fills(&mut self, book: &LevelBook, now: i64) {
        // Own bids against asks at or below them.
        if let Some((&best_own_bid, _)) = self.own_bids.iter().next_back() {
            let asks: Vec<(i64, i64)> = book
                .asks
                .range(..=best_own_bid)
                .map(|(p, s)| (*p, *s))
                .collect();
            for (p, s) in asks {
                let ids: Vec<OrderId> = self
                    .own_bids
                    .range(p..)
                    .rev()
                    .flat_map(|(_, ids)| ids.iter().copied())
                    .collect();
                self.cross_level(BookSide::Ask, p, s, &ids, now);
            }
        }
        if let Some((&best_own_ask, _)) = self.own_asks.iter().next() {
            let bids: Vec<(i64, i64)> = book
                .bids
                .range(best_own_ask..)
                .rev()
                .map(|(p, s)| (*p, *s))
                .collect();
            for (p, s) in bids {
                let ids: Vec<OrderId> = self
                    .own_asks
                    .range(..=p)
                    .flat_map(|(_, ids)| ids.iter().copied())
                    .collect();
                self.cross_level(BookSide::Bid, p, s, &ids, now);
            }
        }
    }

    fn cross_level(&mut self, opp: BookSide, p: i64, size: i64, ids: &[OrderId], now: i64) {
        let key = (opp, p);
        let mut avail = size - self.consumed.get(&key).copied().unwrap_or(0);
        for id in ids {
            if avail <= 0 {
                break;
            }
            let q = self.resting.get(id).map_or(0, |r| r.qty_left.min(avail));
            if q > 0 {
                avail -= q;
                *self.consumed.entry(key).or_insert(0) += q;
                self.fill_resting(*id, q, now);
            }
        }
    }
}

/// Best bid and ask prices of a top, `None` for an empty side.
pub fn touch(top: Top) -> (Option<i64>, Option<i64>) {
    let (bp, _, ap, _) = top;
    (
        (bp != NO_PRICE).then_some(bp),
        (ap != NO_PRICE).then_some(ap),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_models_are_ordered_and_bounded() {
        for &(ahead, c, after) in &[(50, 20, 40), (0, 10, 0), (100, 10, 0), (30, 30, 70)] {
            let back = CancelModel::Back.after_cancel(ahead, c, after);
            let prop = CancelModel::Proportional.after_cancel(ahead, c, after);
            let front = CancelModel::Front.after_cancel(ahead, c, after);
            assert!(front <= prop && prop <= back, "{ahead} {c} {after}");
            assert!(ahead - prop <= c);
        }
        // 50 ahead of 60 before: 20 cancelled, 50·20/60 = 16.67 of them ahead, rounded down.
        assert_eq!(CancelModel::Proportional.after_cancel(50, 20, 40), 34);
    }
}
