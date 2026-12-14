//! Strategies: one that never trades, one that places fixed orders (for tests) and an
//! example quoting strategy.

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
