//! Strategies: one that never trades, one that places fixed orders (for tests), an example
//! quoting strategy and a quoter linear in inventory.

use std::cell::RefCell;
use std::rc::Rc;

use crate::sim::{OrderId, OrderKind, Orders, Report, Side, Strategy, View};
use crate::tardis::TradeRow;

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
            position: 0,
            bid: None,
            ask: None,
            live: std::collections::BTreeMap::new(),
        }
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
        let bid = (f - (self.p.half_spread + q * self.p.skew)).floor() as i64;
        let ask = (f + (self.p.half_spread - q * self.p.skew)).ceil() as i64;
        (bid.min(bp), ask.max(ap))
    }

    pub fn position(&self) -> i64 {
        self.position
    }
}

impl Strategy for Quoter {
    fn on_book(&mut self, _now: i64, view: &View<'_>, out: &mut Orders) {
        let (bp, bq, ap, aq) = view.top;
        let two_sided = bp > 0 && ap > 0 && bp < ap;
        let limit = self.p.max_lots * self.p.qty;
        let (want_bid, want_ask) = if two_sided {
            let (b, a) = self.prices(bp, bq, ap, aq);
            (Some(b).filter(|b| *b > 0), Some(a))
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

    fn on_report(&mut self, _now: i64, report: &Report, _out: &mut Orders) {
        match *report {
            Report::Fill { id, side, qty, .. } => {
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
