//! Strategies: one that never trades, one that places fixed orders (for tests), an example
//! quoting strategy and a quoter linear in inventory.

use std::cell::RefCell;
use std::rc::Rc;

use sentinel_agents::costly_evidence::{LossWidth, LossWidthSetup, SpreadTable, SpreadTableSetup};
use sentinel_core::order::Side as BookSide;

use crate::sim::{OrderId, OrderKind, Orders, Report, Side, Strategy, View};
use crate::tardis::{TakerSide, TradeRow};

/// Places no orders.
pub struct Idle;

impl Strategy for Idle {}

/// One order to place at a given time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Planned {
    /// Placed at the first callback at or after this receive time.
    pub at: i64,
    pub side: Side,
    pub price2: i64,
    pub qty: i64,
    pub kind: OrderKind,
}

/// Places a fixed list of orders and never reacts (for tests). Orders get ids 1, 2, … in
/// plan order (sorted by time, stable).
pub struct Fixed {
    plan: Vec<Planned>,
    next: usize,
    /// Every report received, in order, shared with the caller.
    pub log: Rc<RefCell<Vec<Report>>>,
}

impl Fixed {
    pub fn new(mut plan: Vec<Planned>) -> Fixed {
        plan.sort_by_key(|p| p.at);
        Fixed {
            plan,
            next: 0,
            log: Rc::new(RefCell::new(Vec::new())),
        }
    }

    fn place_due(&mut self, now: i64, out: &mut Orders) {
        while let Some(p) = self.plan.get(self.next) {
            if p.at > now {
                break;
            }
            out.place(p.side, p.price2, p.qty, p.kind);
            self.next += 1;
        }
    }
}

impl Strategy for Fixed {
    fn on_book(&mut self, now: i64, _view: &View<'_>, out: &mut Orders) {
        self.place_due(now, out);
    }
    fn on_trade(&mut self, now: i64, _trade: &TradeRow, out: &mut Orders) {
        self.place_due(now, out);
    }
    fn on_report(&mut self, _now: i64, report: &Report, _out: &mut Orders) {
        self.log.borrow_mut().push(*report);
    }
}

#[derive(Clone, Copy, Debug)]
struct Quote {
    id: OrderId,
    price2: i64,
    left: i64,
}

/// Quotes a fixed size at the best bid and the best ask with post-only orders, moves a
/// quote when its side of the touch moves, and stops quoting a side at the inventory limit.
/// An example of the interface; not a strategy anyone should expect to profit from.
pub struct JoinTouch {
    pub qty: i64,
    pub max_position: i64,
    position: i64,
    bid: Option<Quote>,
    ask: Option<Quote>,
}

impl JoinTouch {
    pub fn new(qty: i64, max_position: i64) -> JoinTouch {
        JoinTouch {
            qty,
            max_position,
            position: 0,
            bid: None,
            ask: None,
        }
    }

    fn requote(
        slot: &mut Option<Quote>,
        want: Option<i64>,
        side: Side,
        qty: i64,
        out: &mut Orders,
    ) {
        match (*slot, want) {
            (Some(q), Some(p)) if q.price2 == p => {}
            (current, want) => {
                if let Some(q) = current {
                    out.cancel(q.id);
                }
                *slot = want.map(|p| Quote {
                    id: out.place(side, p, qty, OrderKind::Limit { post_only: true }),
                    price2: p,
                    left: qty,
                });
            }
        }
    }
}

/// Parameters of [`Quoter`]. Distances are in ticks of the 0.5 USD grid (one unit of
/// `price2`), inventory in lots of `qty`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuoteParams {
    /// Order size, contracts.
    pub qty: i64,
    /// Inventory limit, lots: a side is not quoted if a fill could take |position| above it.
    pub max_lots: i64,
    /// Half-spread at zero inventory, ticks.
    pub half_spread: f64,
    /// Shift of both quotes per lot of inventory, ticks.
    pub skew: f64,
    /// Weight of the weighted mid in the fair value: f = mid + beta · (weighted mid − mid).
    pub beta: f64,
}

/// Quotes linear in inventory: bid at f − (h + q·w) rounded down, ask at f + (h − q·w)
/// rounded up, with q the position in lots. Avellaneda–Stoikov with a constant horizon and
/// the Guéant–Lehalle–Fernandez-Tapia approximation both have this form; they differ in how
/// h and w follow from their inputs. Quotes are post-only and kept at or behind the touch.
pub struct Quoter {
    pub p: QuoteParams,
    learning: Option<Learning>,
    position: i64,
    bid: Option<Quote>,
    ask: Option<Quote>,
    /// Every order not yet filled, cancelled or rejected: id → (side, quantity left),
    /// including orders whose cancel is in flight.
    live: std::collections::BTreeMap<OrderId, (Side, i64)>,
}

impl Quoter {
    pub fn new(p: QuoteParams) -> Quoter {
        Quoter {
            p,
            learning: None,
            position: 0,
            bid: None,
            ask: None,
            live: std::collections::BTreeMap::new(),
        }
    }

    /// Lets it set its distances by its own fills, the trades it sees, or both.
    pub fn learning(mut self, setup: LearningSetup) -> Quoter {
        self.learning = Some(Learning::new(setup));
        self
    }

    /// Fair value in `price2` units from the touch (bid, bid size, ask, ask size).
    pub fn fair(&self, bp: i64, bq: i64, ap: i64, aq: i64) -> f64 {
        let mid = (bp + ap) as f64 / 2.0;
        if self.p.beta == 0.0 || bq + aq <= 0 {
            return mid;
        }
        let weighted = (bp as f64 * aq as f64 + ap as f64 * bq as f64) / (bq + aq) as f64;
        mid + self.p.beta * (weighted - mid)
    }

    /// Wanted bid and ask prices for a two-sided touch, before the inventory limit.
    pub fn prices(&self, bp: i64, bq: i64, ap: i64, aq: i64) -> (i64, i64) {
        let f = self.fair(bp, bq, ap, aq);
        let q = self.position as f64 / self.p.qty as f64;
        let (mut below, mut above) = (self.p.half_spread, self.p.half_spread);
        if let Some(l) = &self.learning {
            let half = l.half_spread.map_or(self.p.half_spread, |h| h as f64);
            below = half + l.wider(BookSide::Bid);
            above = half + l.wider(BookSide::Ask);
        }
        let bid = (f - (below + q * self.p.skew)).floor() as i64;
        let ask = (f + (above - q * self.p.skew)).ceil() as i64;
        (bid.min(bp), ask.max(ap))
    }

    pub fn position(&self) -> i64 {
        self.position
    }
}

/// How a [`Quoter`] sets its distances by what trades did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LearningSetup {
    /// Widens each side by the losses of its own fills.
    pub width: Option<LossWidthSetup>,
    /// Takes the half-spread that would have earned most from the trades seen.
    pub table: Option<SpreadTableSetup>,
}

/// Time between two refreshes, µs: ten a second, as in the simulator.
const REFRESH_US: i64 = 100_000;

struct Learning {
    width: Option<LossWidth>,
    table: Option<SpreadTable>,
    half_spread: Option<usize>,
    /// The last mid seen, in `price2` units.
    level: Option<f64>,
    /// The next refresh: its time and its number.
    next: Option<(i64, u64)>,
    /// The incoming order whose trades are arriving: exchange time, whether
    /// it buys, the farthest price, and the level before it.
    incoming: Option<(i64, bool, f64, f64)>,
}

impl Learning {
    fn new(setup: LearningSetup) -> Learning {
        Learning {
            width: setup.width.map(LossWidth::new),
            table: setup.table.map(SpreadTable::new),
            half_spread: setup.table.map(|_| 1),
            level: None,
            next: None,
            incoming: None,
        }
    }

    fn wider(&self, side: BookSide) -> f64 {
        self.width.as_ref().map_or(0.0, |w| w.width(side))
    }

    fn may_quote(&self, side: Side) -> bool {
        self.width.as_ref().is_none_or(|w| w.may_quote(named(side)))
    }

    fn end_of_order(&mut self) {
        let number = self.next.map_or(0, |n| n.1);
        if let (Some((_, buy, price, level)), Some(t)) = (self.incoming.take(), &mut self.table) {
            t.on_order(buy, price, level, number);
        }
    }

    /// Every refresh that was due by `now`, at the level that stood then.
    fn advance(&mut self, now: i64) {
        let Some(level) = self.level else { return };
        let (mut at, mut number) = self.next.unwrap_or((now, 0));
        while at <= now {
            self.next = Some((at, number));
            self.end_of_order();
            if let Some(w) = &mut self.width {
                w.refresh(number, level);
            }
            if let Some(t) = &mut self.table {
                self.half_spread = Some(t.refresh(number, level));
            }
            at += REFRESH_US;
            number += 1;
        }
        self.next = Some((at, number));
    }

    fn on_trade(&mut self, trade: &TradeRow) {
        let (Some(price2), Some(level)) = (trade.price2, self.level) else {
            return;
        };
        let (buy, price) = (trade.side == TakerSide::Buy, price2 as f64);
        match &mut self.incoming {
            Some((ts, b, far, _)) if *ts == trade.ts && *b == buy => {
                *far = if buy { far.max(price) } else { far.min(price) };
            }
            _ => {
                self.end_of_order();
                self.incoming = Some((trade.ts, buy, price, level));
            }
        }
    }

    fn on_fill(&mut self, side: Side, price2: i64) {
        let number = self.next.map_or(0, |n| n.1);
        if let Some(w) = &mut self.width {
            w.on_fill(named(side), price2, number);
        }
    }
}

fn named(side: Side) -> BookSide {
    match side {
        Side::Buy => BookSide::Bid,
        Side::Sell => BookSide::Ask,
    }
}

impl Strategy for Quoter {
    fn on_book(&mut self, now: i64, view: &View<'_>, out: &mut Orders) {
        let (bp, bq, ap, aq) = view.top;
        let two_sided = bp > 0 && ap > 0 && bp < ap;
        if let Some(l) = &mut self.learning {
            l.advance(now);
            if two_sided {
                l.level = Some((bp + ap) as f64 / 2.0);
            }
        }
        let limit = self.p.max_lots * self.p.qty;
        let (want_bid, want_ask) = if two_sided {
            let (b, a) = self.prices(bp, bq, ap, aq);
            let open = |s| self.learning.as_ref().is_none_or(|l| l.may_quote(s));
            (
                (b > 0 && open(Side::Buy)).then_some(b),
                open(Side::Sell).then_some(a),
            )
        } else {
            (None, None)
        };
        for (side, want) in [(Side::Buy, want_bid), (Side::Sell, want_ask)] {
            let slot = match side {
                Side::Buy => &mut self.bid,
                Side::Sell => &mut self.ask,
            };
            if slot.is_some_and(|q| Some(q.price2) == want) {
                continue;
            }
            if let Some(q) = slot.take() {
                out.cancel(q.id);
            }
            let Some(price2) = want else { continue };
            // Every live order on this side could still fill, the one just cancelled too.
            let exposure = self
                .live
                .values()
                .filter(|(s, _)| *s == side)
                .map(|(_, l)| l)
                .sum::<i64>();
            let after = match side {
                Side::Buy => self.position + exposure + self.p.qty,
                Side::Sell => self.position - exposure - self.p.qty,
            };
            if after.abs() > limit {
                continue;
            }
            let id = out.place(
                side,
                price2,
                self.p.qty,
                OrderKind::Limit { post_only: true },
            );
            self.live.insert(id, (side, self.p.qty));
            *slot = Some(Quote {
                id,
                price2,
                left: self.p.qty,
            });
        }
    }

    fn on_trade(&mut self, now: i64, trade: &TradeRow, _out: &mut Orders) {
        if let Some(l) = &mut self.learning {
            l.advance(now);
            l.on_trade(trade);
        }
    }

    fn on_report(&mut self, _now: i64, report: &Report, _out: &mut Orders) {
        match *report {
            Report::Fill {
                id,
                side,
                qty,
                price2,
                ..
            } => {
                // An order counts once, at its first fill.
                let whole = self.live.get(&id).is_some_and(|(_, l)| *l == self.p.qty);
                if let Some(l) = self.learning.as_mut().filter(|_| whole) {
                    l.on_fill(side, price2);
                }
                self.position += match side {
                    Side::Buy => qty,
                    Side::Sell => -qty,
                };
                if let Some((_, left)) = self.live.get_mut(&id) {
                    *left -= qty;
                    if *left <= 0 {
                        self.live.remove(&id);
                    }
                }
                for slot in [&mut self.bid, &mut self.ask] {
                    if let Some(q) = slot {
                        if q.id == id {
                            q.left -= qty;
                            if q.left <= 0 {
                                *slot = None;
                            }
                        }
                    }
                }
            }
            Report::Rejected { id, .. } | Report::Cancelled { id, .. } => {
                self.live.remove(&id);
                for slot in [&mut self.bid, &mut self.ask] {
                    if slot.is_some_and(|q| q.id == id) {
                        *slot = None;
                    }
                }
            }
            _ => {}
        }
    }
}

impl Strategy for JoinTouch {
    fn on_book(&mut self, _now: i64, view: &View<'_>, out: &mut Orders) {
        let (bp, _, ap, _) = view.top;
        let two_sided = bp > 0 && ap > 0 && bp < ap;
        let want_bid = (two_sided && self.position + self.qty <= self.max_position).then_some(bp);
        let want_ask = (two_sided && self.position - self.qty >= -self.max_position).then_some(ap);
        Self::requote(&mut self.bid, want_bid, Side::Buy, self.qty, out);
        Self::requote(&mut self.ask, want_ask, Side::Sell, self.qty, out);
    }

    fn on_report(&mut self, _now: i64, report: &Report, _out: &mut Orders) {
        let gone = |slot: &mut Option<Quote>, id: OrderId| {
            if slot.is_some_and(|q| q.id == id) {
                *slot = None;
            }
        };
        match *report {
            Report::Fill { id, side, qty, .. } => {
                self.position += match side {
                    Side::Buy => qty,
                    Side::Sell => -qty,
                };
                // A fully filled quote is replaced at the next book update.
                for slot in [&mut self.bid, &mut self.ask] {
                    if let Some(q) = slot {
                        if q.id == id {
                            q.left -= qty;
                            if q.left <= 0 {
                                *slot = None;
                            }
                        }
                    }
                }
            }
            Report::Rejected { id, .. } | Report::Cancelled { id, .. } => {
                gone(&mut self.bid, id);
                gone(&mut self.ask, id);
            }
            _ => {}
        }
    }
}
