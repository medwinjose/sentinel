//! Full-depth statistics of a replayed day, measured the way the simulator measures its own
//! book (`sentinel_agents::sim::BookShape`), so that the two can be compared.
//!
//! The book is sampled on a fixed grid of receive times. A sample at time t sees every event
//! received before t. Samples before the first snapshot of the day, samples with an empty side
//! and samples in a gap that ends with a snapshot (an outage of the collector, after which the
//! book is rebuilt) are dropped and counted. Each level change outside a snapshot is placed
//! by its distance from the best price of its side at the end of the previous message group.
//! Each aggressive order (the rule of [`crate::book::EventGrouper`]) is recorded with the
//! order imbalance of the book as it stood when its first trade was received.
//!
//! Prices are in ticks (the replay's half-units, 0.5 USD); quantities in the data's unit
//! (USD for Deribit BTC-PERPETUAL).

use std::collections::{BTreeMap, HashMap};

use crate::book::{Change, LevelBook, Top, NO_PRICE};
use crate::tardis::{BookSide, Event, TakerSide};
use crate::Driver;

/// Distances k = 0 … `MAX_DISTANCE` ticks behind a side's best price are profiled.
pub const MAX_DISTANCE: i64 = 20;
/// The imbalance counts the quantity within this many ticks of each best price, best price
/// included (the agents' `IMBALANCE_TICKS`).
pub const IMBALANCE_TICKS: i64 = 5;
/// The last spread bucket counts spreads of this many ticks or more.
pub const SPREAD_CAP: usize = 50;

const LEVELS: usize = MAX_DISTANCE as usize + 1;

/// One kept sample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub local_ts: i64,
    pub segment: i64,
    /// Mid-price in ticks.
    pub mid: f64,
    /// (B − A) / (B + A) within `IMBALANCE_TICKS`; never NaN for a kept sample, since both
    /// sides are non-empty.
    pub imbalance: f64,
    /// Quantity at the two best prices, and within `MAX_DISTANCE` ticks of them, both sides.
    pub touch: f64,
    pub depth: f64,
    /// Best ask − best bid, ticks.
    pub spread: f64,
    /// Distance from each best price to its side's next level within `MAX_DISTANCE` ticks;
    /// 0 when there is none.
    pub bid_gap: f64,
    pub ask_gap: f64,
}

/// Sums over a day.
#[derive(Clone, Debug, PartialEq)]
pub struct DepthStats {
    /// Kept samples, and samples dropped (before the first snapshot, one side empty, or in a
    /// gap ending with a snapshot).
    pub samples: u64,
    pub dropped_samples: u64,
    /// Sum over kept samples of the quantity at k ticks behind each side's best price.
    pub bid_depth: Vec<f64>,
    pub ask_depth: Vec<f64>,
    /// Side-samples (two per kept sample), those with another level within
    /// `MAX_DISTANCE` ticks of the best, and the sum of that level's distance.
    pub side_samples: u64,
    pub next_level_found: u64,
    pub gap_sum: u64,
    /// Kept samples by spread in ticks; the last entry counts `SPREAD_CAP` or more.
    pub spread_counts: Vec<u64>,
    /// Level increases outside snapshots, by distance d from the side's best price at the end
    /// of the previous group: d = 0 … `MAX_DISTANCE`, beyond, better than the best (inside
    /// the spread), and with that side empty.
    pub increases_by_distance: Vec<u64>,
    pub increases_beyond: u64,
    pub increases_inside: u64,
    pub increases_unreferenced: u64,
    /// Sizes of the increases with 0 ≤ d ≤ `MAX_DISTANCE`: size → count.
    pub increase_sizes: BTreeMap<i64, u64>,
    /// Quantity removed by decreases at d ≤ `MAX_DISTANCE` (inside the spread included).
    pub decreased_within: i64,
    /// Quantity of all trades.
    pub traded: i64,
    /// Aggressive orders: count, buys, sizes (size → count), and the sums n, Σx, Σx², Σy, Σxy
    /// of the buy indicator y on the imbalance x over orders where x is defined.
    pub aggressive_orders: u64,
    pub aggressive_buys: u64,
    pub aggressive_sizes: BTreeMap<i64, u64>,
    pub imbalance_regression: [f64; 5],
}

impl Default for DepthStats {
    fn default() -> Self {
        DepthStats {
            samples: 0,
            dropped_samples: 0,
            bid_depth: vec![0.0; LEVELS],
            ask_depth: vec![0.0; LEVELS],
            side_samples: 0,
            next_level_found: 0,
            gap_sum: 0,
            spread_counts: vec![0; SPREAD_CAP + 1],
            increases_by_distance: vec![0; LEVELS],
            increases_beyond: 0,
            increases_inside: 0,
            increases_unreferenced: 0,
            increase_sizes: BTreeMap::new(),
            decreased_within: 0,
            traded: 0,
            aggressive_orders: 0,
            aggressive_buys: 0,
            aggressive_sizes: BTreeMap::new(),
            imbalance_regression: [0.0; 5],
        }
    }
}

/// Quantity at k = 0 … `MAX_DISTANCE` ticks behind the best price of one side.
fn profile(book: &LevelBook, side: BookSide) -> Option<[i64; LEVELS]> {
    let mut out = [0i64; LEVELS];
    match side {
        BookSide::Bid => {
            let (&best, _) = book.bids.iter().next_back()?;
            for (&p, &q) in book.bids.range(best - MAX_DISTANCE..=best) {
                out[(best - p) as usize] += q;
            }
        }
        BookSide::Ask => {
            let (&best, _) = book.asks.iter().next()?;
            for (&p, &q) in book.asks.range(best..=best + MAX_DISTANCE) {
                out[(p - best) as usize] += q;
            }
        }
        BookSide::Unknown => return None,
    }
    Some(out)
}

/// Order imbalance within `IMBALANCE_TICKS` of each best price; `None` when both are 0.
pub fn imbalance(book: &LevelBook) -> Option<f64> {
    let near = |side| {
        profile(book, side).map_or(0, |p| p[..=IMBALANCE_TICKS as usize].iter().sum::<i64>())
    };
    let b = near(BookSide::Bid) as f64;
    let a = near(BookSide::Ask) as f64;
    (a + b > 0.0).then_some((b - a) / (b + a))
}

/// Drive with [`DepthSampler::before`] after `Driver::advance` and before `Driver::apply`, and
/// [`DepthSampler::after`] after `Driver::apply` (and once more after `Driver::finish`).
pub struct DepthSampler {
    pub interval_us: i64,
    next: Option<i64>,
    ref_top: Option<Top>,
    pub stats: DepthStats,
    pub series: Vec<Sample>,
    /// Imbalance at the first trade of each aggressive order still open, by trade id.
    opening: HashMap<i64, Option<f64>>,
    last_trade: Option<(i64, bool)>,
}

impl DepthSampler {
    pub fn new(interval_us: i64) -> DepthSampler {
        DepthSampler {
            interval_us: interval_us.max(1),
            next: None,
            ref_top: None,
            stats: DepthStats::default(),
            series: Vec::new(),
            opening: HashMap::new(),
            last_trade: None,
        }
    }

    /// Takes the samples due before `e` and records what a trade needs from the book as it
    /// stands before it. The driver must have been advanced to `e`'s receive time.
    pub fn before(&mut self, e: &Event, d: &Driver) {
        let now = e.local_ts();
        let step = self.interval_us;
        let mut t = *self.next.get_or_insert_with(|| {
            now.div_euclid(step) * step + if now.rem_euclid(step) == 0 { 0 } else { step }
        });
        let resync = matches!(e, Event::Book(r) if r.is_snapshot);
        while t < now {
            if resync || d.replay.segment() < 0 || !self.sample(t, d) {
                self.stats.dropped_samples += 1;
            }
            t += step;
        }
        self.next = Some(t);
        if let Event::Trade(tr) = e {
            self.stats.traded += tr.amount;
            let buy = tr.side == TakerSide::Buy;
            if self.last_trade != Some((tr.ts, buy)) {
                self.opening.insert(tr.id, imbalance(&d.replay.book));
            }
            self.last_trade = Some((tr.ts, buy));
        }
    }

    fn sample(&mut self, t: i64, d: &Driver) -> bool {
        let book = &d.replay.book;
        let (Some(bid), Some(ask)) = (profile(book, BookSide::Bid), profile(book, BookSide::Ask))
        else {
            return false;
        };
        let (bp, _, ap, _) = book.top();
        let s = &mut self.stats;
        s.samples += 1;
        for (prof, sums) in [(&bid, &mut s.bid_depth), (&ask, &mut s.ask_depth)] {
            for (k, q) in prof.iter().enumerate() {
                sums[k] += *q as f64;
            }
            s.side_samples += 1;
            if let Some(k) = (1..LEVELS).find(|&k| prof[k] > 0) {
                s.next_level_found += 1;
                s.gap_sum += k as u64;
            }
        }
        let spread = (ap - bp).max(0) as usize;
        s.spread_counts[spread.min(SPREAD_CAP)] += 1;
        let near = |p: &[i64; LEVELS]| p[..=IMBALANCE_TICKS as usize].iter().sum::<i64>() as f64;
        let (b, a) = (near(&bid), near(&ask));
        let next = |p: &[i64; LEVELS]| (1..LEVELS).find(|&k| p[k] > 0).map_or(0.0, |k| k as f64);
        let total = |p: &[i64; LEVELS]| p.iter().sum::<i64>() as f64;
        self.series.push(Sample {
            local_ts: t,
            segment: d.replay.segment(),
            mid: (bp + ap) as f64 / 2.0,
            imbalance: (b - a) / (b + a),
            touch: (bid[0] + ask[0]) as f64,
            depth: total(&bid) + total(&ask),
            spread: (ap - bp) as f64,
            bid_gap: next(&bid),
            ask_gap: next(&ask),
        });
        true
    }

    /// Reads the changes, touch rows and aggressive orders the driver produced for the last
    /// event, and drains them.
    pub fn after(&mut self, d: &mut Driver) {
        if let Some(row) = d.top_rows.last() {
            self.ref_top = Some(row.top);
        }
        d.top_rows.clear();
        for (_, c) in d.recorded.drain(..) {
            match c {
                Change::Resync => {}
                Change::Level(side, p, old, new) => self.level(side, p, old, new),
            }
        }
        for ev in d.events.drain(..) {
            let s = &mut self.stats;
            s.aggressive_orders += 1;
            s.aggressive_buys += u64::from(ev.buy);
            *s.aggressive_sizes.entry(ev.size).or_insert(0) += 1;
            if let Some(Some(x)) = self.opening.remove(&ev.first_id) {
                let y = if ev.buy { 1.0 } else { 0.0 };
                let r = &mut s.imbalance_regression;
                r[0] += 1.0;
                r[1] += x;
                r[2] += x * x;
                r[3] += y;
                r[4] += x * y;
            }
        }
    }

    fn level(&mut self, side: BookSide, p: i64, old: i64, new: i64) {
        let best = self.ref_top.map(|(bp, _, ap, _)| match side {
            BookSide::Bid => bp,
            _ => ap,
        });
        let s = &mut self.stats;
        let dist = match best {
            Some(b) if b != NO_PRICE => match side {
                BookSide::Bid => Some(b - p),
                _ => Some(p - b),
            },
            _ => None,
        };
        if new > old {
            match dist {
                None => s.increases_unreferenced += 1,
                Some(k) if k < 0 => s.increases_inside += 1,
                Some(k) if k > MAX_DISTANCE => s.increases_beyond += 1,
                Some(k) => {
                    s.increases_by_distance[k as usize] += 1;
                    *s.increase_sizes.entry(new - old).or_insert(0) += 1;
                }
            }
        } else if new < old && dist.is_none_or(|k| k <= MAX_DISTANCE) {
            s.decreased_within += old - new;
        }
    }
}

/// Feeds one event through `d` and `sampler` (with `d.record_changes` set).
pub fn step(d: &mut Driver, sampler: &mut DepthSampler, e: &Event) {
    d.record_changes = true;
    d.advance(e.local_ts());
    sampler.before(e, d);
    d.apply(e);
    sampler.after(d);
}

/// Ends the data: closes the open group and the last aggressive order.
pub fn finish(d: &mut Driver, sampler: &mut DepthSampler) {
    d.finish();
    sampler.after(d);
}

/// Replays a whole merged stream through `d` and `sampler`.
pub fn run(
    stream: &mut crate::tardis::Merged,
    d: &mut Driver,
    sampler: &mut DepthSampler,
) -> Result<(), crate::tardis::ReadError> {
    while let Some(e) = stream.next_event()? {
        step(d, sampler, &e);
    }
    finish(d, sampler);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tardis::{L2Row, TradeRow};
    use BookSide::{Ask, Bid};

    fn book(local_ts: i64, snap: bool, side: BookSide, price2: i64, amount: i64) -> Event {
        Event::Book(L2Row {
            local_ts,
            ts: local_ts,
            is_snapshot: snap,
            side,
            price2: Some(price2),
            amount,
        })
    }

    fn trade(local_ts: i64, ts: i64, id: i64, buy: bool, amount: i64) -> Event {
        Event::Trade(TradeRow {
            local_ts,
            ts,
            id,
            side: if buy { TakerSide::Buy } else { TakerSide::Sell },
            price2: Some(103),
            price_e2: 5150,
            amount,
        })
    }

    fn replay(events: &[Event]) -> DepthSampler {
        let mut d = Driver::new(Vec::new());
        let mut s = DepthSampler::new(100_000);
        for e in events {
            step(&mut d, &mut s, e);
        }
        finish(&mut d, &mut s);
        s
    }

    /// A hand-computed day: a snapshot, changes at every kind of distance, an aggressive order
    /// of two trades, an outage ending in a second snapshot.
    #[test]
    fn hand_computed_day() {
        let events = [
            book(0, true, Bid, 100, 5),
            book(0, true, Bid, 98, 3),
            book(0, true, Ask, 103, 4),
            book(0, true, Ask, 106, 2),
            book(250_000, false, Bid, 100, 7), // increase at d = 0, size 2; samples 0, 0.1, 0.2 s
            book(260_000, false, Bid, 102, 1), // inside the spread
            book(270_000, false, Bid, 70, 9),  // 32 ticks behind the best bid (102)
            book(280_000, false, Ask, 106, 0), // decrease of 2 at d = 3
            trade(300_000, 300_000, 1, true, 3),
            trade(300_010, 300_000, 2, true, 2), // same aggressive order
            book(900_000, true, Bid, 50, 1),     // outage: samples 0.4 … 0.8 s dropped
            book(900_000, true, Ask, 52, 1),
            book(1_000_000, false, Bid, 50, 2), // increase at d = 0, size 1; sample 0.9 s
        ];
        let s = replay(&events);
        let st = &s.stats;
        // Kept: 0, 0.1, 0.2 s (snapshot book), 0.3 s (taken at the second trade: bids 102,
        // 100, 98, 70 and ask 103), 0.9 s (second snapshot).
        assert_eq!((st.samples, st.dropped_samples), (5, 5));
        assert_eq!(st.bid_depth[0], 3.0 * 5.0 + 1.0 + 1.0);
        assert_eq!(st.bid_depth[2], 3.0 * 3.0 + 7.0);
        assert_eq!(st.bid_depth[4], 3.0);
        assert_eq!(st.ask_depth[0], 3.0 * 4.0 + 4.0 + 1.0);
        assert_eq!(st.ask_depth[3], 6.0);
        assert_eq!(st.bid_depth.iter().sum::<f64>(), 36.0);
        assert_eq!(st.ask_depth.iter().sum::<f64>(), 23.0);
        assert_eq!(
            (st.side_samples, st.next_level_found, st.gap_sum),
            (10, 7, 17)
        );
        assert_eq!(
            (
                st.spread_counts[3],
                st.spread_counts[1],
                st.spread_counts[2]
            ),
            (3, 1, 1)
        );
        assert_eq!(st.spread_counts.iter().sum::<u64>(), 5);
        assert_eq!(st.increases_by_distance[0], 2);
        assert_eq!(st.increases_by_distance.iter().sum::<u64>(), 2);
        assert_eq!((st.increases_inside, st.increases_beyond), (1, 1));
        assert_eq!(st.increases_unreferenced, 0);
        assert_eq!(
            st.increase_sizes
                .iter()
                .map(|(&k, &v)| (k, v))
                .collect::<Vec<_>>(),
            vec![(1, 1), (2, 1)]
        );
        assert_eq!(st.decreased_within, 2);
        assert_eq!(st.traded, 5);
        assert_eq!((st.aggressive_orders, st.aggressive_buys), (1, 1));
        assert_eq!(st.aggressive_sizes.get(&5), Some(&1));
        let x = 7.0 / 15.0;
        assert_eq!(st.imbalance_regression, [1.0, x, x * x, 1.0, x]);
        let times: Vec<i64> = s.series.iter().map(|p| p.local_ts).collect();
        assert_eq!(times, vec![0, 100_000, 200_000, 300_000, 900_000]);
        assert_eq!(s.series[0].mid, 101.5);
        assert!((s.series[0].imbalance - 2.0 / 14.0).abs() < 1e-12);
        assert_eq!(s.series[3].mid, 102.5);
        assert!((s.series[3].imbalance - x).abs() < 1e-12);
        assert_eq!(
            (s.series[4].mid, s.series[4].imbalance, s.series[4].segment),
            (51.0, 0.0, 1)
        );
        same_sums(&s);
    }

    /// The series' per-sample depth fields add up to the day's sums.
    fn same_sums(s: &DepthSampler) {
        let st = &s.stats;
        let sum = |f: fn(&Sample) -> f64| s.series.iter().map(f).sum::<f64>();
        assert_eq!(sum(|p| p.touch), st.bid_depth[0] + st.ask_depth[0]);
        let all: f64 = st.bid_depth.iter().chain(st.ask_depth.iter()).sum();
        assert_eq!(sum(|p| p.depth), all);
        let gaps = |p: &Sample| [p.bid_gap, p.ask_gap];
        let found = s.series.iter().flat_map(gaps).filter(|&g| g > 0.0).count();
        assert_eq!(found as u64, st.next_level_found);
        assert_eq!(
            s.series.iter().flat_map(gaps).sum::<f64>(),
            st.gap_sum as f64
        );
        for (k, &n) in st.spread_counts.iter().enumerate() {
            let here = s.series.iter().filter(|p| p.spread as usize == k).count();
            assert_eq!(here as u64, n, "spread {k}");
        }
    }

    /// A sample due at the time of an event is taken after it; samples before the first
    /// snapshot and with an empty side are dropped.
    #[test]
    fn grid_and_dropped_samples() {
        let events = [
            book(50_000, false, Bid, 100, 1), // before any snapshot: segment -1
            book(250_000, true, Bid, 100, 1),
            book(300_000, false, Ask, 101, 1), // 0.1 s (before the snapshot) and 0.2 s (gap ending in it) dropped
            book(400_000, false, Ask, 101, 3),
            book(500_000, false, Bid, 100, 2),
        ];
        let s = replay(&events);
        // 0.1, 0.2 s dropped; 0.3 s taken at the 0.4 s event and sees the ask placed at 0.3 s;
        // 0.4 s taken at the 0.5 s event.
        let times: Vec<i64> = s.series.iter().map(|p| p.local_ts).collect();
        assert_eq!(times, vec![300_000, 400_000]);
        assert_eq!(s.stats.dropped_samples, 2);
        assert_eq!(s.stats.ask_depth[0], 1.0 + 3.0);
    }

    /// Distances at the limits: an increase 20 ticks behind the best is profiled, 21 is beyond;
    /// a decrease counts only within 20 ticks; the series' imbalance counts the level 5 ticks
    /// behind the best; an aggressive order of three trades keeps one opening imbalance.
    #[test]
    fn limits_of_the_profile() {
        let events = [
            book(0, true, Bid, 100, 5),
            book(0, true, Bid, 95, 6), // 5 ticks
            book(0, true, Bid, 80, 3), // 20 ticks
            book(0, true, Bid, 79, 2), // 21 ticks
            book(0, true, Ask, 101, 10),
            book(150_000, false, Bid, 80, 4), // increase at 20
            book(160_000, false, Bid, 79, 3), // increase at 21
            book(170_000, false, Bid, 79, 1), // decrease of 2 at 21: not counted
            book(180_000, false, Bid, 80, 1), // decrease of 3 at 20: counted
            trade(200_000, 200_000, 1, false, 1),
            trade(200_001, 200_000, 2, false, 1),
            trade(200_002, 200_000, 3, false, 1),
        ];
        let s = replay(&events);
        let st = &s.stats;
        assert_eq!(st.increases_by_distance[20], 1);
        assert_eq!(st.increases_by_distance.iter().sum::<u64>(), 1);
        assert_eq!(st.increases_beyond, 1);
        assert_eq!(st.decreased_within, 3);
        assert_eq!((st.aggressive_orders, st.aggressive_buys), (1, 0));
        assert!(s.opening.is_empty());
        same_sums(&s);
        assert!((s.series[0].imbalance - 1.0 / 21.0).abs() < 1e-12);
    }

    /// The series' fields of one sample by hand: a level one tick behind the best bid and
    /// three behind the best ask.
    #[test]
    fn series_fields_by_hand() {
        let events = [
            book(0, true, Bid, 100, 5),
            book(0, true, Bid, 99, 2), // 1 tick
            book(0, true, Ask, 101, 10),
            book(0, true, Ask, 104, 3), // 3 ticks
            book(150_000, false, Ask, 110, 1),
        ];
        let s = replay(&events);
        let p = &s.series[0];
        assert_eq!((p.bid_gap, p.ask_gap), (1.0, 3.0));
        assert_eq!((p.touch, p.depth, p.spread), (15.0, 20.0, 1.0));
        same_sums(&s);
    }

    #[test]
    fn imbalance_counts_five_ticks_with_the_best() {
        let mut b = LevelBook::default();
        b.bids.insert(100, 4);
        b.bids.insert(95, 6); // k = 5: counted
        b.bids.insert(94, 100); // k = 6: not counted
        b.asks.insert(101, 10);
        assert_eq!(imbalance(&b), Some(0.0));
        assert_eq!(imbalance(&LevelBook::default()), None);
    }
}
