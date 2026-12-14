//! Level-2 book replay with the semantics of the Python reference
//! (`analysis/sentinel_analysis/data/book.py`).
//!
//! Rows with one receive time form a message group. A snapshot block (consecutive snapshot
//! rows with one receive time) replaces the book and starts a new segment. Any other row sets
//! the size of one level; size 0 deletes it, a negative size is counted and skipped. At the
//! end of each group the touch is recorded if it changed, and always for the first group of
//! a segment. Rows off the price grid or with an unknown side are dropped before the replay
//! and counted.

use std::collections::BTreeMap;

use crate::tardis::{BookSide, L2Row};

/// Price reported for an empty side.
pub const NO_PRICE: i64 = -1;

/// Best bid and ask: (bid price2, bid size, ask price2, ask size); `NO_PRICE` and 0 for an
/// empty side.
pub type Top = (i64, i64, i64, i64);

/// One recorded touch row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TopRow {
    pub local_ts: i64,
    pub ts: i64,
    pub top: Top,
    pub segment: i64,
}

/// Counters of the replay, named as in the Python quality reports.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub rows: u64,
    pub snapshot_rows: u64,
    pub groups: u64,
    pub crossed_groups: u64,
    pub off_grid_prices: u64,
    pub unknown_sides: u64,
    pub negative_amounts: u64,
    pub deletes_of_absent_level: u64,
    pub snapshot_blocks: u64,
}

/// What happened in one call, for a simulator driving the replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// A level outside a snapshot changed size (side, price2, old size, new size).
    Level(BookSide, i64, i64, i64),
    /// A snapshot block replaced the book (a new segment began).
    Resync,
}

/// The replayed level book.
#[derive(Default)]
pub struct LevelBook {
    pub bids: BTreeMap<i64, i64>,
    pub asks: BTreeMap<i64, i64>,
}

impl LevelBook {
    pub fn top(&self) -> Top {
        let (bp, bs) = self
            .bids
            .iter()
            .next_back()
            .map_or((NO_PRICE, 0), |(p, s)| (*p, *s));
        let (ap, asz) = self
            .asks
            .iter()
            .next()
            .map_or((NO_PRICE, 0), |(p, s)| (*p, *s));
        (bp, bs, ap, asz)
    }

    pub fn size(&self, side: BookSide, price2: i64) -> i64 {
        let m = match side {
            BookSide::Bid => &self.bids,
            BookSide::Ask => &self.asks,
            BookSide::Unknown => return 0,
        };
        m.get(&price2).copied().unwrap_or(0)
    }
}

/// Streaming replay. Feed rows with [`Replay::apply`] in file order; call
/// [`Replay::close_group`] when an event with a later receive time is about to be handled
/// (or at the end).
#[derive(Default)]
pub struct Replay {
    pub book: LevelBook,
    pub counters: Counters,
    cur_local: Option<i64>,
    cur_ts: i64,
    last_top: Option<Top>,
    in_snap: bool,
    snap_local: i64,
    snap_bids: BTreeMap<i64, i64>,
    snap_asks: BTreeMap<i64, i64>,
    segment: i64,
}

impl Replay {
    pub fn new() -> Replay {
        Replay {
            segment: -1,
            ..Replay::default()
        }
    }

    pub fn segment(&self) -> i64 {
        self.segment
    }

    /// Receive time of the open message group, if any.
    pub fn open_group(&self) -> Option<i64> {
        self.cur_local
    }

    /// Applies one row. A row that starts a new group closes the open one first, which may
    /// record a touch row (`top_out`). Changes caused by the row go to `changes`.
    pub fn apply(&mut self, row: &L2Row, top_out: &mut Vec<TopRow>, changes: &mut Vec<Change>) {
        if row.side == BookSide::Unknown {
            self.counters.unknown_sides += 1;
            return;
        }
        let Some(price2) = row.price2 else {
            self.counters.off_grid_prices += 1;
            return;
        };
        let loc = row.local_ts;
        self.counters.rows += 1;
        if self.in_snap && (!row.is_snapshot || loc != self.snap_local) {
            self.finish_snapshot(changes);
        }
        if self.cur_local != Some(loc) {
            if self.cur_local.is_some() {
                self.end_group(top_out);
            }
            self.cur_local = Some(loc);
            self.counters.groups += 1;
        }
        if row.is_snapshot {
            self.counters.snapshot_rows += 1;
            self.cur_ts = row.ts;
            if !self.in_snap {
                self.in_snap = true;
                self.snap_local = loc;
                self.snap_bids.clear();
                self.snap_asks.clear();
            }
            if row.amount > 0 {
                let m = if row.side == BookSide::Bid {
                    &mut self.snap_bids
                } else {
                    &mut self.snap_asks
                };
                m.insert(price2, row.amount);
            }
            return;
        }
        self.cur_ts = row.ts;
        if row.amount < 0 {
            self.counters.negative_amounts += 1;
            return;
        }
        let book = if row.side == BookSide::Bid {
            &mut self.book.bids
        } else {
            &mut self.book.asks
        };
        let old = book.get(&price2).copied().unwrap_or(0);
        if row.amount == 0 {
            if book.remove(&price2).is_none() {
                self.counters.deletes_of_absent_level += 1;
                return;
            }
        } else {
            book.insert(price2, row.amount);
        }
        if old != row.amount {
            changes.push(Change::Level(row.side, price2, old, row.amount));
        }
    }

    /// Closes the open group (finishing a snapshot block first), recording a touch row if it
    /// changed. Returns true if a group was open.
    pub fn close_group(&mut self, top_out: &mut Vec<TopRow>, changes: &mut Vec<Change>) -> bool {
        if self.in_snap {
            self.finish_snapshot(changes);
        }
        if self.cur_local.is_some() {
            self.end_group(top_out);
            self.cur_local = None;
            return true;
        }
        false
    }

    fn end_group(&mut self, top_out: &mut Vec<TopRow>) {
        let top = self.book.top();
        if self.last_top != Some(top) {
            self.last_top = Some(top);
            top_out.push(TopRow {
                local_ts: self.cur_local.unwrap_or(0),
                ts: self.cur_ts,
                top,
                segment: self.segment,
            });
        }
        let (bp, _, ap, _) = top;
        if bp != NO_PRICE && ap != NO_PRICE && bp >= ap {
            self.counters.crossed_groups += 1;
        }
    }

    fn finish_snapshot(&mut self, changes: &mut Vec<Change>) {
        self.book.bids = std::mem::take(&mut self.snap_bids);
        self.book.asks = std::mem::take(&mut self.snap_asks);
        self.in_snap = false;
        self.segment += 1;
        self.last_top = None;
        self.counters.snapshot_blocks += 1;
        changes.push(Change::Resync);
    }
}

/// One aggressive order: consecutive trades (file order) with one exchange time and side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AggressiveEvent {
    pub ts: i64,
    pub local_ts: i64,
    pub buy: bool,
    pub n_trades: i64,
    pub size: i64,
    pub first_id: i64,
    pub last_id: i64,
    /// First and last price in hundredths (block trades can be off the half-unit grid).
    pub first_price_e2: i64,
    pub last_price_e2: i64,
}

/// Groups trades into aggressive-order events (the rule of `events.py`).
#[derive(Default)]
pub struct EventGrouper {
    open: Option<AggressiveEvent>,
}

impl EventGrouper {
    /// Adds a trade; returns the event it closed, if any.
    pub fn push(&mut self, t: &crate::tardis::TradeRow) -> Option<AggressiveEvent> {
        let buy = t.side == crate::tardis::TakerSide::Buy;
        if let Some(e) = &mut self.open {
            if e.ts == t.ts && e.buy == buy {
                e.n_trades += 1;
                e.size += t.amount;
                e.last_id = t.id;
                e.last_price_e2 = t.price_e2;
                return None;
            }
        }
        let closed = self.open.take();
        self.open = Some(AggressiveEvent {
            ts: t.ts,
            local_ts: t.local_ts,
            buy,
            n_trades: 1,
            size: t.amount,
            first_id: t.id,
            last_id: t.id,
            first_price_e2: t.price_e2,
            last_price_e2: t.price_e2,
        });
        closed
    }

    pub fn finish(&mut self) -> Option<AggressiveEvent> {
        self.open.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(local_ts: i64, snap: bool, side: BookSide, price2: i64, amount: i64) -> L2Row {
        L2Row {
            local_ts,
            ts: local_ts - 1,
            is_snapshot: snap,
            side,
            price2: Some(price2),
            amount,
        }
    }

    #[test]
    fn touch_rows_follow_groups_and_segments() {
        use BookSide::{Ask, Bid};
        let rows = [
            row(10, true, Bid, 200, 5),
            row(10, true, Ask, 202, 3),
            row(20, false, Bid, 199, 4), // below the touch: no new row
            row(30, false, Bid, 200, 0), // touch moves to 199
            row(30, false, Ask, 201, 1),
            row(40, true, Bid, 198, 9), // resync: new segment, always recorded
            row(40, true, Ask, 203, 2),
        ];
        let mut r = Replay::new();
        let mut top = Vec::new();
        let mut ch = Vec::new();
        for x in &rows {
            r.apply(x, &mut top, &mut ch);
        }
        r.close_group(&mut top, &mut ch);
        let got: Vec<(i64, Top, i64)> =
            top.iter().map(|t| (t.local_ts, t.top, t.segment)).collect();
        assert_eq!(
            got,
            vec![
                (10, (200, 5, 202, 3), 0),
                (30, (199, 4, 201, 1), 0),
                (40, (198, 9, 203, 2), 1),
            ]
        );
        assert_eq!(r.counters.groups, 4);
        assert_eq!(r.counters.snapshot_blocks, 2);
        assert!(ch.contains(&Change::Level(Bid, 200, 5, 0)));
    }

    #[test]
    fn a_snapshot_with_an_unchanged_touch_still_starts_a_recorded_segment() {
        use BookSide::{Ask, Bid};
        let rows = [
            row(10, true, Bid, 200, 5),
            row(10, true, Ask, 202, 3),
            row(20, true, Bid, 200, 5),
            row(20, true, Ask, 202, 3),
        ];
        let mut r = Replay::new();
        let (mut top, mut ch) = (Vec::new(), Vec::new());
        for x in &rows {
            r.apply(x, &mut top, &mut ch);
        }
        r.close_group(&mut top, &mut ch);
        let got: Vec<(i64, i64)> = top.iter().map(|t| (t.local_ts, t.segment)).collect();
        assert_eq!(got, vec![(10, 0), (20, 1)]);
        assert_eq!(ch, vec![Change::Resync, Change::Resync]);
    }

    #[test]
    fn a_sweep_through_several_prices_is_one_event() {
        use crate::tardis::{TakerSide, TradeRow};
        let t = |ts: i64, id: i64, side: TakerSide, price_e2: i64| TradeRow {
            local_ts: ts + 5,
            ts,
            id,
            side,
            price2: Some(price_e2 / 50),
            price_e2,
            amount: 10,
        };
        let mut g = EventGrouper::default();
        let mut out = Vec::new();
        for tr in [
            t(1, 1, TakerSide::Buy, 10_000),
            t(1, 2, TakerSide::Buy, 10_050),
            t(1, 4, TakerSide::Sell, 10_000),
            t(2, 5, TakerSide::Sell, 10_000),
        ] {
            out.extend(g.push(&tr));
        }
        out.extend(g.finish());
        let got: Vec<(i64, bool, i64, i64, i64, i64)> = out
            .iter()
            .map(|e| {
                (
                    e.ts,
                    e.buy,
                    e.n_trades,
                    e.size,
                    e.first_price_e2,
                    e.last_price_e2,
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (1, true, 2, 20, 10_000, 10_050),
                (1, false, 1, 10, 10_000, 10_000),
                (2, false, 1, 10, 10_000, 10_000),
            ]
        );
    }

    #[test]
    fn negative_amounts_and_absent_deletes_are_counted() {
        let mut r = Replay::new();
        let (mut top, mut ch) = (Vec::new(), Vec::new());
        r.apply(&row(1, false, BookSide::Bid, 10, -3), &mut top, &mut ch);
        r.apply(&row(1, false, BookSide::Bid, 10, 0), &mut top, &mut ch);
        assert_eq!(r.counters.negative_amounts, 1);
        assert_eq!(r.counters.deletes_of_absent_level, 1);
        assert!(ch.is_empty());
    }
}
