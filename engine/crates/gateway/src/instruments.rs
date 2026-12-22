//! What a gateway server and a node of the replicated sequencer measure
//! about themselves, as `telemetry` series.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::consensus::{Replicated, Role};
use crate::gateway::{GatewayStats, REJECT_REASONS, REPORT_KINDS, REQUEST_KINDS};
use crate::machine::Machine;
use crate::storage::Storage;
use crate::telemetry::{Counter, Gauge, Histogram, Registry, Trace, TraceRing};

/// The series of one gateway server. Requests, reports and trades count
/// from the server's start; what a recovery replays is not counted.
pub struct ServerMetrics {
    requests: [Arc<Counter>; REQUEST_KINDS.len()],
    reports: [Arc<Counter>; REPORT_KINDS.len()],
    rejects: [Arc<Counter>; REJECT_REASONS.len()],
    trades: Arc<Counter>,
    duplicates: Arc<Counter>,
    malformed: Arc<Counter>,
    pub connections: Arc<Gauge>,
    pub subscribers: Arc<Gauge>,
    pub inbound: Arc<Gauge>,
    pub feed_published: Arc<Counter>,
    pub feed_sent: Arc<Counter>,
    pub feed_dropped: Arc<Counter>,
    pub feed_answers: Arc<Counter>,
    pub feed_closed: Arc<Counter>,
    pub log_records: Arc<Counter>,
    pub log_syncs: Arc<Counter>,
    stages: [Arc<Histogram>; 5],
    shown: GatewayStats,
}

/// The stages of `sentinel_gateway_stage_seconds`.
#[derive(Clone, Copy, Debug)]
pub enum Stage {
    Queue = 0,
    Apply = 1,
    Log = 2,
    Send = 3,
    Total = 4,
}

impl ServerMetrics {
    pub fn new(r: &mut Registry) -> Self {
        Self {
            requests: r.counters(
                "sentinel_gateway_requests_total",
                "Requests applied, by kind.",
                "kind",
                REQUEST_KINDS,
            ),
            reports: r.counters(
                "sentinel_gateway_reports_total",
                "Reports produced, by kind.",
                "kind",
                REPORT_KINDS,
            ),
            rejects: r.counters(
                "sentinel_gateway_rejects_total",
                "Requests rejected, by reason.",
                "reason",
                REJECT_REASONS,
            ),
            trades: r.counter("sentinel_gateway_trades_total", "Trades matched."),
            duplicates: r.counter(
                "sentinel_gateway_duplicate_requests_total",
                "Requests ignored because they were applied before.",
            ),
            malformed: r.counter(
                "sentinel_gateway_malformed_total",
                "Connections closed for bytes that are not a message.",
            ),
            connections: r.gauge(
                "sentinel_gateway_connections",
                "Open order-entry connections.",
            ),
            subscribers: r.gauge("sentinel_gateway_feed_subscribers", "Open feed connections."),
            inbound: r.gauge(
                "sentinel_gateway_inbound_queue",
                "Events waiting for the core thread.",
            ),
            feed_published: r.counter(
                "sentinel_gateway_feed_published_total",
                "Market-data messages published (trades and levels).",
            ),
            feed_sent: r.counter(
                "sentinel_gateway_feed_queued_total",
                "Market-data messages and heartbeats queued for a subscriber, over all subscribers.",
            ),
            feed_dropped: r.counter(
                "sentinel_gateway_feed_dropped_total",
                "Market-data messages and heartbeats dropped because a subscriber's queue was full.",
            ),
            feed_answers: r.counter(
                "sentinel_gateway_feed_answers_total",
                "Snapshots and retransmissions queued for a subscriber.",
            ),
            feed_closed: r.counter(
                "sentinel_gateway_feed_overrun_total",
                "Subscribers closed because too many answers were waiting.",
            ),
            log_records: r.counter(
                "sentinel_gateway_log_records_total",
                "Records appended to the write-ahead log.",
            ),
            log_syncs: r.counter(
                "sentinel_gateway_log_syncs_total",
                "Syncs of the write-ahead log.",
            ),
            stages: r.histograms(
                "sentinel_gateway_stage_seconds",
                "Time of each batch of received bytes that applied a request: waiting for the \
                 core, being applied, logged, its outputs written, and all of it.",
                "stage",
                ["queue", "apply", "log", "send", "total"],
            ),
            shown: GatewayStats::default(),
        }
    }

    pub fn stage(&self, stage: Stage, d: Duration) {
        if let Some(h) = self.stages.get(stage as usize) {
            h.observe(d);
        }
    }

    /// Shows the gateway's own counts.
    pub fn show(&mut self, s: GatewayStats) {
        if s == self.shown {
            return;
        }
        self.shown = s;
        let all = self
            .requests
            .iter()
            .zip(s.by_request)
            .chain(self.reports.iter().zip(s.by_report))
            .chain(self.rejects.iter().zip(s.by_reason));
        for (c, n) in all {
            c.set(n);
        }
        self.trades.set(s.trades);
        self.duplicates.set(s.duplicates);
        self.malformed.set(s.malformed);
    }
}

/// The series of one node of the replicated sequencer.
pub struct NodeMetrics {
    leader: Arc<Gauge>,
    term: Arc<Gauge>,
    last: Arc<Gauge>,
    durable: Arc<Gauge>,
    commit: Arc<Gauge>,
    applied: Arc<Gauge>,
    held: Arc<Gauge>,
    pub inbound: Arc<Gauge>,
    lag: Vec<(u32, Arc<Gauge>)>,
    elections: Arc<Counter>,
    won: Arc<Counter>,
    lost: Arc<Counter>,
    snapshots: Arc<Counter>,
    installs_sent: Arc<Counter>,
    installs_taken: Arc<Counter>,
    pub messages_sent: Arc<Counter>,
    pub messages_dropped: Arc<Counter>,
    pub step: Arc<Histogram>,
    pub queue: Arc<Histogram>,
    pub sync: Arc<Histogram>,
    pub commit_wait: Arc<Histogram>,
    pub total: Arc<Histogram>,
}

impl NodeMetrics {
    pub fn new(r: &mut Registry, others: &[u32]) -> Self {
        Self {
            leader: r.gauge("sentinel_node_leader", "1 while the node leads its term."),
            term: r.gauge("sentinel_node_term", "The node's term."),
            last: r.gauge("sentinel_node_last_index", "The log's last record."),
            durable: r.gauge("sentinel_node_durable_index", "The last durable record."),
            commit: r.gauge("sentinel_node_commit_index", "The last committed record."),
            applied: r.gauge("sentinel_node_applied_index", "The last applied record."),
            held: r.gauge(
                "sentinel_node_held_outputs",
                "Client outputs waiting for a commit.",
            ),
            inbound: r.gauge(
                "sentinel_node_inbound_queue",
                "Events waiting for the core thread.",
            ),
            lag: r.gauges(
                "sentinel_node_follower_lag",
                "Records of the leader's log a follower has not acknowledged (0 on a follower).",
                "follower",
                others,
            ),
            elections: r.counter("sentinel_node_elections_total", "Elections started."),
            won: r.counter("sentinel_node_leaderships_won_total", "Terms led."),
            lost: r.counter(
                "sentinel_node_leaderships_lost_total",
                "Terms led and lost to a later one.",
            ),
            snapshots: r.counter("sentinel_node_snapshots_total", "Snapshots written."),
            installs_sent: r.counter(
                "sentinel_node_installs_sent_total",
                "Snapshots sent to followers.",
            ),
            installs_taken: r.counter(
                "sentinel_node_installs_taken_total",
                "Snapshots taken over from a leader.",
            ),
            messages_sent: r.counter(
                "sentinel_node_messages_sent_total",
                "Messages queued for other nodes.",
            ),
            messages_dropped: r.counter(
                "sentinel_node_messages_dropped_total",
                "Messages dropped because a node's queue was full.",
            ),
            step: r.histogram(
                "sentinel_node_step_seconds",
                "Time of the core thread for one event, its timers and its outputs.",
            ),
            queue: r.histogram(
                "sentinel_node_queue_seconds",
                "Time of an event waiting for the core thread.",
            ),
            sync: r.histogram(
                "sentinel_node_sync_seconds",
                "Time of a log sync on the sync thread.",
            ),
            commit_wait: r.histogram(
                "sentinel_node_commit_seconds",
                "On the leader, from appending a batch of requests to its commit.",
            ),
            total: r.histogram(
                "sentinel_node_request_seconds",
                "On the leader, from receiving a batch of requests to writing its reports.",
            ),
        }
    }

    pub fn show<S: Storage, M: Machine>(&self, node: &Replicated<S, M>) {
        let leads = node.role() == Role::Leader;
        self.leader.set(u64::from(leads));
        self.term.set(node.term());
        self.last.set(node.last_index());
        self.durable.set(node.durable_index());
        self.commit.set(node.commit_index());
        self.applied.set(node.applied_index());
        self.held.set(node.held_outputs() as u64);
        for (id, g) in &self.lag {
            g.set(node.follower_lag(*id));
        }
        let s = node.stats();
        self.elections.set(s.elections);
        self.won.set(s.won);
        self.lost.set(s.lost);
        self.snapshots.set(s.snapshots);
        self.installs_sent.set(s.installs_sent);
        self.installs_taken.set(s.installs_taken);
    }
}

/// Follows the requests of a leading node from their arrival to their
/// commit and answer.
#[derive(Default)]
pub struct Waiting {
    /// Per batch: its last index, when it arrived and was appended.
    batches: VecDeque<(u64, Instant, Instant)>,
    /// Batches committed in this step, whose reports are being written.
    answering: Vec<Instant>,
}

impl Waiting {
    /// After the node handled an event (received at `arrived`) at `at`, and
    /// before its outputs are written.
    pub fn step<S: Storage, M: Machine>(
        &mut self,
        node: &Replicated<S, M>,
        before: u64,
        arrived: Option<Instant>,
        at: Instant,
        m: &NodeMetrics,
    ) {
        if node.role() != Role::Leader {
            self.batches.clear();
            return;
        }
        if let Some(t) = arrived.filter(|_| node.last_index() > before) {
            self.batches.push_back((node.last_index(), t, at));
        }
        while let Some(&(index, t, appended)) = self.batches.front() {
            if index > node.commit_index() {
                break;
            }
            m.commit_wait.observe(at.duration_since(appended));
            self.answering.push(t);
            self.batches.pop_front();
        }
    }

    /// The step's outputs are written.
    pub fn written(&mut self, at: Instant, m: &NodeMetrics) {
        for t in self.answering.drain(..) {
            m.total.observe(at.duration_since(t));
        }
    }
}

/// Keeps the times of every `every`th record.
pub struct Tracer {
    every: u64,
    /// The start of the clock the process's nodes share.
    clock: Instant,
    ring: Arc<TraceRing>,
    open: VecDeque<Trace>,
    seen: u64,
}

impl Tracer {
    pub fn new(every: u64, clock: Instant, ring: Arc<TraceRing>) -> Self {
        Self {
            every: every.max(1),
            clock,
            ring,
            open: VecDeque::new(),
            seen: 0,
        }
    }

    fn us(&self, t: Instant) -> u64 {
        t.duration_since(self.clock).as_micros() as u64
    }

    /// After the node handled an event (client bytes received at `arrived`)
    /// at `at`, and before anything it decided leaves it.
    pub fn step<S: Storage, M: Machine>(
        &mut self,
        node: &Replicated<S, M>,
        arrived: Option<Instant>,
        at: Instant,
    ) {
        let at = self.us(at);
        let leads = node.role() == Role::Leader;
        // Records that were replaced, or whose node changed its role, are
        // not followed further.
        let mut seen = self.seen.min(node.last_index());
        self.open.retain(|t| {
            let same = t.index <= node.last_index()
                && node.record(t.index).is_none_or(|r| r.term == t.term);
            if !same {
                seen = seen.min(t.index - 1);
            }
            same && t.leader == leads
        });
        let first = seen + 1;
        self.seen = node.last_index();
        let next = first.div_ceil(self.every) * self.every;
        for index in (next..=self.seen).step_by(self.every as usize) {
            // Only requests: a leader's empty record has no client.
            let Some(r) = node.record(index).filter(|r| r.request.is_some()) else {
                continue;
            };
            self.open.push_back(Trace {
                index,
                term: r.term,
                leader: leads,
                received: arrived.filter(|_| leads).map(|t| self.us(t)),
                appended: at,
                durable: None,
                committed: None,
                applied: leads.then_some(at),
                replied: None,
            });
        }
        let (durable, commit, applied) = (
            node.durable_index(),
            node.commit_index(),
            node.applied_index(),
        );
        for t in &mut self.open {
            let reach = |done: &mut Option<u64>, index: u64| {
                if done.is_none() && index >= t.index {
                    *done = Some(at);
                }
            };
            reach(&mut t.durable, durable);
            reach(&mut t.committed, commit);
            reach(&mut t.applied, applied);
        }
        self.close();
    }

    /// Outputs that show the state after `index` were written at `at`.
    pub fn replied(&mut self, index: u64, at: Instant) {
        let at = self.us(at);
        for t in &mut self.open {
            if t.leader && t.replied.is_none() && t.index <= index {
                t.replied = Some(at);
            }
        }
        self.close();
    }

    /// Hands over the traces that are complete, in order of their index.
    fn close(&mut self) {
        while self.open.front().is_some_and(|t| {
            t.durable.is_some()
                && t.committed.is_some()
                && t.applied.is_some()
                && (t.replied.is_some() || !t.leader)
        }) {
            if let Some(t) = self.open.pop_front() {
                self.ring.push(t);
            }
        }
    }
}
