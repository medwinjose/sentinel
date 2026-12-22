//! The market-data feed: sequenced trade and price-level messages, a
//! publisher that keeps recent messages for retransmission and answers with
//! a snapshot when it no longer has them, and a client that rebuilds the
//! book, detects gaps and recovers. Both sides are without I/O: they take
//! messages and a time in milliseconds and return messages to send, so the
//! same code runs over TCP and over a simulated lossy channel in tests.

use std::collections::{BTreeMap, VecDeque};

use sentinel_core::book::OrderBook;
use sentinel_core::order::Side;

use crate::exchange::MdTrade;
use crate::protocol::{header, DecodeError, Reader, Writer, SIDE_ASK, SIDE_BID};

const T_TRADE: u8 = 0xA1;
const T_LEVEL: u8 = 0xA2;
const T_HEARTBEAT: u8 = 0xA3;
const T_SNAPSHOT_START: u8 = 0xA4;
const T_SNAPSHOT_LEVEL: u8 = 0xA5;
const T_REQ_SNAPSHOT: u8 = 0x21;
const T_REQ_RETRANSMIT: u8 = 0x22;

/// Messages kept for retransmission by default.
pub const DEFAULT_RING: usize = 4096;

/// A message of the feed. `Trade` and `Level` carry consecutive sequence
/// numbers from 1; the others are not sequenced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedMsg {
    /// A trade at the resting order's price; `aggressor` is the incoming
    /// order's side.
    Trade {
        seq: u64,
        price: i64,
        quantity: u64,
        aggressor: u8,
        match_id: u64,
    },
    /// The total resting quantity at a price on a side; 0 when the level is
    /// gone.
    Level {
        seq: u64,
        side: u8,
        price: i64,
        quantity: u64,
    },
    /// The last sequence number published.
    Heartbeat { last_seq: u64 },
    /// A snapshot of the book after message `as_of`, in `count` levels.
    SnapshotStart { as_of: u64, count: u32 },
    /// Level `index` (from 0) of the snapshot taken after message `as_of`.
    SnapshotLevel {
        as_of: u64,
        index: u32,
        side: u8,
        price: i64,
        quantity: u64,
    },
}

/// What a subscriber asks of the publisher.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeedRequest {
    Snapshot,
    /// Messages `from` to `to`, both included.
    Retransmit {
        from: u64,
        to: u64,
    },
}

impl FeedMsg {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            FeedMsg::Trade {
                seq,
                price,
                quantity,
                aggressor,
                match_id,
            } => Writer::new(T_TRADE)
                .u64(seq)
                .i64(price)
                .u64(quantity)
                .u8(aggressor)
                .u64(match_id),
            FeedMsg::Level {
                seq,
                side,
                price,
                quantity,
            } => Writer::new(T_LEVEL)
                .u64(seq)
                .u8(side)
                .i64(price)
                .u64(quantity),
            FeedMsg::Heartbeat { last_seq } => Writer::new(T_HEARTBEAT).u64(last_seq),
            FeedMsg::SnapshotStart { as_of, count } => {
                Writer::new(T_SNAPSHOT_START).u64(as_of).u32(count)
            }
            FeedMsg::SnapshotLevel {
                as_of,
                index,
                side,
                price,
                quantity,
            } => Writer::new(T_SNAPSHOT_LEVEL)
                .u64(as_of)
                .u32(index)
                .u8(side)
                .i64(price)
                .u64(quantity),
        }
        .finish()
    }

    /// Decodes one frame's content (version, type and body).
    pub fn decode(content: &[u8]) -> Result<Self, DecodeError> {
        let (msg_type, body) = header(content)?;
        let want = match msg_type {
            T_TRADE => 33,
            T_LEVEL => 25,
            T_HEARTBEAT => 8,
            T_SNAPSHOT_START => 12,
            T_SNAPSHOT_LEVEL => 29,
            t => return Err(DecodeError::UnknownType(t)),
        };
        if body.len() != want {
            return Err(DecodeError::BadBody {
                msg_type,
                len: body.len(),
            });
        }
        let mut r = Reader(body);
        Ok(match msg_type {
            T_TRADE => FeedMsg::Trade {
                seq: r.u64(),
                price: r.i64(),
                quantity: r.u64(),
                aggressor: r.u8(),
                match_id: r.u64(),
            },
            T_LEVEL => FeedMsg::Level {
                seq: r.u64(),
                side: r.u8(),
                price: r.i64(),
                quantity: r.u64(),
            },
            T_HEARTBEAT => FeedMsg::Heartbeat { last_seq: r.u64() },
            T_SNAPSHOT_START => FeedMsg::SnapshotStart {
                as_of: r.u64(),
                count: r.u32(),
            },
            _ => FeedMsg::SnapshotLevel {
                as_of: r.u64(),
                index: r.u32(),
                side: r.u8(),
                price: r.i64(),
                quantity: r.u64(),
            },
        })
    }

    /// The sequence number of a sequenced message.
    pub fn seq(&self) -> Option<u64> {
        match *self {
            FeedMsg::Trade { seq, .. } | FeedMsg::Level { seq, .. } => Some(seq),
            _ => None,
        }
    }
}

impl FeedRequest {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            FeedRequest::Snapshot => Writer::new(T_REQ_SNAPSHOT),
            FeedRequest::Retransmit { from, to } => Writer::new(T_REQ_RETRANSMIT).u64(from).u64(to),
        }
        .finish()
    }

    pub fn decode(content: &[u8]) -> Result<Self, DecodeError> {
        let (msg_type, body) = header(content)?;
        let want = match msg_type {
            T_REQ_SNAPSHOT => 0,
            T_REQ_RETRANSMIT => 16,
            t => return Err(DecodeError::UnknownType(t)),
        };
        if body.len() != want {
            return Err(DecodeError::BadBody {
                msg_type,
                len: body.len(),
            });
        }
        let mut r = Reader(body);
        Ok(match msg_type {
            T_REQ_SNAPSHOT => FeedRequest::Snapshot,
            _ => FeedRequest::Retransmit {
                from: r.u64(),
                to: r.u64(),
            },
        })
    }
}

fn book_side(code: u8) -> Side {
    if code == SIDE_ASK {
        Side::Ask
    } else {
        Side::Bid
    }
}

/// FNV-1a over the non-empty levels, bids then asks, each by price
/// ascending: (side, price, quantity) in little-endian bytes.
pub fn hash_levels<'a>(
    bids: impl Iterator<Item = (&'a i64, &'a u64)>,
    asks: impl Iterator<Item = (&'a i64, &'a u64)>,
) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    };
    for (side, levels) in [
        (SIDE_BID, bids.collect::<Vec<_>>()),
        (SIDE_ASK, asks.collect::<Vec<_>>()),
    ] {
        for (price, qty) in levels {
            if *qty > 0 {
                eat(&[side]);
                eat(&price.to_le_bytes());
                eat(&qty.to_le_bytes());
            }
        }
    }
    h
}

/// Total quantity per price on one side of the book, by price ascending.
pub fn book_levels(book: &OrderBook, side: Side) -> BTreeMap<i64, u64> {
    book.levels(side)
        .into_iter()
        .map(|(price, orders)| (price, orders.iter().map(|o| o.quantity).sum()))
        .collect()
}

/// The state hash of the engine's book, comparable with
/// [`FeedClient::state_hash`].
pub fn book_hash(book: &OrderBook) -> u64 {
    let bids = book_levels(book, Side::Bid);
    let asks = book_levels(book, Side::Ask);
    hash_levels(bids.iter(), asks.iter())
}

/// Numbers the feed's messages, keeps the last `ring` of them, and answers
/// subscribers' requests.
pub struct Publisher {
    seq: u64,
    ring: VecDeque<FeedMsg>,
    cap: usize,
    /// The last total published for each level (only to skip a level
    /// update that would repeat it; the totals themselves are read from the
    /// book).
    published: BTreeMap<(u8, i64), u64>,
}

impl Publisher {
    pub fn new(ring: usize) -> Self {
        Self {
            seq: 0,
            ring: VecDeque::new(),
            cap: ring.max(1),
            published: BTreeMap::new(),
        }
    }

    pub fn last_seq(&self) -> u64 {
        self.seq
    }

    fn push(&mut self, msg: FeedMsg, out: &mut Vec<FeedMsg>) {
        if self.ring.len() == self.cap {
            self.ring.pop_front();
        }
        self.ring.push_back(msg);
        out.push(msg);
    }

    /// The messages for the market data of one or more applied requests:
    /// each trade, then each touched level whose total changed, with its
    /// total read from `book`.
    pub fn publish(
        &mut self,
        book: &OrderBook,
        trades: &[MdTrade],
        levels: &[(u8, i64)],
    ) -> Vec<FeedMsg> {
        let mut out = Vec::new();
        for t in trades {
            self.seq += 1;
            let msg = FeedMsg::Trade {
                seq: self.seq,
                price: t.price,
                quantity: t.quantity,
                aggressor: t.aggressor,
                match_id: t.match_id,
            };
            self.push(msg, &mut out);
        }
        let mut touched = levels.to_vec();
        touched.sort_unstable();
        touched.dedup();
        for (side, price) in touched {
            let quantity = book.level_quantity(book_side(side), price);
            let last = self.published.get(&(side, price)).copied().unwrap_or(0);
            if quantity == last {
                continue;
            }
            if quantity == 0 {
                self.published.remove(&(side, price));
            } else {
                self.published.insert((side, price), quantity);
            }
            self.seq += 1;
            let msg = FeedMsg::Level {
                seq: self.seq,
                side,
                price,
                quantity,
            };
            self.push(msg, &mut out);
        }
        out
    }

    pub fn heartbeat(&self) -> FeedMsg {
        FeedMsg::Heartbeat { last_seq: self.seq }
    }

    /// The book's levels as they are after the last published message.
    pub fn snapshot(&self, book: &OrderBook) -> Vec<FeedMsg> {
        let mut levels = Vec::new();
        for (code, side) in [(SIDE_BID, Side::Bid), (SIDE_ASK, Side::Ask)] {
            for (price, quantity) in book_levels(book, side) {
                levels.push((code, price, quantity));
            }
        }
        let as_of = self.seq;
        let mut out = vec![FeedMsg::SnapshotStart {
            as_of,
            count: levels.len() as u32,
        }];
        out.extend(
            levels
                .into_iter()
                .enumerate()
                .map(|(i, (side, price, quantity))| FeedMsg::SnapshotLevel {
                    as_of,
                    index: i as u32,
                    side,
                    price,
                    quantity,
                }),
        );
        out
    }

    /// The answer to a request: the messages asked for if all are still
    /// held, otherwise a snapshot.
    pub fn on_request(&self, req: FeedRequest, book: &OrderBook) -> Vec<FeedMsg> {
        match req {
            FeedRequest::Snapshot => self.snapshot(book),
            FeedRequest::Retransmit { from, to } => {
                let to = to.min(self.seq);
                if from > to {
                    // Nothing published in that range.
                    return Vec::new();
                }
                let first = self
                    .ring
                    .front()
                    .and_then(FeedMsg::seq)
                    .unwrap_or(self.seq + 1);
                if from < first {
                    return self.snapshot(book);
                }
                let skip = (from - first) as usize;
                let take = (to - from + 1) as usize;
                self.ring.iter().skip(skip).take(take).copied().collect()
            }
        }
    }
}

/// Timing of the client's recovery.
#[derive(Clone, Copy, Debug)]
pub struct FeedConfig {
    /// Time to wait for an answer before asking again (ms).
    pub retry_after_ms: u64,
    /// Retransmit requests for one gap before asking for a snapshot.
    pub max_retransmits: u32,
    /// Messages held ahead of a gap before asking for a snapshot; the oldest
    /// is dropped when one more arrives.
    pub max_buffer: usize,
    /// Levels of snapshots not yet complete, at most.
    pub max_snapshot_levels: usize,
}

impl Default for FeedConfig {
    fn default() -> Self {
        Self {
            retry_after_ms: 50,
            max_retransmits: 3,
            max_buffer: 10_000,
            max_snapshot_levels: 1_000_000,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FeedStats {
    pub applied: u64,
    pub trades: u64,
    pub duplicates: u64,
    /// Messages with a sequence number no publisher can use.
    pub invalid: u64,
    pub gaps: u64,
    pub retransmit_requests: u64,
    pub snapshot_requests: u64,
    pub snapshots_applied: u64,
    /// Time from detecting each gap to closing it (ms), for the first
    /// [`MAX_RECOVERIES`].
    pub recoveries_ms: Vec<u64>,
}

/// Recovery times a client keeps.
pub const MAX_RECOVERIES: usize = 1 << 16;
/// Snapshots a client puts together at once; the oldest is dropped for one
/// more.
pub const MAX_ASSEMBLIES: usize = 8;

#[derive(Clone, Copy, Debug)]
enum Asked {
    Snapshot,
    Retransmit { to: u64 },
}

#[derive(Clone, Copy, Debug)]
struct Pending {
    asked: Asked,
    since: u64,
    tries: u32,
}

#[derive(Default)]
struct Assembly {
    count: Option<u32>,
    levels: BTreeMap<u32, (u8, i64, u64)>,
}

impl Assembly {
    fn is_complete(&self) -> bool {
        let last = self.levels.last_key_value().map(|(i, _)| *i);
        self.count == Some(self.levels.len() as u32) && last < self.count
    }
}

/// Rebuilds the book from the feed.
pub struct FeedClient {
    cfg: FeedConfig,
    bids: BTreeMap<i64, u64>,
    asks: BTreeMap<i64, u64>,
    /// The next sequence number to apply; 0 before the first snapshot.
    next: u64,
    /// Highest sequence number known to exist.
    known: u64,
    buffer: BTreeMap<u64, FeedMsg>,
    snapshots: BTreeMap<u64, Assembly>,
    pending: Option<Pending>,
    gap_since: Option<u64>,
    stats: FeedStats,
}

impl FeedClient {
    pub fn new(cfg: FeedConfig) -> Self {
        Self {
            cfg,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            next: 0,
            known: 0,
            buffer: BTreeMap::new(),
            snapshots: BTreeMap::new(),
            pending: None,
            gap_since: None,
            stats: FeedStats::default(),
        }
    }

    /// The first request: a snapshot.
    pub fn start(&mut self, now_ms: u64) -> Vec<FeedRequest> {
        self.ask(Asked::Snapshot, now_ms)
    }

    pub fn stats(&self) -> &FeedStats {
        &self.stats
    }

    /// The next sequence number the client will apply (0 before the first
    /// snapshot).
    pub fn next_expected(&self) -> u64 {
        self.next
    }

    /// Up to date with everything known to have been published, nothing
    /// buffered and nothing asked.
    pub fn is_synced(&self) -> bool {
        self.next > 0 && self.known < self.next && self.buffer.is_empty() && self.pending.is_none()
    }

    pub fn levels(&self, side: Side) -> &BTreeMap<i64, u64> {
        match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        }
    }

    pub fn state_hash(&self) -> u64 {
        hash_levels(self.bids.iter(), self.asks.iter())
    }

    fn ask(&mut self, asked: Asked, now_ms: u64) -> Vec<FeedRequest> {
        let tries = match (self.pending, asked) {
            (Some(p), Asked::Retransmit { .. }) => p.tries + 1,
            _ => 1,
        };
        self.pending = Some(Pending {
            asked,
            since: now_ms,
            tries,
        });
        match asked {
            Asked::Snapshot => {
                self.stats.snapshot_requests += 1;
                vec![FeedRequest::Snapshot]
            }
            Asked::Retransmit { to } => {
                self.stats.retransmit_requests += 1;
                vec![FeedRequest::Retransmit {
                    from: self.next,
                    to,
                }]
            }
        }
    }

    fn apply(&mut self, msg: FeedMsg) {
        match msg {
            FeedMsg::Level {
                side,
                price,
                quantity,
                ..
            } => {
                let levels = if side == SIDE_ASK {
                    &mut self.asks
                } else {
                    &mut self.bids
                };
                if quantity == 0 {
                    levels.remove(&price);
                } else {
                    levels.insert(price, quantity);
                }
            }
            FeedMsg::Trade { .. } => self.stats.trades += 1,
            _ => {}
        }
        self.stats.applied += 1;
    }

    fn drain(&mut self) {
        while let Some(msg) = self.buffer.remove(&self.next) {
            self.apply(msg);
            self.next += 1;
        }
    }

    /// Messages held ahead of a gap, and levels of incomplete snapshots.
    pub fn held(&self) -> (usize, usize) {
        let levels = self.snapshots.values().map(|a| a.levels.len()).sum();
        (self.buffer.len(), levels)
    }

    /// Makes room for one more part of the snapshot after `as_of`; `None` if
    /// that snapshot is older than all that are kept.
    fn assembly(&mut self, as_of: u64) -> Option<&mut Assembly> {
        if !self.snapshots.contains_key(&as_of) && self.snapshots.len() == MAX_ASSEMBLIES {
            if self
                .snapshots
                .first_key_value()
                .is_some_and(|(k, _)| *k > as_of)
            {
                return None;
            }
            self.snapshots.pop_first();
        }
        if self.held().1 >= self.cfg.max_snapshot_levels {
            self.snapshots.clear();
        }
        Some(self.snapshots.entry(as_of).or_default())
    }

    pub fn on_msg(&mut self, msg: FeedMsg, now_ms: u64) -> Vec<FeedRequest> {
        let number = match msg {
            FeedMsg::Trade { seq, .. } | FeedMsg::Level { seq, .. } => seq.max(1),
            FeedMsg::Heartbeat { last_seq } => last_seq,
            FeedMsg::SnapshotStart { as_of, .. } | FeedMsg::SnapshotLevel { as_of, .. } => as_of,
        };
        if number == u64::MAX || msg.seq() == Some(0) {
            self.stats.invalid += 1;
            return self.check(now_ms);
        }
        match msg {
            FeedMsg::Trade { seq, .. } | FeedMsg::Level { seq, .. } => {
                self.known = self.known.max(seq);
                // Already applied, or already held: a duplicate.
                let old = self.next > 0 && seq < self.next;
                if old || self.buffer.insert(seq, msg).is_some() {
                    self.stats.duplicates += 1;
                }
                if self.next > 0 {
                    self.drain();
                }
                // Keep the newest: a snapshot replaces the oldest.
                if self.buffer.len() > self.cfg.max_buffer + 1 {
                    self.buffer.pop_first();
                }
            }
            FeedMsg::Heartbeat { last_seq } => self.known = self.known.max(last_seq),
            FeedMsg::SnapshotStart { as_of, count } => {
                if let Some(a) = self.assembly(as_of) {
                    a.count = Some(count);
                }
                self.try_snapshot(as_of);
            }
            FeedMsg::SnapshotLevel {
                as_of,
                index,
                side,
                price,
                quantity,
            } => {
                if let Some(a) = self.assembly(as_of) {
                    a.levels.insert(index, (side, price, quantity));
                }
                self.try_snapshot(as_of);
            }
        }
        self.check(now_ms)
    }

    /// Applies the snapshot taken after `as_of` if it is complete and not
    /// older than the client's book.
    fn try_snapshot(&mut self, as_of: u64) {
        let complete = self
            .snapshots
            .get(&as_of)
            .is_some_and(Assembly::is_complete);
        if !complete {
            return;
        }
        let Some(a) = self.snapshots.remove(&as_of) else {
            return;
        };
        if self.next > 0 && as_of + 1 < self.next {
            return; // older than what the client already has
        }
        self.bids.clear();
        self.asks.clear();
        for (side, price, quantity) in a.levels.into_values() {
            let levels = if side == SIDE_ASK {
                &mut self.asks
            } else {
                &mut self.bids
            };
            levels.insert(price, quantity);
        }
        self.next = as_of + 1;
        self.known = self.known.max(as_of);
        self.buffer = self.buffer.split_off(&self.next);
        self.snapshots = self.snapshots.split_off(&self.next);
        self.stats.snapshots_applied += 1;
        if matches!(
            self.pending,
            Some(Pending {
                asked: Asked::Snapshot,
                ..
            })
        ) {
            self.pending = None;
        }
        self.drain();
    }

    /// Asks for what is missing, if anything, and closes a recovered gap.
    fn check(&mut self, now_ms: u64) -> Vec<FeedRequest> {
        if self.next == 0 {
            return match self.pending {
                None => self.ask(Asked::Snapshot, now_ms),
                Some(_) => Vec::new(),
            };
        }
        if let Some(Pending {
            asked: Asked::Retransmit { to },
            ..
        }) = self.pending
        {
            if self.next > to {
                self.pending = None;
            }
        }
        let missing = !self.buffer.is_empty() || self.known >= self.next;
        if !missing {
            if let Some(t) = self.gap_since.take() {
                if self.stats.recoveries_ms.len() < MAX_RECOVERIES {
                    self.stats.recoveries_ms.push(now_ms.saturating_sub(t));
                }
            }
            if matches!(
                self.pending,
                Some(Pending {
                    asked: Asked::Retransmit { .. },
                    ..
                })
            ) {
                self.pending = None;
            }
            return Vec::new();
        }
        if self.gap_since.is_none() {
            self.gap_since = Some(now_ms);
            self.stats.gaps += 1;
        }
        if self.pending.is_some() {
            return Vec::new();
        }
        if self.buffer.len() > self.cfg.max_buffer {
            return self.ask(Asked::Snapshot, now_ms);
        }
        let to = self
            .buffer
            .keys()
            .next()
            .map_or(self.known, |&first| first - 1);
        self.ask(Asked::Retransmit { to }, now_ms)
    }

    /// Asks again for an answer that has not come.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<FeedRequest> {
        if let Some(p) = self.pending {
            if now_ms.saturating_sub(p.since) >= self.cfg.retry_after_ms {
                return match p.asked {
                    Asked::Snapshot => self.ask(Asked::Snapshot, now_ms),
                    Asked::Retransmit { .. } if p.tries >= self.cfg.max_retransmits => {
                        self.ask(Asked::Snapshot, now_ms)
                    }
                    Asked::Retransmit { .. } => {
                        let to = self
                            .buffer
                            .keys()
                            .next()
                            .map_or(self.known, |&first| first - 1);
                        self.ask(Asked::Retransmit { to }, now_ms)
                    }
                };
            }
            return Vec::new();
        }
        self.check(now_ms)
    }
}
