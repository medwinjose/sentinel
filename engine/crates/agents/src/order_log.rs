//! The depth weights on a real exchange's order-level data.
//!
//! The hourly files of "An Open Book: Level 4 Order Book Data from the
//! Hyperliquid Exchange" (Zenodo, 10.5281/zenodo.18184441, CC BY 4.0) hold
//! every accepted order as records of 54 bytes. [`Record::decode`] reads one,
//! and [`Day`] replays a day of them: it keeps the book, runs the two scores of
//! [`depth_trust`](crate::depth_trust) beside it and counts what they would do
//! to the depth shown. Owners are the numbers in the file; what comes out are
//! counts, never an owner.
//!
//! A real book has far more messages and resting orders than the simulated
//! one, and [`AnonymousTrust`](crate::depth_trust::AnonymousTrust) walks over
//! all orders at each message. [`CountedTrust`] is the same score kept in
//! another way: it counts the live orders of each cell, and one queue for
//! each age limit says when an order moves on. A test compares the two.

use crate::depth_trust::{
    age_cell, distance_cell, median_rate, quantity_cell, AnonymousSetup, Cell, OwnerTrust,
    AGE_CELLS, AGE_ENDS, CELLS, DISTANCE_CELLS,
};
use sentinel_core::order::Side;
use std::collections::{BTreeMap, HashMap, VecDeque};

/// The bytes of one record.
pub const RECORD: usize = 54;

/// What a record says happened to an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Open,
    Filled,
    /// Cancelled by its owner or by the exchange.
    Cancelled,
    /// Refused, or a step that neither shows nor removes an order.
    Other,
    /// An order for immediate execution, or what it did not get.
    Unfilled,
}

/// The parts of a record that are used here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record {
    pub time_ns: u64,
    pub user: u32,
    pub status: Status,
    pub side: Side,
    /// Price and quantities as a number of units and of decimals.
    pub price: (u32, u8),
    pub left: (u32, u8),
    pub original: (u32, u8),
    pub order: u64,
    /// Milliseconds since the order was sent.
    pub age_ms: u32,
    /// Whether it waits, or waited, for a price to trigger it.
    pub trigger: bool,
    /// Whether it may rest in the book: good till cancelled or post-only,
    /// and not waiting for a trigger.
    pub rests: bool,
}

fn number(raw: u32) -> (u32, u8) {
    (raw & 0x1fff_ffff, (raw >> 29) as u8)
}

impl Record {
    pub fn decode(b: &[u8; RECORD]) -> Self {
        let word = |at: usize| u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        let long = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
        Self {
            time_ns: long(0),
            user: word(8),
            status: match b[13] {
                1 => Status::Open,
                5 => Status::Filled,
                2 | 7 | 10..=14 | 16 => Status::Cancelled,
                4 => Status::Unfilled,
                _ => Status::Other,
            },
            side: if b[14] == 0 { Side::Bid } else { Side::Ask },
            price: number(word(15)),
            left: number(word(19)),
            order: long(23),
            age_ms: word(31),
            trigger: b[40] != 0,
            rests: b[45] <= 1 && b[40] == 0,
            original: number(word(50)),
        }
    }
}

/// `value` in units of 1 / `per`, rounded up.
pub fn units((value, decimals): (u32, u8), per: u64) -> u64 {
    (u64::from(value) * per).div_ceil(10u64.pow(u32::from(decimals)))
}

/// An order at rest.
#[derive(Clone, Copy, Debug)]
struct Shown {
    id: u64,
    side: Side,
    price: i64,
    quantity: u64,
    placed_us: u64,
    group: usize,
    /// Its place in its price level.
    at: usize,
}

/// [`AnonymousTrust`](crate::depth_trust::AnonymousTrust) for a book with
/// many orders. Orders are named by the caller's id.
pub struct CountedTrust {
    setup: AnonymousSetup,
    slots: Vec<Shown>,
    free: Vec<usize>,
    by_id: HashMap<u64, usize>,
    /// The slots at each price, bids and asks.
    levels: [BTreeMap<i64, Vec<usize>>; 2],
    cells: [Cell; CELLS],
    live: [u32; CELLS],
    /// Orders not yet as old as each age limit, in order of arrival, by slot
    /// and id; one that has left in the meantime is skipped.
    waiting: [VecDeque<(usize, u64, u64)>; AGE_CELLS - 1],
    now_us: u64,
    usual_rate: Option<f64>,
}

impl CountedTrust {
    pub fn new(setup: AnonymousSetup) -> Self {
        Self {
            setup,
            slots: Vec::new(),
            free: Vec::new(),
            by_id: HashMap::new(),
            levels: Default::default(),
            cells: [Cell::default(); CELLS],
            live: [0; CELLS],
            waiting: Default::default(),
            now_us: 0,
            usual_rate: None,
        }
    }

    pub fn best(&self, side: Side) -> Option<i64> {
        let levels = &self.levels[side as usize];
        match side {
            Side::Bid => levels.last_key_value(),
            Side::Ask => levels.first_key_value(),
        }
        .map(|(&price, _)| price)
    }

    /// An order comes to rest. Returns how many ticks behind the best price
    /// of its side it does.
    pub fn add(&mut self, id: u64, side: Side, price: i64, quantity: u64, now_us: u64) -> i64 {
        self.accrue(now_us);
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
        let group = (q * DISTANCE_CELLS + distance_cell(distance)) * AGE_CELLS;
        let slot = self.free.pop().unwrap_or(self.slots.len());
        let level = self.levels[side as usize].entry(price).or_default();
        let shown = Shown {
            id,
            side,
            price,
            quantity,
            placed_us: now_us,
            group,
            at: level.len(),
        };
        level.push(slot);
        if slot == self.slots.len() {
            self.slots.push(shown);
        } else {
            self.slots[slot] = shown;
        }
        self.by_id.insert(id, slot);
        self.live[group] += 1;
        self.waiting[0].push_back((slot, id, now_us));
        distance
    }

    /// The order leaves the book; counts as a cancel if `cancelled` and it
    /// was displayed at all. Whether it was there.
    pub fn remove(&mut self, id: u64, cancelled: bool, now_us: u64) -> bool {
        self.accrue(now_us);
        let Some(slot) = self.by_id.remove(&id) else {
            return false;
        };
        let o = self.slots[slot];
        let levels = &mut self.levels[o.side as usize];
        if let Some(level) = levels.get_mut(&o.price) {
            level.swap_remove(o.at);
            if let Some(&moved) = level.get(o.at) {
                self.slots[moved].at = o.at;
            }
            if level.is_empty() {
                levels.remove(&o.price);
            }
        }
        self.free.push(slot);
        let age = now_us - o.placed_us;
        let cell = o.group + age_cell(age);
        self.live[cell] -= 1;
        if cancelled && age > 0 {
            self.cells[cell].cancels += 1.0;
        }
        true
    }

    fn accrue(&mut self, now_us: u64) {
        if now_us <= self.now_us {
            return;
        }
        let elapsed = (now_us - self.now_us) as f64 / 1e6;
        let keep = (1.0 - elapsed / self.setup.memory_seconds).max(0.0);
        for (c, n) in self.cells.iter_mut().zip(self.live) {
            c.cancels *= keep;
            c.seconds = c.seconds * keep + f64::from(n) * elapsed;
        }
        self.now_us = now_us;
        // Orders that grew past an age limit spent the rest in the next cell.
        for (a, end) in AGE_ENDS.into_iter().enumerate() {
            while let Some(&(slot, id, placed)) = self.waiting[a].front() {
                if placed + end > now_us {
                    break;
                }
                self.waiting[a].pop_front();
                if !self.by_id.contains_key(&id) {
                    continue;
                }
                let o = self.slots[slot];
                let over = (now_us - placed - end) as f64 / 1e6;
                let cell = o.group + a;
                self.cells[cell].seconds -= over;
                self.cells[cell + 1].seconds += over;
                self.live[cell] -= 1;
                self.live[cell + 1] += 1;
                if let Some(next) = self.waiting.get_mut(a + 1) {
                    next.push_back((slot, id, placed));
                }
            }
        }
    }

    /// Brings the score up to `now_us` and sets the usual rate anew.
    pub fn advance(&mut self, now_us: u64) {
        self.accrue(now_us);
        self.usual_rate = median_rate(&self.cells, self.setup.prior_seconds);
    }

    /// The weight of a resting order, 1 for one it does not know.
    pub fn weight(&self, id: u64) -> f64 {
        match self.by_id.get(&id) {
            Some(&slot) => self.weight_of(&self.slots[slot]),
            None => 1.0,
        }
    }

    fn weight_of(&self, o: &Shown) -> f64 {
        let Some(usual) = self.usual_rate else {
            return 1.0;
        };
        let cell = o.group + age_cell(self.now_us - o.placed_us);
        self.cells[cell].weight(usual, &self.setup)
    }

    /// The orders within `ticks` of the best price of their side.
    fn near(&self, ticks: i64) -> impl Iterator<Item = &Shown> {
        let bids = self.best(Side::Bid).map(|b| b - ticks..=b);
        let asks = self.best(Side::Ask).map(|a| a..=a + ticks);
        let of = |side: Side, range: Option<std::ops::RangeInclusive<i64>>| {
            range.map(|r| self.levels[side as usize].range(r))
        };
        let bids = of(Side::Bid, bids).into_iter().flatten();
        let asks = of(Side::Ask, asks).into_iter().flatten();
        bids.chain(asks)
            .flat_map(|(_, level)| level.iter().map(|&s| &self.slots[s]))
    }
}

/// How a day is read.
#[derive(Clone, Copy, Debug)]
pub struct DaySetup {
    /// Start of the day, in nanoseconds.
    pub start_ns: u64,
    pub lots_per_coin: u64,
    pub score: AnonymousSetup,
    /// Depth counts within this many ticks of the best price of its side.
    pub ticks: i64,
    /// Nothing is counted for this long after the start: the book is not
    /// complete yet.
    pub warm_up_us: u64,
    /// After a silence longer than this, records may be missing, and orders
    /// that ended in it would stay in the book for ever. Everything starts
    /// again then, as at the start of the day.
    pub silence_us: u64,
    /// Time between looks at the book.
    pub look_us: u64,
    /// Every how many looks the weights are compared with what follows.
    pub keep_every: u64,
    /// Whether an order is cancelled within this time.
    pub within_us: u64,
}

/// Bins of a weight: 1 / 1024 each, and one for 1.
pub const WEIGHT_BINS: usize = 1_025;
/// Bins of the joint distribution of the two weights, on each axis.
pub const JOINT_BINS: usize = 65;
/// Bins of lives and sizes, 50 to a factor of ten.
pub const LOG_BINS: usize = 500;
/// Distances 0 to 20 ticks, and more.
pub const DISTANCES: usize = 22;

fn weight_bin(w: f64, bins: usize) -> usize {
    (w * (bins - 1) as f64) as usize
}

fn log_bin(x: f64) -> usize {
    (x.max(1.0).log10() * 50.0) as usize
}

/// Counts and quantities over the same bins.
#[derive(Clone, Debug)]
pub struct Tally {
    pub orders: Vec<u64>,
    pub lots: Vec<u64>,
}

impl Tally {
    fn new(bins: usize) -> Self {
        Self {
            orders: vec![0; bins],
            lots: vec![0; bins],
        }
    }

    fn add(&mut self, bin: usize, lots: u64) {
        let bin = bin.min(self.orders.len() - 1);
        self.orders[bin] += 1;
        self.lots[bin] += lots;
    }
}

/// How an order's display ended.
pub const FILLED: usize = 0;
pub const CANCELLED: usize = 1;
/// Still there at the end of the day.
pub const STAYED: usize = 2;

/// What one look at the book saw; imbalances are NaN where there is none.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub time_us: u64,
    /// Best bid plus best ask.
    pub mid2: i64,
    /// The imbalance with every order in full, at its anonymous weight and
    /// at its owner's.
    pub imbalance: [f64; 3],
    /// The quantity within reach, in the same three ways.
    pub lots: [f64; 3],
    /// Bids and asks in full by their distance from the best price of their
    /// side, in ticks; what is farther is left out.
    pub by_distance: [[f64; LOOK_DISTANCES]; 2],
}

/// The distances told apart in [`Look::by_distance`].
pub const LOOK_DISTANCES: usize = 6;

/// What a day gave. The pairs are the anonymous score and the owner score.
#[derive(Clone, Debug)]
pub struct DayReport {
    pub records: u64,
    pub off_grid: u64,
    /// Ends of orders known, sent before the day, and unexplained.
    pub ends: [u64; 3],
    /// Records written a second time, which are skipped.
    pub repeated: u64,
    /// Silences after which it started again, and how long they were.
    pub silences_us: Vec<u64>,
    /// Looks at the book, and those with a crossed or one-sided one.
    pub looks: u64,
    pub crossed: u64,
    pub one_sided: u64,
    /// Orders that came and went in one block: never displayed.
    pub unseen: u64,
    /// Lives in milliseconds by how they ended, of orders placed within
    /// reach and of the others.
    pub lives: [[Tally; 3]; 2],
    pub sizes: [Tally; 2],
    pub distances: Tally,
    /// Weights at first sight of orders within reach, by how they ended.
    pub first: [[Tally; 3]; 2],
    /// Weights of orders within reach, by whether they were cancelled
    /// within the time given.
    pub foretold: [[Vec<u64>; 2]; 2],
    /// Both weights of the same orders at the same looks.
    pub joint: Vec<u64>,
    pub owners: usize,
}

struct Life {
    owner: u32,
    lots: u64,
    placed_us: u64,
    near: bool,
    first: Option<[f64; 2]>,
    /// The last look at which its weights were kept.
    kept: Option<(u64, [f64; 2])>,
}

/// Replays one day of records.
pub struct Day {
    setup: DaySetup,
    book: CountedTrust,
    owners: OwnerTrust,
    lives: HashMap<u64, Life>,
    /// Orders that came in the present block.
    new: Vec<u64>,
    now_us: u64,
    /// The records of the present block, and whether the file has gone back
    /// in time and not yet passed that block again.
    block: Vec<Record>,
    repeating: bool,
    next_look_us: u64,
    judge_from_us: u64,
    report: DayReport,
}

impl Day {
    pub fn new(setup: DaySetup) -> Self {
        let lives = || std::array::from_fn(|_| Tally::new(LOG_BINS));
        let weights = || std::array::from_fn(|_| Tally::new(WEIGHT_BINS));
        Self {
            setup,
            book: CountedTrust::new(setup.score),
            owners: OwnerTrust::default(),
            lives: HashMap::new(),
            new: Vec::new(),
            now_us: 0,
            block: Vec::new(),
            repeating: false,
            next_look_us: setup.look_us,
            judge_from_us: setup.warm_up_us,
            report: DayReport {
                records: 0,
                off_grid: 0,
                ends: [0; 3],
                repeated: 0,
                silences_us: Vec::new(),
                looks: 0,
                crossed: 0,
                one_sided: 0,
                unseen: 0,
                lives: [lives(), lives()],
                sizes: std::array::from_fn(|_| Tally::new(LOG_BINS)),
                distances: Tally::new(DISTANCES),
                first: [weights(), weights()],
                foretold: std::array::from_fn(|_| std::array::from_fn(|_| vec![0; WEIGHT_BINS])),
                joint: vec![0; JOINT_BINS * JOINT_BINS],
                owners: 0,
            },
        }
    }

    /// Takes the next record; `look` hears of the looks before it.
    pub fn on(&mut self, r: &Record, look: &mut impl FnMut(Look)) {
        self.report.records += 1;
        let now = r.time_ns.saturating_sub(self.setup.start_ns) / 1_000;
        // Where the recorder was started again the files hold a stretch
        // twice: what is older than the last record has been read.
        self.repeating = now < self.now_us || self.repeating && now == self.now_us;
        if now < self.now_us || self.repeating && self.block.contains(r) {
            self.report.repeated += 1;
            return;
        }
        if now > self.now_us {
            self.block.clear();
        }
        self.block.push(*r);
        let silence = now.saturating_sub(self.now_us);
        if silence > self.setup.silence_us {
            self.start_again(now, silence);
        } else if now > self.now_us {
            self.end_block();
            while self.next_look_us < now {
                self.look(look);
            }
            self.now_us = now;
        }
        let ended = matches!(
            r.status,
            Status::Filled | Status::Cancelled | Status::Unfilled
        );
        if ended && !(r.trigger && r.status == Status::Cancelled) {
            let all = units(r.original, self.setup.lots_per_coin);
            let left = units(r.left, self.setup.lots_per_coin).min(all);
            self.owners.traded(r.user, all - left);
            self.owners.ended(r.user, all);
        }
        if !r.rests {
            return;
        }
        match r.status {
            Status::Open => self.open(r, now),
            Status::Filled | Status::Cancelled => self.end(r, now),
            Status::Other | Status::Unfilled => {}
        }
    }

    fn open(&mut self, r: &Record, now: u64) {
        if self.lives.contains_key(&r.order) {
            self.report.repeated += 1;
            return;
        }
        let (value, decimals) = r.price;
        let per = 10u32.pow(u32::from(decimals));
        if value % per != 0 {
            self.report.off_grid += 1;
            return;
        }
        let lots = units(r.original, self.setup.lots_per_coin);
        let price = i64::from(value / per);
        let distance = self.book.add(r.order, r.side, price, lots, now);
        let near = distance <= self.setup.ticks;
        let life = Life {
            owner: r.user,
            lots,
            placed_us: now,
            near,
            first: None,
            kept: None,
        };
        self.lives.insert(r.order, life);
        self.new.push(r.order);
        if self.judged(now) {
            let d = distance.clamp(0, DISTANCES as i64 - 1) as usize;
            self.report.distances.add(d, lots);
            self.report.sizes[usize::from(!near)].add(log_bin(lots as f64), lots);
        }
    }

    fn judged(&self, at_us: u64) -> bool {
        at_us >= self.judge_from_us
    }

    /// What was in the book is forgotten and counts in no statistic of lives.
    fn start_again(&mut self, now: u64, silence: u64) {
        self.report.silences_us.push(silence);
        self.book = CountedTrust::new(self.setup.score);
        self.owners = OwnerTrust::default();
        self.lives.clear();
        self.new.clear();
        self.now_us = now;
        self.next_look_us = (now / self.setup.look_us + 1) * self.setup.look_us;
        self.judge_from_us = now + self.setup.warm_up_us;
    }

    fn end(&mut self, r: &Record, now: u64) {
        let cancelled = r.status == Status::Cancelled;
        let known = self.book.remove(r.order, cancelled, now);
        if self.judged(now) {
            // Sent before the start, or before the silence that ended then.
            let start = self.judge_from_us - self.setup.warm_up_us;
            let earlier = u64::from(r.age_ms) * 1_000 >= now - start;
            self.report.ends[if known { 0 } else { 2 - usize::from(earlier) }] += 1;
        }
        if let Some(life) = self.lives.remove(&r.order) {
            self.ended(&life, now, if cancelled { CANCELLED } else { FILLED });
        }
    }

    fn ended(&mut self, life: &Life, now: u64, how: usize) {
        if let Some((at, w)) = life.kept {
            let soon = now - at <= self.setup.within_us;
            // At the end of the day it may be too early to tell.
            if how != STAYED || !soon {
                self.foretold(w, soon && how == CANCELLED);
            }
        }
        if !self.judged(life.placed_us) {
            return;
        }
        let ms = (now - life.placed_us) / 1_000;
        if now == life.placed_us {
            self.report.unseen += 1;
            return;
        }
        self.report.lives[usize::from(!life.near)][how].add(log_bin(ms as f64), life.lots);
        if let Some(first) = life.first {
            for (tallies, w) in self.report.first.iter_mut().zip(first) {
                tallies[how].add(weight_bin(w, WEIGHT_BINS), life.lots);
            }
        }
    }

    fn foretold(&mut self, w: [f64; 2], cancelled: bool) {
        for (bins, w) in self.report.foretold.iter_mut().zip(w) {
            bins[usize::from(cancelled)][weight_bin(w, WEIGHT_BINS)] += 1;
        }
    }

    /// The weights at first sight of the orders the block left in the book.
    fn end_block(&mut self) {
        for id in std::mem::take(&mut self.new) {
            if let Some(life) = self.lives.get_mut(&id).filter(|l| l.near) {
                life.first = Some([self.book.weight(id), self.owners.weight(life.owner)]);
            }
        }
    }

    fn look(&mut self, tell: &mut impl FnMut(Look)) {
        let now = self.next_look_us;
        self.next_look_us += self.setup.look_us;
        self.book.advance(now);
        self.owners.advance();
        if !self.judged(now) {
            return;
        }
        self.report.looks += 1;
        let (Some(bid), Some(ask)) = (self.book.best(Side::Bid), self.book.best(Side::Ask)) else {
            self.report.one_sided += 1;
            return;
        };
        if bid >= ask {
            self.report.crossed += 1;
            return;
        }
        let keep = (now / self.setup.look_us).is_multiple_of(self.setup.keep_every);
        let mut sides = [[0.0; 3]; 2];
        let mut by_distance = [[0.0; LOOK_DISTANCES]; 2];
        let mut past = Vec::new();
        for o in self.book.near(self.setup.ticks) {
            let Some(life) = self.lives.get_mut(&o.id) else {
                continue;
            };
            let w = [self.book.weight_of(o), self.owners.weight(life.owner)];
            let q = o.quantity as f64;
            let side = &mut sides[o.side as usize];
            side[0] += q;
            side[1] += q * w[0];
            side[2] += q * w[1];
            let behind = match o.side {
                Side::Bid => bid - o.price,
                Side::Ask => o.price - ask,
            };
            if let Some(d) = by_distance[o.side as usize].get_mut(behind as usize) {
                *d += q;
            }
            if keep {
                let [a, b] = w.map(|w| weight_bin(w, JOINT_BINS));
                self.report.joint[a * JOINT_BINS + b] += 1;
                past.extend(life.kept.replace((now, w)));
            }
        }
        for (at, w) in past {
            debug_assert!(now - at > self.setup.within_us);
            self.foretold(w, false);
        }
        let [b, a] = sides;
        tell(Look {
            time_us: now,
            mid2: bid + ask,
            imbalance: std::array::from_fn(|i| (b[i] - a[i]) / (b[i] + a[i])),
            lots: std::array::from_fn(|i| b[i] + a[i]),
            by_distance,
        });
    }

    /// Ends the day at `end_us`.
    pub fn finish(mut self, end_us: u64, look: &mut impl FnMut(Look)) -> DayReport {
        self.end_block();
        while self.next_look_us <= end_us {
            self.look(look);
        }
        for (_, life) in std::mem::take(&mut self.lives) {
            self.ended(&life, end_us.max(self.now_us), STAYED);
        }
        self.report.owners = self.owners.len();
        self.report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::depth_trust::{AnonymousTrust, FeedMessage, Reference};
    use rand::rngs::StdRng;
    use rand::{RngExt, SeedableRng};

    const SCORE: AnonymousSetup = AnonymousSetup {
        horizon: 5.0,
        prior_seconds: 5.0,
        memory_seconds: 300.0,
        by_quantity: true,
    };

    /// The counted score against the published one, on orders that come, trade
    /// and go at random, many in one instant and some over long gaps.
    #[test]
    fn the_counted_score_is_the_published_one() {
        for seed in 0..20 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut plain = AnonymousTrust::new(SCORE);
            let mut counted = CountedTrust::new(SCORE);
            let mut resting: Vec<u64> = Vec::new();
            let (mut now, mut below_one) = (0u64, 0);
            for id in 0..3_000u64 {
                now += match rng.random_range(0..10) {
                    0..=3 => 0,
                    4..=8 => rng.random_range(1..200_000),
                    _ => rng.random_range(1..12_000_000),
                };
                if resting.len() > 5 && rng.random_bool(0.5) {
                    let id = resting.swap_remove(rng.random_range(0..resting.len()));
                    let cancelled = rng.random_bool(0.8);
                    let reference = Reference(id);
                    let message = if cancelled {
                        FeedMessage::Delete { reference }
                    } else {
                        let quantity = u64::MAX;
                        FeedMessage::Execute {
                            reference,
                            quantity,
                        }
                    };
                    plain.on_message(message, now);
                    assert!(counted.remove(id, cancelled, now));
                } else {
                    let side = if rng.random_bool(0.5) {
                        Side::Bid
                    } else {
                        Side::Ask
                    };
                    let price = match side {
                        Side::Bid => 1_000 - rng.random_range(0..12),
                        Side::Ask => 1_001 + rng.random_range(0..12),
                    };
                    let quantity = 1 << rng.random_range(0..18);
                    let reference = Reference(id);
                    let add = FeedMessage::Add {
                        reference,
                        side,
                        price,
                        quantity,
                    };
                    plain.on_message(add, now);
                    counted.add(id, side, price, quantity, now);
                    resting.push(id);
                }
                assert_eq!(plain.best(Side::Bid), counted.best(Side::Bid));
                assert_eq!(plain.best(Side::Ask), counted.best(Side::Ask));
                if id % 20 == 0 {
                    plain.advance(now);
                    counted.advance(now);
                    let usual = median_rate(&plain.cells, 5.0).unwrap_or(0.0);
                    let other = median_rate(&counted.cells, 5.0).unwrap_or(0.0);
                    for (a, b) in plain.cells.iter().zip(&counted.cells) {
                        // Before the weights are rounded.
                        let weight = |c: &Cell, h: f64| {
                            let rate = (c.cancels + 5.0 * h) / (c.seconds + 5.0);
                            (-(rate - h).max(0.0) * 5.0).exp()
                        };
                        assert!((weight(a, usual) - weight(b, other)).abs() < 1e-9);
                    }
                    for &id in &resting {
                        let (a, b) = (plain.weight(Reference(id)), counted.weight(id));
                        // One step of the rounding of weights is 1 / 2^20.
                        assert!((a - b).abs() < 1e-6, "seed {seed}: {a} against {b}");
                        below_one += u32::from(a < 0.9);
                    }
                }
            }
            assert!(
                below_one > 100,
                "seed {seed}: only {below_one} weights to tell apart"
            );
        }
    }

    fn bytes(
        (ms, user, order): (u64, u32, u64),
        (status, ask, tif): (u8, bool, u8),
        (price, left, original): (u32, u32, u32),
        age_ms: u32,
    ) -> [u8; RECORD] {
        let mut b = [0; RECORD];
        b[0..8].copy_from_slice(&(ms * 1_000_000).to_le_bytes());
        b[8..12].copy_from_slice(&user.to_le_bytes());
        b[13] = status;
        b[14] = u8::from(ask);
        // Prices with one decimal, sizes with three.
        b[15..19].copy_from_slice(&(1 << 29 | (price * 10)).to_le_bytes());
        b[19..23].copy_from_slice(&(3 << 29 | left).to_le_bytes());
        b[23..31].copy_from_slice(&order.to_le_bytes());
        b[31..35].copy_from_slice(&age_ms.to_le_bytes());
        b[45] = tif;
        b[50..54].copy_from_slice(&(3 << 29 | original).to_le_bytes());
        b
    }

    #[test]
    fn a_record_is_read_field_by_field() {
        let b = bytes((7, 9, 1 << 40 | 5), (2, true, 0), (90_000, 250, 1_000), 77);
        let r = Record::decode(&b);
        assert_eq!((r.time_ns, r.user, r.order), (7_000_000, 9, 1 << 40 | 5));
        assert_eq!((r.status, r.side), (Status::Cancelled, Side::Ask));
        assert_eq!(r.price, (900_000, 1));
        assert_eq!((r.left, r.original), ((250, 3), (1_000, 3)));
        assert_eq!((r.age_ms, r.rests, r.trigger), (77, true, false));
        let with = |at: usize, v: u8| {
            let mut c = b;
            c[at] = v;
            Record::decode(&c)
        };
        assert!(with(45, 1).rests && !with(45, 2).rests && !with(40, 1).rests);
        assert!(with(40, 1).trigger);
        let status = |s| with(13, s).status;
        assert_eq!((status(1), status(5)), (Status::Open, Status::Filled));
        assert_eq!((status(4), status(3)), (Status::Unfilled, Status::Other));
        for s in [2, 7, 10, 11, 12, 13, 14, 16] {
            assert_eq!(status(s), Status::Cancelled, "{s}");
        }
        for s in [0, 6, 8, 9, 15, 17] {
            assert_eq!(status(s), Status::Other, "{s}");
        }
    }

    #[test]
    fn quantities_become_lots_rounded_up() {
        assert_eq!(units((250, 3), 1_000), 250);
        assert_eq!(units((1, 5), 1_000), 1);
        assert_eq!(units((100_001, 5), 1_000), 1_001);
        assert_eq!(units((3, 0), 1_000), 3_000);
    }

    fn setup() -> DaySetup {
        DaySetup {
            start_ns: 0,
            lots_per_coin: 1_000,
            score: SCORE,
            ticks: 5,
            warm_up_us: 0,
            silence_us: 15_000_000,
            look_us: 1_000_000,
            keep_every: 10,
            within_us: 5_000_000,
        }
    }

    fn run(setup: DaySetup, records: &[[u8; RECORD]], end_ms: u64) -> (DayReport, Vec<Look>) {
        let mut looks = Vec::new();
        let mut day = Day::new(setup);
        for b in records {
            day.on(&Record::decode(b), &mut |l| looks.push(l));
        }
        let report = day.finish(end_ms * 1_000, &mut |l| looks.push(l));
        (report, looks)
    }

    /// Two bids and an ask within reach, one bid too far away.
    fn small_day() -> Vec<[u8; RECORD]> {
        let open = |ms, user, order, ask, price, lots| {
            bytes((ms, user, order), (1, ask, 0), (price, lots, lots), 0)
        };
        vec![
            open(100, 1, 1, false, 100, 30),
            open(100, 2, 2, true, 102, 10),
            open(200, 3, 3, false, 95, 20),
            open(200, 3, 4, false, 90, 500),
            // Came and went in one block.
            open(300, 4, 5, false, 101, 7),
            bytes((300, 4, 5), (2, false, 0), (101, 7, 7), 0),
            bytes((12_500, 1, 1), (2, false, 0), (100, 30, 30), 12_400),
            bytes((14_500, 3, 3), (5, false, 0), (95, 0, 20), 14_300),
        ]
    }

    #[test]
    fn a_small_day_counted_by_hand() {
        let (r, looks) = run(setup(), &small_day(), 20_000);
        assert_eq!((r.records, r.looks, r.unseen), (8, 20, 1));
        assert_eq!((r.crossed, r.one_sided, r.off_grid), (0, 0, 0));
        assert_eq!(r.ends, [3, 0, 0]);
        assert_eq!(looks.len(), 20);
        // At 1 s: 50 lots bid within 5 ticks, 10 offered.
        assert_eq!(looks[0].time_us, 1_000_000);
        assert_eq!(looks[0].mid2, 202);
        assert_eq!(looks[0].lots[0], 60.0);
        assert!((looks[0].imbalance[0] - 40.0 / 60.0).abs() < 1e-12);
        let bids = [30.0, 0.0, 0.0, 0.0, 0.0, 20.0];
        let asks = [10.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        assert_eq!(looks[0].by_distance, [bids, asks]);
        // At 13 s the best bid is 95 and the far order comes into reach.
        assert_eq!((looks[12].mid2, looks[12].lots[0]), (197, 530.0));
        assert_eq!(looks[12].by_distance[0], [20.0, 0.0, 0.0, 0.0, 0.0, 500.0]);
        assert_eq!((looks[14].mid2, looks[14].lots[0]), (192, 510.0));
        // Lives: 12.4 s cancelled, 14.3 s filled, the ask stayed 19.9 s.
        let near = &r.lives[0];
        let at = |ms: f64| (ms.log10() * 50.0) as usize;
        assert_eq!(near[CANCELLED].lots[at(12_400.0)], 30);
        assert_eq!(near[FILLED].lots[at(14_300.0)], 20);
        assert_eq!(near[STAYED].lots[at(19_900.0)], 10);
        assert_eq!(r.lives[1][STAYED].lots[at(19_800.0)], 500);
        // Ticks behind when placed: 0 (three orders), 5 and 10.
        assert_eq!(r.distances.orders[0], 3);
        let lives = r.lives.iter().flatten().flat_map(|t| &t.orders);
        assert_eq!(lives.sum::<u64>(), 4);
        assert_eq!((r.distances.lots[5], r.distances.lots[10]), (20, 500));
        // Kept at 10 s: of the three within reach one was cancelled within
        // 5 s. At 20 s, the end, it is too early for the two there.
        for score in &r.foretold {
            let count = |k: usize| score[k].iter().sum::<u64>();
            assert_eq!((count(0), count(1)), (2, 1));
        }
        assert_eq!(r.joint.iter().sum::<u64>(), 5);
        // First sight: the orders that stayed for a block, within reach.
        let first = |how: usize| r.first[0][how].orders.iter().sum::<u64>();
        assert_eq!((first(FILLED), first(CANCELLED), first(STAYED)), (1, 1, 1));
    }

    #[test]
    fn nothing_before_the_first_judged_time_counts() {
        let mut s = setup();
        s.warm_up_us = 13_000_000;
        let (r, looks) = run(s, &small_day(), 20_000);
        assert_eq!((r.looks, looks[0].time_us), (8, 13_000_000));
        assert_eq!(r.ends, [1, 0, 0]);
        assert_eq!(r.distances.orders.iter().sum::<u64>(), 0);
        assert!(r
            .lives
            .iter()
            .flatten()
            .all(|t| t.orders.iter().all(|&n| n == 0)));
    }

    #[test]
    fn an_order_opened_twice_in_a_block_is_in_the_book_once() {
        let once = small_day();
        let (want, looks) = run(setup(), &once, 20_000);
        let mut twice = once.clone();
        twice.insert(1, once[0]);
        let (got, l) = run(setup(), &twice, 20_000);
        assert_eq!((want.repeated, got.repeated), (0, 1));
        assert_eq!((got.ends, &got.joint), (want.ends, &want.joint));
        assert_eq!(l[0].lots, looks[0].lots);
    }

    #[test]
    fn a_stretch_written_twice_is_read_once() {
        let once = small_day();
        let (want, looks) = run(setup(), &once, 20_000);
        for from in 0..once.len() {
            for to in from + 1..=once.len() {
                // The stretch again, at once after its end.
                let mut twice = once[..to].to_vec();
                twice.extend_from_slice(&once[from..]);
                let (got, l) = run(setup(), &twice, 20_000);
                let time = |i: usize| Record::decode(&once[i]).time_ns;
                if time(from) == time(to - 1) {
                    // Within one block nothing shows that it is a repeat.
                    continue;
                }
                assert_eq!(got.repeated as usize, to - from, "{from} to {to}");
                assert_eq!(got.ends, want.ends);
                assert_eq!(got.joint, want.joint);
                assert_eq!(l.len(), looks.len());
                let depth = |l: &[Look]| l.iter().map(|l| l.lots[0]).collect::<Vec<_>>();
                assert_eq!(depth(&l), depth(&looks), "{from} to {to}");
            }
        }
    }

    #[test]
    fn a_silence_starts_everything_again() {
        let open = |ms, order, ask, price| bytes((ms, 1, order), (1, ask, 0), (price, 5, 5), 0);
        let mut s = setup();
        s.warm_up_us = 2_000_000;
        s.silence_us = 5_000_000;
        (s.keep_every, s.within_us) = (1, 500_000);
        let day = [
            // An owner of whom nothing is known after the silence.
            bytes((50, 2, 8), (5, false, 2), (100, 0, 5), 0),
            open(100, 1, false, 100),
            open(100, 2, true, 101),
            open(5_100, 3, false, 99),
            // Longer than allowed; order 2 ended unseen, and the price rose.
            open(10_200, 4, false, 105),
            open(10_200, 5, true, 106),
            // Known from before the silence, and one nobody has seen.
            bytes((12_300, 1, 1), (2, false, 0), (100, 5, 5), 12_200),
            bytes((12_400, 1, 9), (2, false, 0), (100, 5, 5), 100),
        ];
        let (r, looks) = run(s, &day, 14_000);
        assert_eq!(r.silences_us, [5_100_000]);
        assert_eq!((r.crossed, r.looks), (0, 6));
        let times: Vec<u64> = looks.iter().map(|l| l.time_us / 1_000_000).collect();
        assert_eq!(times, [2, 3, 4, 5, 13, 14]);
        assert_eq!((looks[3].mid2, looks[4].mid2), (201, 211));
        assert_eq!(r.ends, [0, 1, 1]);
        let lives = r.lives.iter().flatten().flat_map(|t| &t.orders);
        assert_eq!(lives.sum::<u64>(), 0);
        assert_eq!(r.owners, 1);
        // Orders 1 and 2 were there at four looks, 4 and 5 at two, and what
        // became of the first two after the last look is not known.
        let foretold = r.foretold[0].iter().flatten().sum::<u64>();
        assert_eq!(foretold, 2 * 3 + 2);
        // Without a warm-up too, no look is taken during the silence.
        let (r, looks) = run(DaySetup { warm_up_us: 0, ..s }, &day, 14_000);
        assert_eq!((r.looks, looks.len()), (9, 9));
        // Exactly the time allowed is no silence.
        s.silence_us = 5_100_000;
        assert_eq!(run(s, &day, 14_000).0.silences_us, []);
    }

    /// Ends of orders from before the day are told from unexplained ones, and
    /// crossed and one-sided books are counted and not read.
    #[test]
    fn what_does_not_fit_is_counted() {
        let open = |ms, order, ask, price| bytes((ms, 1, order), (1, ask, 0), (price, 5, 5), 0);
        let gone = |ms, order, age| bytes((ms, 1, order), (2, false, 0), (100, 5, 5), age);
        let mut off_grid = open(100, 9, false, 100);
        off_grid[15..19].copy_from_slice(&(1u32 << 29 | 1_005).to_le_bytes());
        let day = [
            off_grid,
            open(100, 1, false, 100),
            gone(500, 77, 60_000),
            gone(500, 78, 100),
            gone(500, 79, 100),
            open(1_500, 2, true, 99),
            // Neither of these ever rests.
            bytes((1_600, 1, 3), (1, false, 2), (103, 5, 5), 0),
            bytes((1_600, 1, 4), (3, false, 0), (103, 5, 5), 0),
        ];
        let (r, looks) = run(setup(), &day, 3_000);
        assert_eq!((r.looks, r.one_sided, r.crossed, r.off_grid), (3, 1, 2, 1));
        assert!(looks.is_empty());
        assert_eq!(r.ends, [0, 1, 2]);
        // Bid and offer at one price are no market either.
        let locked = [open(100, 1, false, 100), open(100, 2, true, 100)];
        assert_eq!(run(setup(), &locked, 1_000).0.crossed, 1);
    }

    #[test]
    fn a_cancel_after_the_time_given_was_not_foretold() {
        let day = |gone_ms: u64| {
            let bid = bytes((100, 1, 1), (1, false, 0), (100, 5, 5), 0);
            let ask = bytes((100, 1, 2), (1, true, 0), (101, 5, 5), 0);
            let gone = bytes((gone_ms, 1, 1), (2, false, 0), (100, 5, 5), 1);
            let (r, _) = run(setup(), &[bid, ask, gone], 18_000);
            r.foretold[0].each_ref().map(|k| k.iter().sum::<u64>())
        };
        // Kept at 10 s; the ask is still there 8 s later.
        assert_eq!(day(15_000), [1, 1]);
        assert_eq!(day(15_001), [2, 0]);
    }

    /// Orders that leave, and looks that come, exactly at an age limit.
    #[test]
    fn an_order_is_older_from_the_limit_on() {
        let mut plain = AnonymousTrust::new(SCORE);
        let mut counted = CountedTrust::new(SCORE);
        for id in 0..40u64 {
            let (reference, at) = (Reference(id), id * 100_000);
            let (side, price, quantity) = (Side::Bid, 10, 1);
            let add = FeedMessage::Add {
                reference,
                side,
                price,
                quantity,
            };
            plain.on_message(add, at);
            counted.add(id, side, price, quantity, at);
            if let Some(old) = id.checked_sub(if id < 20 { 5 } else { 20 }) {
                let reference = Reference(old);
                plain.on_message(FeedMessage::Delete { reference }, at);
                counted.remove(old, true, at);
            }
            for (a, b) in plain.cells.iter().zip(&counted.cells) {
                assert!((a.seconds - b.seconds).abs() < 1e-9);
                assert!((a.cancels - b.cancels).abs() < 1e-9);
            }
        }
        assert!(plain.cells[2].cancels > 1.0 && plain.cells[1].cancels > 1.0);
        assert!(counted.live.iter().sum::<u32>() < 40);
    }

    /// The owner score learns from takers' orders too, and an order that is
    /// partly filled counts with what it traded.
    #[test]
    fn owners_are_judged_by_what_they_trade() {
        let mut day = vec![
            bytes((100, 1, 1), (1, false, 0), (100, 10, 10), 0),
            bytes((100, 2, 2), (1, true, 0), (102, 10, 10), 0),
        ];
        for i in 0..200 {
            let (a, b) = (100 + 2 * i, 101 + 2 * i);
            // Owner 1 cancels everything, owner 2 trades everything, owners 3
            // and 4 trade nine tenths of orders for immediate execution.
            day.push(bytes((200, 1, a), (1, false, 0), (90, 100, 100), 0));
            day.push(bytes((300, 1, a), (2, false, 0), (90, 100, 100), 100));
            day.push(bytes((300, 2, b), (5, true, 2), (102, 0, 100), 0));
            day.push(bytes(
                (300, 3 + (i % 2) as u32, b + 1_000),
                (4, true, 2),
                (102, 10, 100),
                0,
            ));
            // An order that waited for a price and was called off showed nothing.
            let mut waited = bytes((300, 2, b + 2_000), (2, true, 1), (102, 900, 900), 100);
            waited[40] = 1;
            day.push(waited);
        }
        let (r, looks) = run(setup(), &day, 1_000);
        assert_eq!(r.owners, 4);
        // Owner 2's ask at its full weight, owner 1's bid at almost none.
        let [full, _, owners] = looks[0].lots;
        assert_eq!(full, 20.0);
        assert!((10.0..10.2).contains(&owners), "{owners}");
    }
}
