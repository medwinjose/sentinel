//! Observers of a simulated cluster's committed log: a market-data
//! publisher with its subscribers, and divergence-checking replicas with
//! their monitor.
//!
//! Both follow the log in index order, as each record is seen committed
//! by the simulation. The publisher is a gateway that applies each record
//! and publishes the market data it produces; its messages go to the
//! subscribers over a channel of their own that delays, reorders, loses
//! and duplicates messages while the cluster's faults run, and the
//! subscribers' retransmission and snapshot requests go back over it. The
//! replicas receive the records over ordered links with a fixed delay (as
//! the replication module's links are) and report their state hashes at
//! checkpoints to a monitor.
//!
//! Nothing here draws from the cluster's generator or adds events to its
//! queue, so a run gives the same report with or without observers.

use std::collections::BTreeMap;

use sentinel_core::book::OrderBook;

use crate::consensus_sim::Rng;
use crate::exchange::Exchange;
use crate::feed::{book_hash, FeedClient, FeedConfig, FeedMsg, FeedRequest, Publisher};
use crate::gateway::{Gateway, GatewayConfig};
use crate::protocol::content;
use crate::replication::{Action, Event, Fault, FromReplica, Monitor, Replica, ToReplica};
use crate::snapshot::state_hash;
use crate::wal::{encode_record, Record};

/// What to run beside the cluster (both off by default).
#[derive(Clone, Copy, Debug)]
pub struct ObserverConfig {
    /// Feed subscribers (0: no publisher).
    pub subscribers: u32,
    /// Divergence-checking replicas (0: none).
    pub replicas: u32,
    /// Records between two checkpoints of the replicas.
    pub hash_every: u64,
    /// Publisher heartbeat period (ms).
    pub heartbeat_ms: u64,
    /// For tests: replica `.0` applies record `.1` wrongly.
    pub misapply: Option<(u32, u64)>,
    /// For tests: the publisher does not apply record `n`.
    pub skip_record: Option<u64>,
}

impl Default for ObserverConfig {
    fn default() -> Self {
        Self {
            subscribers: 0,
            replicas: 0,
            hash_every: 50,
            heartbeat_ms: 100,
            misapply: None,
            skip_record: None,
        }
    }
}

impl ObserverConfig {
    pub fn on(&self) -> bool {
        self.subscribers > 0 || self.replicas > 0
    }
}

/// What the observers did and found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObserverReport {
    /// Committed records the publisher and replicas were given.
    pub records: u64,
    /// Feed messages sent to subscribers (each copy), lost, duplicated.
    pub feed_sent: u64,
    pub feed_lost: u64,
    pub feed_duplicated: u64,
    /// Sequenced messages a subscriber received after a later one.
    pub feed_reordered: u64,
    /// Requests from subscribers (each copy), and their sum of gaps seen.
    pub feed_requests: u64,
    pub feed_gaps: u64,
    pub snapshots: u64,
    /// Checkpoints agreed, replicas flagged (with the checkpoint), rebuilt.
    pub agreed: u64,
    pub flagged: Vec<(u32, u64)>,
    pub rebuilt: u64,
    /// Time after the cluster's run that the observers needed to settle.
    pub settle_ms: u64,
}

#[derive(Clone, Debug)]
enum Ev {
    /// A feed frame to a subscriber.
    Feed { sub: usize, bytes: Vec<u8> },
    /// A request frame from a subscriber.
    FeedAsk { bytes: Vec<u8> },
    /// Records (or a state) to a replica.
    Records { replica: u32, msg: ToReplica },
    /// A replica's report to the monitor.
    Vote { replica: u32, report: FromReplica },
}

const REPLICA_DELAY_MS: u64 = 2;
const MONITOR_DELAY_MS: u64 = 2;

/// The publisher, the subscribers, the replicas and the monitor.
pub struct Observers {
    cfg: ObserverConfig,
    rng: Rng,
    loss: f64,
    duplicate: f64,
    delay_ms: (u64, u64),
    queue: BTreeMap<(u64, u64), Ev>,
    order: u64,
    /// Index of the last committed record given to the observers.
    applied: u64,
    publisher_gw: Gateway,
    publisher: Publisher,
    subs: Vec<FeedClient>,
    /// Highest sequence number delivered to each subscriber.
    highest: Vec<u64>,
    replicas: BTreeMap<u32, Replica>,
    monitor: Monitor,
    next_heartbeat: u64,
    report: ObserverReport,
    errors: Vec<String>,
    more_errors: u64,
}

impl Observers {
    /// Observers for a run with this seed, gateway configuration and
    /// channel (loss and duplication shares, delay range in ms).
    pub fn new(
        cfg: ObserverConfig,
        seed: u64,
        gw_cfg: GatewayConfig,
        loss: f64,
        duplicate: f64,
        delay_ms: (u64, u64),
    ) -> Self {
        let mut replicas = BTreeMap::new();
        for id in 1..=cfg.replicas {
            let mut r = Replica::new(gw_cfg, cfg.hash_every);
            if let Some((who, at)) = cfg.misapply {
                if who == id {
                    r = r.with_fault(Fault::Misapply { at });
                }
            }
            replicas.insert(id, r);
        }
        let mut o = Self {
            cfg,
            rng: Rng(seed ^ 0x0B5E_47E5_FEED_5EED),
            loss,
            duplicate,
            delay_ms,
            queue: BTreeMap::new(),
            order: 0,
            applied: 0,
            publisher_gw: Gateway::new(gw_cfg, Exchange::new()),
            publisher: Publisher::new(crate::feed::DEFAULT_RING),
            subs: Vec::new(),
            highest: vec![0; cfg.subscribers as usize],
            monitor: Monitor::new(1..=cfg.replicas),
            replicas,
            next_heartbeat: 0,
            report: ObserverReport::default(),
            errors: Vec::new(),
            more_errors: 0,
        };
        for _ in 0..cfg.subscribers {
            o.subs.push(FeedClient::new(FeedConfig::default()));
        }
        for s in 0..o.subs.len() {
            let reqs = o.subs[s].start(0);
            o.requests(0, reqs, true);
        }
        o
    }

    /// Keeps the first errors; counts the rest.
    fn error(&mut self, what: String) {
        if self.errors.len() < 10 {
            self.errors.push(what);
        } else {
            self.more_errors += 1;
        }
    }

    fn at(&mut self, time: u64, ev: Ev) {
        self.order += 1;
        self.queue.insert((time, self.order), ev);
    }

    /// Sends a feed frame (lossy while `faulting`).
    fn lossy(&mut self, now: u64, ev: Ev, faulting: bool) {
        let copies = if faulting && self.rng.chance(self.loss) {
            0
        } else if faulting && self.rng.chance(self.duplicate) {
            2
        } else {
            1
        };
        let to_sub = matches!(ev, Ev::Feed { .. });
        if to_sub {
            self.report.feed_sent += copies;
            match copies {
                0 => self.report.feed_lost += 1,
                2 => self.report.feed_duplicated += 1,
                _ => {}
            }
        } else {
            self.report.feed_requests += copies;
        }
        for _ in 0..copies {
            let delay = self.rng.range(self.delay_ms.0, self.delay_ms.1);
            self.at(now + delay, ev.clone());
        }
    }

    fn requests(&mut self, now: u64, reqs: Vec<FeedRequest>, faulting: bool) {
        for r in reqs {
            self.lossy(now, Ev::FeedAsk { bytes: r.encode() }, faulting);
        }
    }

    fn send_feed(&mut self, now: u64, msgs: &[FeedMsg], faulting: bool) {
        for m in msgs {
            let bytes = m.encode();
            for sub in 0..self.subs.len() {
                self.lossy(
                    now,
                    Ev::Feed {
                        sub,
                        bytes: bytes.clone(),
                    },
                    faulting,
                );
            }
        }
    }

    fn records(committed: &BTreeMap<u64, Record>, from: u64, to: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        for i in from..=to {
            if let Some(r) = committed.get(&i) {
                bytes.extend(encode_record(r));
            }
        }
        bytes
    }

    /// Gives the observers every record committed since the last call and
    /// handles their messages due by `now`.
    pub fn advance(&mut self, now: u64, faulting: bool, committed: &BTreeMap<u64, Record>) {
        let first = self.applied + 1;
        while let Some(r) = committed.get(&(self.applied + 1)).copied() {
            self.applied += 1;
            self.report.records += 1;
            if self.subs.is_empty() {
                continue;
            }
            if let Some(request) = r.request.filter(|_| self.cfg.skip_record != Some(r.seq)) {
                if let Err(why) = self
                    .publisher_gw
                    .apply_logged(r.client, r.client_seq, request)
                {
                    self.error(format!("publisher: record {} does not apply: {why}", r.seq));
                }
            }
            let (trades, levels) = self.publisher_gw.exchange_mut().take_market_data();
            if !trades.is_empty() || !levels.is_empty() {
                let msgs =
                    self.publisher
                        .publish(self.publisher_gw.exchange().book(), &trades, &levels);
                self.send_feed(now, &msgs, faulting);
            }
        }
        if self.applied >= first {
            let bytes = Self::records(committed, first, self.applied);
            let ids: Vec<u32> = self.replicas.keys().copied().collect();
            for replica in ids {
                self.at(
                    now + REPLICA_DELAY_MS,
                    Ev::Records {
                        replica,
                        msg: ToReplica::Records(bytes.clone()),
                    },
                );
            }
        }
        if now >= self.next_heartbeat && !self.subs.is_empty() {
            self.next_heartbeat = now + self.cfg.heartbeat_ms;
            let hb = self.publisher.heartbeat();
            self.send_feed(now, &[hb], faulting);
        }
        for s in 0..self.subs.len() {
            let reqs = self.subs[s].on_tick(now);
            self.requests(now, reqs, faulting);
        }
        while let Some((&(due, _), _)) = self.queue.first_key_value() {
            if due > now {
                break;
            }
            let Some((_, ev)) = self.queue.pop_first() else {
                break;
            };
            self.handle(due, ev, faulting, committed);
        }
    }

    fn handle(&mut self, now: u64, ev: Ev, faulting: bool, committed: &BTreeMap<u64, Record>) {
        match ev {
            Ev::Feed { sub, bytes } => match FeedMsg::decode(content(&bytes)) {
                Ok(msg) => {
                    if let Some(seq) = msg.seq() {
                        if seq < self.highest[sub] {
                            self.report.feed_reordered += 1;
                        }
                        self.highest[sub] = self.highest[sub].max(seq);
                    }
                    let reqs = self.subs[sub].on_msg(msg, now);
                    self.requests(now, reqs, faulting);
                }
                Err(why) => self.error(format!("subscriber {sub}: {why:?}")),
            },
            Ev::FeedAsk { bytes } => match FeedRequest::decode(content(&bytes)) {
                Ok(req) => {
                    if matches!(req, FeedRequest::Snapshot) {
                        self.report.snapshots += 1;
                    }
                    let msgs = self
                        .publisher
                        .on_request(req, self.publisher_gw.exchange().book());
                    // An answer goes to every subscriber, as a multicast
                    // retransmission would; each ignores what it holds.
                    self.send_feed(now, &msgs, faulting);
                }
                Err(why) => self.error(format!("publisher: {why:?}")),
            },
            Ev::Records { replica, msg } => {
                let reports = match self.replicas.get_mut(&replica) {
                    Some(r) => r.on_message(msg),
                    None => Vec::new(),
                };
                for report in reports {
                    self.at(now + MONITOR_DELAY_MS, Ev::Vote { replica, report });
                }
            }
            Ev::Vote { replica, report } => {
                let (actions, events) = self.monitor.on_report(replica, report);
                for e in events {
                    match e {
                        Event::Agreed { .. } => self.report.agreed += 1,
                        Event::Flagged { replica, seq, .. } => {
                            self.report.flagged.push((replica, seq))
                        }
                        Event::Rebuilt { .. } => self.report.rebuilt += 1,
                        Event::NoMajority { seq, .. } => {
                            self.error(format!("no majority at checkpoint {seq}"))
                        }
                        Event::Failed { replica, seq, what } => {
                            self.error(format!("replica {replica} failed at {seq}: {what}"))
                        }
                        Event::Down { replica } | Event::NoSource { replica } => {
                            self.error(format!("replica {replica} down or without a source"))
                        }
                    }
                }
                for a in actions {
                    let (to, msg) = match a {
                        Action::Send(to, msg) => (to, msg),
                        Action::SendLog { to, from } => (
                            to,
                            ToReplica::Records(Self::records(committed, from, self.applied)),
                        ),
                    };
                    self.at(now + REPLICA_DELAY_MS, Ev::Records { replica: to, msg });
                }
            }
        }
    }

    /// Runs the observers on after the cluster's run, with no faults,
    /// until every message is delivered and every subscriber is in step
    /// with the publisher (at most `limit_ms`).
    pub fn settle(&mut self, now: u64, committed: &BTreeMap<u64, Record>, limit_ms: u64) {
        let mut t = now;
        while t < now + limit_ms {
            t += 5;
            self.advance(t, false, committed);
            let last = self.publisher.last_seq();
            let synced = self
                .subs
                .iter()
                .all(|s| s.is_synced() && s.next_expected() == last + 1);
            // Heartbeats keep the queue from ever emptying: wait for the
            // replicas' messages only.
            let replicas_idle = !self
                .queue
                .values()
                .any(|e| matches!(e, Ev::Records { .. } | Ev::Vote { .. }));
            if synced && replicas_idle && t >= now + 2 * self.cfg.heartbeat_ms {
                break;
            }
        }
        self.report.settle_ms = t - now;
        self.report.feed_gaps = self.subs.iter().map(|s| s.stats().gaps).sum();
    }

    /// The checks after `settle`: the publisher has applied the whole
    /// committed log (`commit` records) and its state is `want`; every
    /// subscriber's levels equal `book`; every replica's state is `want`;
    /// no replica was flagged.
    pub fn check(&self, commit: u64, book: &OrderBook, want: u64) -> Vec<String> {
        let mut out = self.errors.clone();
        if self.more_errors > 0 {
            out.push(format!("{} more observer errors", self.more_errors));
        }
        if self.applied != commit {
            out.push(format!(
                "observers were given {} of {commit} committed records",
                self.applied
            ));
        }
        if !self.subs.is_empty() && state_hash(&self.publisher_gw) != want {
            out.push("the publisher's state differs from the committed state".into());
        }
        let book_h = book_hash(book);
        for (i, s) in self.subs.iter().enumerate() {
            if s.state_hash() != book_h {
                out.push(format!(
                    "subscriber {i}'s book differs from the committed state's"
                ));
            }
        }
        for (id, r) in &self.replicas {
            if r.state_hash() != want {
                out.push(format!(
                    "replica {id} (last {}) differs from the committed state",
                    r.last_seq()
                ));
            }
        }
        for (id, seq) in &self.report.flagged {
            out.push(format!("replica {id} flagged at checkpoint {seq}"));
        }
        out
    }

    pub fn report(&self) -> &ObserverReport {
        &self.report
    }
}
