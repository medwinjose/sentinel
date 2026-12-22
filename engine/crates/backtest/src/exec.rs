//! Execution of parent orders along a schedule: how much of an order must be done by the end
//! of each slot is given (`Parent::slots`), this module places the child orders and measures
//! the cost against the mid at the order's start.
//!
//! Quantities are in contracts. A mark is 4 × the price in USD: for the mid, best bid plus
//! best ask in half-units. Costs are sums of quantity × mark, so their decomposition is exact.

use std::cell::RefCell;
use std::rc::Rc;

use crate::book::LevelBook;
use crate::sim::{OrderId, OrderKind, Orders, Report, Side, Strategy, View};
use crate::tardis::{TakerSide, TradeRow};

/// How the quantity of a slot is worked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Child {
    /// Post at the near touch and follow it, cross what is left `lead_us` before the slot ends.
    Post,
    /// Cross at the start of the slot.
    Cross,
    /// As `Post`, but cross at once when the displayed sizes lean against the order: when the
    /// weighted mid lies at least this share of the half-spread towards the worse side.
    Lean(f64),
}

/// One order to execute.
#[derive(Clone, Debug, PartialEq)]
pub struct Parent {
    pub side: Side,
    /// Receive time at which it starts, microseconds.
    pub start: i64,
    /// Length of a slot, microseconds.
    pub slot_us: i64,
    /// Contracts per slot.
    pub slots: Vec<i64>,
}

impl Parent {
    pub fn qty(&self) -> i64 {
        self.slots.iter().sum()
    }
    fn end(&self) -> i64 {
        self.start + self.slot_us * self.slots.len() as i64
    }
}

/// One fill of a child order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChildFill {
    pub at: i64,
    /// Aggressive orders in the market between the parent's start and this fill; the order
    /// that filled a posted child is not counted.
    pub market_orders: i64,
    pub qty: i64,
    pub maker: bool,
    pub price2: i64,
}

/// What became of a parent order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub start: i64,
    pub qty: i64,
    /// Mid at the start, 4 × price.
    pub arrival: i64,
    pub maker_qty: i64,
    pub taker_qty: i64,
    /// Not filled when the last crossing order was done; valued at the last opposite touch.
    pub open: i64,
    /// Cost of the mid's move since the start: Σ q · sign · (mid at the fill − arrival).
    pub timing: i64,
    /// Cost against the mid of posted, crossing and unfilled quantity: Σ q · sign · (price − mid).
    pub maker_spread: i64,
    pub taker_spread: i64,
    pub open_spread: i64,
    pub done_at: i64,
    pub fills: Vec<ChildFill>,
}

impl Outcome {
    /// Total cost, `quantity × 4 × price`: the parts sum to it exactly.
    pub fn shortfall(&self) -> i64 {
        self.timing + self.maker_spread + self.taker_spread + self.open_spread
    }
}

/// Cost of taking `qty` from the visible book: Σ q · price2 and the last price touched, or
/// `None` if the book does not hold that much.
pub fn walk(book: &LevelBook, side: Side, qty: i64) -> Option<(i64, i64)> {
    let mut left = qty;
    let mut sum = 0;
    let mut take = |(p, s): (&i64, &i64)| -> Option<i64> {
        let t = left.min(*s);
        sum += t * p;
        left -= t;
        (left == 0).then_some(*p)
    };
    let last = match side {
        Side::Buy => book.asks.iter().find_map(&mut take),
        Side::Sell => book.bids.iter().rev().find_map(&mut take),
    };
    last.map(|p| (sum, p))
}

#[derive(Clone, Copy, Debug)]
struct Live {
    id: OrderId,
    price2: i64,
    left: i64,
    crossing: bool,
    cancelling: bool,
}

/// Works a list of parent orders one after another (their windows must not overlap).
pub struct Executor {
    parents: Vec<Parent>,
    child: Child,
    lead_us: i64,
    /// Parents whose start has passed, and the parent being worked.
    arrived: usize,
    current: usize,
    arrivals: Vec<i64>,
    counts: Vec<i64>,
    live: Option<Live>,
    out: Outcome,
    /// Slot in which a crossing order was already sent or triggered.
    crossed_slot: Option<usize>,
    lean_slot: Option<usize>,
    final_sent: bool,
    mid: Option<i64>,
    top: (i64, i64),
    last_trade: Option<(i64, TakerSide)>,
    market_orders: i64,
    pub outcomes: Rc<RefCell<Vec<Outcome>>>,
}

impl Executor {
    pub fn new(parents: Vec<Parent>, child: Child, lead_us: i64) -> Result<Executor, String> {
        for p in &parents {
            if p.slot_us <= lead_us || p.slots.is_empty() || p.slots.iter().any(|q| *q < 0) {
                return Err(
                    "a parent needs slots longer than the lead and no negative size".into(),
                );
            }
            if p.qty() <= 0 {
                return Err("a parent needs a positive quantity".into());
            }
        }
        if parents.windows(2).any(|w| w[1].start < w[0].end()) {
            return Err("parents must be in time order and must not overlap".into());
        }
        Ok(Executor {
            parents,
            child,
            lead_us,
            arrived: 0,
            current: 0,
            arrivals: Vec::new(),
            counts: Vec::new(),
            live: None,
            out: Outcome::default(),
            crossed_slot: None,
            lean_slot: None,
            final_sent: false,
            mid: None,
            top: (0, 0),
            last_trade: None,
            market_orders: 0,
            outcomes: Rc::new(RefCell::new(Vec::new())),
        })
    }

    fn filled(&self) -> i64 {
        self.out.maker_qty + self.out.taker_qty
    }

    fn close(&mut self, now: i64, side: Side, open: i64) {
        let arrival = self.arrivals[self.current];
        let mid = self.mid.unwrap_or(arrival);
        let far = match side {
            Side::Buy => self.top.1,
            Side::Sell => self.top.0,
        };
        let p = &self.parents[self.current];
        self.out.start = p.start;
        self.out.qty = p.qty();
        self.out.arrival = arrival;
        self.out.open = open;
        self.out.timing += open * side.sign() * (mid - arrival);
        self.out.open_spread = open * side.sign() * (2 * far - mid);
        self.out.done_at = now;
        self.outcomes
            .borrow_mut()
            .push(std::mem::take(&mut self.out));
        self.current += 1;
        self.crossed_slot = None;
        self.lean_slot = None;
        self.final_sent = false;
    }

    fn step(&mut self, now: i64, view: &View<'_>, orders: &mut Orders) {
        if self.current >= self.arrived {
            return;
        }
        let p = &self.parents[self.current];
        let side = p.side;
        let last = p.slots.len() - 1;
        let slot = (((now - p.start) / p.slot_us) as usize).min(last);
        let over = now >= p.end();
        let target: i64 = p.slots[..=slot].iter().sum();
        let slot_end = p.start + p.slot_us * (slot as i64 + 1);
        let need = target - self.filled();
        let (bp, bq, ap, aq) = view.top;
        if need <= 0 {
            // Every quantity due is filled, so no order of this parent is live.
            if self.filled() == p.qty() {
                self.close(now, side, 0);
            }
            return;
        }
        if let Child::Lean(theta) = self.child {
            let lean = side.sign() as f64 * (bq - aq) as f64 / (bq + aq).max(1) as f64;
            if bp > 0 && ap > 0 && lean >= theta {
                self.lean_slot = Some(slot);
            }
        }
        let cross = over
            || self.child == Child::Cross
            || self.lean_slot == Some(slot)
            || now >= slot_end - self.lead_us;
        let near = match side {
            Side::Buy => bp,
            Side::Sell => ap,
        };
        if let Some(l) = &mut self.live {
            if !l.crossing && !l.cancelling && (cross || l.left != need || l.price2 != near) {
                orders.cancel(l.id);
                l.cancelling = true;
            }
            return;
        }
        if cross {
            if over && self.final_sent {
                self.close(now, side, need);
                return;
            }
            if !over && self.crossed_slot == Some(slot) {
                return;
            }
            let far = match side {
                Side::Buy => ap,
                Side::Sell => bp,
            };
            // No price limit: displayed lots this order has already taken are not offered to it
            // again, so a limit read off the display could miss.
            let price2 = match side {
                Side::Buy => 2 * far,
                Side::Sell => 1,
            };
            if far > 0 {
                let id = orders.place(side, price2, need, OrderKind::ImmediateOrCancel);
                self.live = Some(Live {
                    id,
                    price2,
                    left: need,
                    crossing: true,
                    cancelling: false,
                });
            }
            self.crossed_slot = Some(slot);
            self.final_sent = over;
        } else if near > 0 {
            let id = orders.place(side, near, need, OrderKind::Limit { post_only: true });
            self.live = Some(Live {
                id,
                price2: near,
                left: need,
                crossing: false,
                cancelling: false,
            });
        }
    }
}

impl Strategy for Executor {
    fn on_book(&mut self, now: i64, view: &View<'_>, out: &mut Orders) {
        let (bp, _, ap, _) = view.top;
        let mid = (bp > 0 && ap > 0).then_some(bp + ap);
        // The arrival price is the mid in force when the order starts: the one before this
        // message group.
        while self
            .parents
            .get(self.arrived)
            .is_some_and(|p| p.start <= now)
        {
            let Some(m) = self.mid.or(mid) else { break };
            self.arrivals.push(m);
            self.counts.push(self.market_orders);
            self.arrived += 1;
        }
        if let Some(m) = mid {
            self.mid = Some(m);
            self.top = (bp, ap);
        }
        self.step(now, view, out);
    }

    fn on_trade(&mut self, _now: i64, t: &TradeRow, _out: &mut Orders) {
        if self.last_trade != Some((t.ts, t.side)) {
            self.last_trade = Some((t.ts, t.side));
            self.market_orders += 1;
        }
    }

    fn on_report(&mut self, now: i64, report: &Report, _out: &mut Orders) {
        match *report {
            Report::Fill {
                side,
                price2,
                qty,
                maker,
                ..
            } => {
                let arrival = self.arrivals[self.current];
                let mid = self.mid.unwrap_or(arrival);
                self.out.timing += qty * side.sign() * (mid - arrival);
                let spread = qty * side.sign() * (2 * price2 - mid);
                if maker {
                    self.out.maker_qty += qty;
                    self.out.maker_spread += spread;
                } else {
                    self.out.taker_qty += qty;
                    self.out.taker_spread += spread;
                }
                self.out.fills.push(ChildFill {
                    at: now,
                    market_orders: self.market_orders - self.counts[self.current],
                    qty,
                    maker,
                    price2,
                });
                if let Some(l) = &mut self.live {
                    l.left -= qty;
                    if l.left <= 0 {
                        self.live = None;
                    }
                }
            }
            Report::Rejected { .. } | Report::Cancelled { .. } => self.live = None,
            Report::Accepted { .. } | Report::CancelRejected { .. } => {}
        }
    }
}

/// Cost of crossing given sizes against the mid at fixed times, from the visible book.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProbeRow {
    pub qty: i64,
    pub samples: u64,
    /// Samples in which the book held less than the size (not in the sum).
    pub short: u64,
    /// Σ over samples of (average price paid − mid), sign-adjusted, in USD.
    pub cost: f64,
}

/// Places no orders; at every multiple of `every_us` it walks the book for each size and side.
pub struct DepthProbe {
    every_us: i64,
    next: Option<i64>,
    pub rows: Rc<RefCell<Vec<ProbeRow>>>,
}

impl DepthProbe {
    pub fn new(every_us: i64, sizes: &[i64]) -> DepthProbe {
        DepthProbe {
            every_us,
            next: None,
            rows: Rc::new(RefCell::new(
                sizes
                    .iter()
                    .map(|q| ProbeRow {
                        qty: *q,
                        ..ProbeRow::default()
                    })
                    .collect(),
            )),
        }
    }
}

impl Strategy for DepthProbe {
    fn on_book(&mut self, now: i64, view: &View<'_>, _out: &mut Orders) {
        let due = *self
            .next
            .get_or_insert((now / self.every_us + 1) * self.every_us);
        let (bp, _, ap, _) = view.top;
        if now < due || bp <= 0 || ap <= 0 {
            return;
        }
        self.next = Some((now / self.every_us + 1) * self.every_us);
        let mid = (bp + ap) as f64 / 4.0;
        for r in self.rows.borrow_mut().iter_mut() {
            for side in [Side::Buy, Side::Sell] {
                match walk(view.book, side, r.qty) {
                    Some((sum, _)) => {
                        r.samples += 1;
                        let price = sum as f64 / 2.0 / r.qty as f64;
                        r.cost += side.sign() as f64 * (price - mid);
                    }
                    None => r.short += 1,
                }
            }
        }
    }
}
