//! The simulation's agents as clients of the exchange gateway and its
//! market-data feed.
//!
//! [`NetVenue`] puts the order-entry gateway (`sentinel_gateway::gateway`)
//! and a feed publisher behind the runner's [`Venue`] interface. Every agent,
//! and the seed book, is a client: it logs on with its agent id, sends each
//! action as a numbered request in the protocol's bytes, decodes the reports
//! the gateway sends back, and rebuilds the book from its own feed
//! subscription. The book an agent decides on is built only from what it has
//! received: its own resting orders, from its acknowledgements, fills and
//! cancel acknowledgements, and, at each price, one placeholder order for
//! everyone else holding the feed's total less its own quantity there.
//!
//! Every message travels with a stated one-way latency per agent, in whole
//! microseconds; messages with equal delivery times keep the order in which
//! they were sent. With every latency 0 each message is delivered at once,
//! in that order, and a run reproduces the in-process run.
//!
//! The exchange side (the counterparty of each fill, and what the runner's
//! trust scorer and counts record) is read from the gateway's reports to all
//! clients as they leave the gateway, as an exchange's own drop copy would.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use sentinel_agents::action::AgentAction;
use sentinel_agents::sim::{Fill, MM_ID};
use sentinel_agents::venue::{seen_owners, Venue, VenueEvent, OTHERS_ID};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{AgentId, Order, Side, MAX_ORDER_QUANTITY};
use sentinel_gateway::exchange::Exchange as Core;
use sentinel_gateway::feed::{
    book_hash, FeedClient, FeedConfig, FeedMsg, FeedRequest, Publisher, DEFAULT_RING,
};
use sentinel_gateway::gateway::{Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::{
    ClientMsg, FrameBuffer, Report, Request, ServerMsg, SIDE_ASK, SIDE_BID,
};

/// Clients: the seed book (id 0) and the five agents.
pub const CLIENTS: usize = 6;

/// Order ids of the placeholders in the agents' views: above every agent's.
const PLACEHOLDER_BASE: u64 = 0xFFFF_FF00_0000_0000;

/// Heartbeat cadence of clients and publisher (ms).
const HEARTBEAT_EVERY_MS: u64 = 1_000;

#[derive(Clone, Debug)]
pub struct NetConfig {
    /// One-way latency between each client (by agent id) and the exchange,
    /// in both directions, in microseconds; it applies to its requests, its
    /// reports and its feed.
    pub latency_us: [u64; CLIENTS],
    /// Time the exchange holds its outputs before it sends them, as a
    /// replicated exchange does until a record is committed; `None` sends
    /// them at once.
    pub exchange_delay: Option<ExchangeDelay>,
    /// Heartbeat interval each session asks the gateway for (ms).
    pub heartbeat_ms: u32,
    /// After every poll, compare every agent's view with the exchange's
    /// book; only meaningful with every latency 0.
    pub check_views: bool,
}

impl NetConfig {
    /// Every message delivered at once.
    pub fn sequenced() -> Self {
        Self::with_latency([0; CLIENTS])
    }

    pub fn with_latency(latency_us: [u64; CLIENTS]) -> Self {
        Self {
            latency_us,
            exchange_delay: None,
            heartbeat_ms: 30_000,
            check_views: false,
        }
    }
}

/// A delay for each request the exchange applies: drawn from a table of equally
/// likely values, or read from a measured series. Its reports and market data leave together after that
/// delay, and never before those of an earlier request: a commit covers
/// everything before it.
#[derive(Clone, Debug)]
pub struct ExchangeDelay {
    /// Microseconds; an empty table means no delay.
    pub table_us: Vec<u64>,
    /// `None`: every request draws a value. `Some(step)`: the table is a
    /// series with one value every `step` microseconds, repeated without end;
    /// a request takes the value of its time, so a stall delays the requests
    /// of one stretch of time. The series starts at a drawn place.
    pub step_us: Option<u64>,
    /// Seed of the draws, which use a generator of their own.
    pub seed: u64,
}

/// What the clients and the gateway saw; every count but the first four
/// must be 0 in a correct run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NetStats {
    /// Requests the clients sent, and the gateway's count of requests applied.
    pub requests_sent: u64,
    pub requests_applied: u64,
    pub reports_received: u64,
    pub feed_messages_received: u64,
    /// A report whose number was not the one after the client's last.
    pub report_gaps: u64,
    /// Sessions closed or logged out.
    pub logouts: u64,
    pub gateway_malformed: u64,
    pub gateway_duplicates: u64,
    /// Bytes a client or the exchange side could not decode.
    pub undecodable: u64,
    /// Gaps the feed clients detected.
    pub feed_gaps: u64,
    /// Feed clients whose levels differ from the exchange's book at the end.
    pub feed_mismatches: u64,
    /// View checks run, and those that found a difference.
    pub view_checks: u64,
    pub view_mismatches: u64,
    /// A view that would have crossed, or a level total below the client's
    /// own quantity there.
    pub crossed_views: u64,
    pub negative_others: u64,
    /// Reports and feed messages that came over a [`Wire`] and were not
    /// what this venue's own gateway and publisher said.
    pub wire_differences: u64,
    /// Why the wire failed; the run went on without it.
    pub wire_failure: Option<String>,
}

/// What one request caused, by client.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Caused {
    pub reports: [Vec<Report>; CLIENTS],
    pub feed: [Vec<FeedMsg>; CLIENTS],
}

/// A real exchange behind the venue. Each agent's request goes to it as well
/// as to the venue's own gateway, and what the agents then get is what came
/// back from it: the venue's gateway only says how much there is to wait for
/// and what it should be.
pub trait Wire {
    /// Sends one request and returns what it caused, waiting until every
    /// client has as many reports and feed messages as in `want`.
    fn exchange(&mut self, client: u32, request: Request, want: &Caused) -> Result<Caused, String>;
}

impl NetStats {
    /// True when nothing went wrong.
    pub fn clean(&self) -> bool {
        self.requests_sent == self.requests_applied
            && self.report_gaps == 0
            && self.logouts == 0
            && self.gateway_malformed == 0
            && self.gateway_duplicates == 0
            && self.undecodable == 0
            && self.feed_gaps == 0
            && self.feed_mismatches == 0
            && self.view_mismatches == 0
            && self.crossed_views == 0
            && self.negative_others == 0
            && self.wire_differences == 0
            && self.wire_failure.is_none()
    }
}

enum Msg {
    /// Client bytes arriving at the gateway; `action` is the agent's action
    /// for an application request.
    ToGateway {
        conn: u32,
        bytes: Vec<u8>,
        action: Option<AgentAction>,
    },
    ToClient {
        client: u32,
        bytes: Vec<u8>,
    },
    Feed {
        client: u32,
        bytes: Vec<u8>,
    },
    FeedAsk {
        client: u32,
        req: FeedRequest,
    },
}

/// A price level of a view: side code and price.
type Key = (u8, i64);

struct Client {
    id: u32,
    next_seq: u64,
    last_report: u64,
    frames: FrameBuffer,
    last_tx_ms: u64,
    feed: FeedClient,
    feed_frames: FrameBuffer,
    snapshots_seen: u64,
    /// Orders sent and not yet acknowledged or refused.
    sent: HashMap<u64, (Side, i64, u64)>,
    /// Own resting orders: side, price, quantity left.
    own: BTreeMap<u64, (Side, i64, u64)>,
    own_at: BTreeMap<Key, BTreeSet<u64>>,
    /// Match ids of its own fills, for telling the market maker which trades
    /// were its own.
    own_matches: HashSet<u64>,
    view: OrderBook,
    view_own: BTreeMap<Key, Vec<u64>>,
    placeholders: BTreeMap<Key, Vec<u64>>,
    touched: BTreeSet<Key>,
    full: bool,
    /// The last placeholder id used in the view.
    next_placeholder: u64,
}

fn code(side: Side) -> u8 {
    match side {
        Side::Bid => SIDE_BID,
        Side::Ask => SIDE_ASK,
    }
}

fn side_of(code: u8) -> Side {
    if code == SIDE_BID {
        Side::Bid
    } else {
        Side::Ask
    }
}

/// Decodes the frames of one output of the gateway.
fn decode_server(bytes: &[u8], stats: &mut NetStats) -> Vec<ServerMsg> {
    let mut fb = FrameBuffer::default();
    fb.push(bytes);
    let mut out = Vec::new();
    loop {
        match fb.next_frame() {
            Ok(Some(f)) => match ServerMsg::decode(&f) {
                Ok(m) => out.push(m),
                Err(_) => stats.undecodable += 1,
            },
            Ok(None) => break,
            Err(_) => {
                stats.undecodable += 1;
                break;
            }
        }
    }
    out
}

/// The next value of a SplitMix64 generator.
fn split_mix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub struct NetVenue {
    cfg: NetConfig,
    gateway: Gateway,
    publisher: Publisher,
    clients: Vec<Client>,
    queue: BTreeMap<(u64, u64), Msg>,
    seq: u64,
    now_us: u64,
    last_feed_heartbeat_ms: u64,
    stats: NetStats,
    events: Vec<VenueEvent>,
    /// Outputs of the exchange leave at this time or later.
    release_us: u64,
    delay_state: u64,
    /// Where in its series the exchange delay starts, in microseconds.
    series_start_us: u64,
    wire: Option<Box<dyn Wire>>,
}

impl NetVenue {
    /// A venue whose agents trade on a real exchange behind `wire`. Every
    /// latency must be 0: the time a message takes there is real and the
    /// simulated clock does not know it.
    pub fn on_wire(wire: Box<dyn Wire>) -> Self {
        let mut v = Self::new(NetConfig::sequenced());
        v.wire = Some(wire);
        v
    }

    pub fn new(cfg: NetConfig) -> Self {
        let delay_state = cfg.exchange_delay.as_ref().map_or(0, |d| d.seed);
        let mut v = Self {
            cfg,
            // The agents of a simulation do not confirm their reports.
            gateway: Gateway::new(
                GatewayConfig {
                    max_unconfirmed: usize::MAX,
                    ..GatewayConfig::default()
                },
                Core::new(),
            ),
            publisher: Publisher::new(DEFAULT_RING),
            clients: Vec::with_capacity(CLIENTS),
            queue: BTreeMap::new(),
            seq: 0,
            now_us: 0,
            last_feed_heartbeat_ms: 0,
            stats: NetStats::default(),
            events: Vec::new(),
            release_us: 0,
            delay_state,
            series_start_us: 0,
            wire: None,
        };
        if let Some(d) = &v.cfg.exchange_delay {
            let length = d.table_us.len() as u64 * d.step_us.unwrap_or(0);
            if length > 0 {
                v.series_start_us = split_mix(&mut v.delay_state) % length;
            }
        }
        for id in 0..CLIENTS as u32 {
            v.gateway.on_connect(u64::from(id), 0);
            let mut feed = FeedClient::new(FeedConfig::default());
            let asks = feed.start(0);
            v.clients.push(Client {
                id,
                next_seq: 1,
                last_report: 0,
                frames: FrameBuffer::default(),
                last_tx_ms: 0,
                feed,
                feed_frames: FrameBuffer::default(),
                snapshots_seen: 0,
                sent: HashMap::new(),
                own: BTreeMap::new(),
                own_at: BTreeMap::new(),
                own_matches: HashSet::new(),
                view: OrderBook::new(),
                view_own: BTreeMap::new(),
                placeholders: BTreeMap::new(),
                touched: BTreeSet::new(),
                full: false,
                next_placeholder: 0,
            });
            let logon = ClientMsg::Logon {
                client_id: id,
                next_seq: 1,
                last_received: 0,
                heartbeat_ms: v.cfg.heartbeat_ms,
            };
            v.send_to_gateway(id, logon.encode(), None);
            for req in asks {
                v.at_client(id, Msg::FeedAsk { client: id, req });
            }
        }
        v
    }

    /// What the clients and the gateway saw. Delivers everything still on
    /// the way first and compares each feed client's book with the
    /// exchange's.
    pub fn finish(&mut self) -> NetStats {
        while let Some(t) = self.next_due() {
            drop(self.poll(t));
        }
        let mut s = self.stats.clone();
        let want = book_hash(self.gateway.exchange().book());
        for c in &self.clients {
            s.feed_gaps += c.feed.stats().gaps;
            if c.feed.state_hash() != want {
                s.feed_mismatches += 1;
            }
        }
        let g = self.gateway.stats();
        s.requests_applied = g.requests;
        s.gateway_malformed = g.malformed;
        s.gateway_duplicates = g.duplicates;
        s
    }

    fn latency(&self, client: u32) -> u64 {
        self.cfg.latency_us[client as usize % CLIENTS]
    }

    fn at(&mut self, due: u64, msg: Msg) {
        self.seq += 1;
        self.queue.insert((due, self.seq), msg);
    }

    /// Schedules a message from `client` to the exchange.
    fn at_client(&mut self, client: u32, msg: Msg) {
        let due = self.now_us + self.latency(client);
        self.at(due, msg);
    }

    /// Schedules a message from the exchange to `client`, not before the
    /// outputs that wait for their release.
    fn send_to_client(&mut self, client: u32, msg: Msg) {
        let due = self.now_us.max(self.release_us) + self.latency(client);
        self.at(due, msg);
    }

    /// Sets when the outputs of the request being applied may leave.
    fn hold_outputs(&mut self) {
        let Some(d) = &self.cfg.exchange_delay else {
            return;
        };
        let n = d.table_us.len() as u64;
        if n == 0 {
            return;
        }
        let at = match d.step_us {
            Some(step) => (self.series_start_us + self.now_us) / step.max(1) % n,
            None => split_mix(&mut self.delay_state) % n,
        };
        let delay = d.table_us[at as usize];
        self.release_us = self.release_us.max(self.now_us + delay);
    }

    fn send_to_gateway(&mut self, conn: u32, bytes: Vec<u8>, action: Option<AgentAction>) {
        if let Some(c) = self.clients.get_mut(conn as usize) {
            c.last_tx_ms = self.now_us / 1_000;
        }
        self.at_client(
            conn,
            Msg::ToGateway {
                conn,
                bytes,
                action,
            },
        );
    }

    /// Heartbeats of clients and publisher, and the gateway's and feed
    /// clients' timers.
    fn timers(&mut self) {
        let now_ms = self.now_us / 1_000;
        for id in 0..CLIENTS as u32 {
            if now_ms.saturating_sub(self.clients[id as usize].last_tx_ms) >= HEARTBEAT_EVERY_MS {
                self.send_to_gateway(id, ClientMsg::Heartbeat.encode(), None);
            }
        }
        for out in self.gateway.on_tick(now_ms) {
            self.route(out);
        }
        if now_ms.saturating_sub(self.last_feed_heartbeat_ms) >= HEARTBEAT_EVERY_MS {
            self.last_feed_heartbeat_ms = now_ms;
            let bytes = self.publisher.heartbeat().encode();
            for id in 0..CLIENTS as u32 {
                let msg = Msg::Feed {
                    client: id,
                    bytes: bytes.clone(),
                };
                self.send_to_client(id, msg);
            }
        }
        for id in 0..CLIENTS as u32 {
            let asks = self.clients[id as usize].feed.on_tick(now_ms);
            for req in asks {
                self.at_client(id, Msg::FeedAsk { client: id, req });
            }
        }
    }

    /// Sends one output of the gateway on its way to its client.
    fn route(&mut self, out: Output) {
        match out {
            Output::Send(conn, bytes) => {
                let client = conn as u32;
                self.send_to_client(client, Msg::ToClient { client, bytes });
            }
            Output::Close(_) => self.stats.logouts += 1,
        }
    }

    fn process(&mut self, msg: Msg) {
        match msg {
            Msg::ToGateway {
                conn,
                bytes,
                action,
            } => self.at_gateway(conn, &bytes, action),
            Msg::ToClient { client, bytes } => self.at_client_session(client, &bytes),
            Msg::Feed { client, bytes } => self.at_feed_client(client, &bytes),
            Msg::FeedAsk { client, req } => {
                let answer = self
                    .publisher
                    .on_request(req, self.gateway.exchange().book());
                for m in answer {
                    let bytes = m.encode();
                    self.send_to_client(client, Msg::Feed { client, bytes });
                }
            }
        }
    }

    /// Applies client bytes at the gateway: the exchange-side event of an
    /// agent's action, the reports on their way back, then the market data.
    fn at_gateway(&mut self, conn: u32, bytes: &[u8], action: Option<AgentAction>) {
        if action.is_some() {
            self.hold_outputs();
        }
        let aggressive = match action {
            Some(AgentAction::PlaceOrder(o)) => {
                let book = self.gateway.exchange().book();
                match o.side {
                    Side::Bid => book.best_ask().is_some_and(|p| o.price >= p),
                    Side::Ask => book.best_bid().is_some_and(|p| o.price <= p),
                }
            }
            _ => false,
        };
        let mut outputs = self
            .gateway
            .on_data(u64::from(conn), bytes, self.now_us / 1_000);
        let (trades, levels) = self.gateway.exchange_mut().take_market_data();
        let msgs = if trades.is_empty() && levels.is_empty() {
            Vec::new()
        } else {
            let book = self.gateway.exchange().book();
            self.publisher.publish(book, &trades, &levels)
        };
        let mut feed: [Vec<FeedMsg>; CLIENTS] = std::array::from_fn(|_| msgs.clone());
        if action.is_some() && self.wire.is_some() {
            self.over_the_wire(conn, bytes, &mut outputs, &mut feed);
        }
        if let Some(action) = action {
            let mut reports = Vec::new();
            for out in &outputs {
                if let Output::Send(to, b) = out {
                    for m in decode_server(b, &mut self.stats) {
                        if let ServerMsg::App { report, .. } = m {
                            reports.push((*to as u32, report));
                        }
                    }
                }
            }
            let ev = exchange_event(conn, action, aggressive, &reports);
            self.events.push(ev);
        }
        for out in outputs {
            self.route(out);
        }
        // Message by message, each to every client in turn.
        let most = feed.iter().map(Vec::len).max().unwrap_or(0);
        for i in 0..most {
            for (client, msgs) in (0..).zip(&feed) {
                if let Some(m) = msgs.get(i) {
                    let bytes = m.encode();
                    self.send_to_client(client, Msg::Feed { client, bytes });
                }
            }
        }
    }

    /// Sends the request to the real exchange and puts what it answered in
    /// place of `outputs` and `feed`, counting what differs.
    fn over_the_wire(
        &mut self,
        client: u32,
        bytes: &[u8],
        outputs: &mut Vec<Output>,
        feed: &mut [Vec<FeedMsg>; CLIENTS],
    ) {
        let mut frames = FrameBuffer::default();
        frames.push(bytes);
        let request = match frames
            .next_frame()
            .map(|f| f.map(|f| ClientMsg::decode(&f)))
        {
            Ok(Some(Ok(ClientMsg::App { request, .. }))) => request,
            _ => return,
        };
        let mut want = Caused {
            feed: feed.clone(),
            ..Caused::default()
        };
        let mut sent: Vec<(u64, ServerMsg)> = Vec::new();
        for out in outputs.iter() {
            if let Output::Send(to, b) = out {
                for m in decode_server(b, &mut self.stats) {
                    if let ServerMsg::App { report, .. } = m {
                        want.reports[*to as usize % CLIENTS].push(report);
                    }
                    sent.push((*to, m));
                }
            }
        }
        let Some(wire) = self.wire.as_mut() else {
            return;
        };
        let got = match wire.exchange(client, request, &want) {
            Ok(got) => got,
            Err(why) => {
                self.stats.wire_failure = Some(why);
                self.wire = None;
                return;
            }
        };
        for i in 0..CLIENTS {
            self.stats.wire_differences += differences(&got.reports[i], &want.reports[i]);
            self.stats.wire_differences += differences(&got.feed[i], &want.feed[i]);
        }
        let mut reports = got.reports.map(Vec::into_iter);
        outputs.retain(|o| matches!(o, Output::Close(_)));
        for (to, m) in sent {
            let m = match m {
                ServerMsg::App { seq, .. } => match reports[to as usize % CLIENTS].next() {
                    Some(report) => ServerMsg::App { seq, report },
                    None => continue,
                },
                other => other,
            };
            outputs.push(Output::Send(to, m.encode()));
        }
        *feed = got.feed;
    }

    /// A client's session decodes what the gateway sent it.
    fn at_client_session(&mut self, client: u32, bytes: &[u8]) {
        let Some(c) = self.clients.get_mut(client as usize) else {
            return;
        };
        c.frames.push(bytes);
        loop {
            let frame = match c.frames.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(_) => {
                    self.stats.undecodable += 1;
                    break;
                }
            };
            let msg = match ServerMsg::decode(&frame) {
                Ok(m) => m,
                Err(_) => {
                    self.stats.undecodable += 1;
                    continue;
                }
            };
            match msg {
                ServerMsg::App { seq, report } => {
                    self.stats.reports_received += 1;
                    if seq != c.last_report + 1 {
                        self.stats.report_gaps += 1;
                    }
                    c.last_report = seq;
                    if let Some(ev) = c.on_report(report) {
                        self.events.push(ev);
                    }
                }
                ServerMsg::Logout { .. } => self.stats.logouts += 1,
                ServerMsg::LogonAck { .. } | ServerMsg::Heartbeat => {}
            }
        }
    }

    /// A client's feed subscription decodes what the publisher sent it.
    fn at_feed_client(&mut self, client: u32, bytes: &[u8]) {
        let now_ms = self.now_us / 1_000;
        let Some(c) = self.clients.get_mut(client as usize) else {
            return;
        };
        c.feed_frames.push(bytes);
        let mut asks = Vec::new();
        loop {
            let frame = match c.feed_frames.next_frame() {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(_) => {
                    self.stats.undecodable += 1;
                    break;
                }
            };
            let msg = match FeedMsg::decode(&frame) {
                Ok(m) => m,
                Err(_) => {
                    self.stats.undecodable += 1;
                    continue;
                }
            };
            self.stats.feed_messages_received += 1;
            match msg {
                FeedMsg::Level { side, price, .. } => {
                    c.touched.insert((side, price));
                }
                FeedMsg::Trade {
                    price, match_id, ..
                } if c.id == MM_ID => {
                    let (maker, taker) = seen_owners(c.own_matches.contains(&match_id));
                    self.events.push(VenueEvent::TradeSeen {
                        price,
                        maker,
                        taker,
                    });
                }
                _ => {}
            }
            asks.extend(c.feed.on_msg(msg, now_ms));
            let snapshots = c.feed.stats().snapshots_applied;
            if snapshots != c.snapshots_seen {
                c.snapshots_seen = snapshots;
                c.full = true;
            }
        }
        for req in asks {
            self.at_client(client, Msg::FeedAsk { client, req });
        }
    }

    /// Compares every client's view with the exchange's book.
    fn check_views(&mut self) {
        let book = self.gateway.exchange().book();
        for c in &self.clients {
            self.stats.view_checks += 1;
            if !same_answers(&c.view, book, c.id) || !own_orders_in_view(c) {
                self.stats.view_mismatches += 1;
            }
        }
    }
}

/// Places at which two lists differ, missing entries included.
fn differences<T: PartialEq>(a: &[T], b: &[T]) -> u64 {
    let same = a.iter().zip(b).filter(|(x, y)| x == y).count();
    (a.len().max(b.len()) - same) as u64
}

/// The exchange-side event of one agent action, from every report its
/// request produced.
fn exchange_event(
    agent: u32,
    action: AgentAction,
    aggressive: bool,
    reports: &[(u32, Report)],
) -> VenueEvent {
    match action {
        AgentAction::PlaceOrder(order) => {
            let refused = reports.iter().any(|(to, r)| {
                *to == agent
                    && matches!(r, Report::Reject { cl_ord_id, .. } if *cl_ord_id == order.id)
            });
            if refused {
                return VenueEvent::Rejected { agent, order };
            }
            // The fills of each match, resting order first, in the order
            // the matches were made.
            let mut matches: Vec<(u64, Vec<(u32, Report)>)> = Vec::new();
            for &(to, r) in reports {
                if let Report::Fill { match_id, .. } = r {
                    match matches.iter_mut().find(|(m, _)| *m == match_id) {
                        Some((_, v)) => v.push((to, r)),
                        None => matches.push((match_id, vec![(to, r)])),
                    }
                }
            }
            let mut fills = Vec::with_capacity(matches.len() * 2);
            let mut leaves = order.quantity;
            for (_, mut pair) in matches {
                pair.sort_by_key(|(_, r)| match r {
                    Report::Fill { liquidity, .. } => *liquidity,
                    _ => u8::MAX,
                });
                let owners: Vec<u32> = pair.iter().map(|(to, _)| *to).collect();
                for (i, (to, r)) in pair.iter().enumerate() {
                    if let Report::Fill {
                        cl_ord_id,
                        side,
                        price,
                        quantity,
                        leaves: left,
                        liquidity,
                        ..
                    } = *r
                    {
                        let counterparty = owners.get(1 - i.min(1)).copied().unwrap_or(OTHERS_ID);
                        if liquidity == 1 {
                            leaves = left;
                        }
                        fills.push(Fill {
                            agent_id: *to,
                            order_id: cl_ord_id,
                            side: side_of(side),
                            price,
                            quantity,
                            timestamp: order.timestamp,
                            maker: liquidity == 0,
                            order_done: left == 0,
                            counterparty,
                        });
                    }
                }
            }
            VenueEvent::Placed {
                agent,
                order,
                aggressive,
                fills,
                rests: leaves > 0,
            }
        }
        AgentAction::CancelOrder {
            order_id,
            timestamp,
        } => {
            let found = reports.iter().any(|(to, r)| {
                *to == agent
                    && matches!(r, Report::CancelAck { cl_ord_id, .. } if *cl_ord_id == order_id)
            });
            VenueEvent::Cancelled {
                agent,
                order_id,
                timestamp,
                found,
            }
        }
    }
}

impl Client {
    /// Updates the client's own orders from one of its reports; returns what
    /// the agent learns from it.
    fn on_report(&mut self, report: Report) -> Option<VenueEvent> {
        match report {
            Report::Ack { cl_ord_id, .. } => {
                if let Some((side, price, qty)) = self.sent.remove(&cl_ord_id) {
                    self.own.insert(cl_ord_id, (side, price, qty));
                    let key = (code(side), price);
                    self.own_at.entry(key).or_default().insert(cl_ord_id);
                    self.touched.insert(key);
                }
                None
            }
            Report::Reject { cl_ord_id, .. } => {
                self.sent.remove(&cl_ord_id).map(|_| VenueEvent::OwnReject {
                    agent: self.id,
                    order_id: cl_ord_id,
                })
            }
            Report::Fill {
                cl_ord_id,
                side,
                price,
                quantity,
                leaves,
                liquidity,
                match_id,
                ..
            } => {
                self.own_matches.insert(match_id);
                self.set_left(cl_ord_id, leaves);
                Some(VenueEvent::OwnFill(Fill {
                    agent_id: self.id,
                    order_id: cl_ord_id,
                    side: side_of(side),
                    price,
                    quantity,
                    timestamp: 0,
                    maker: liquidity == 0,
                    order_done: leaves == 0,
                    counterparty: OTHERS_ID,
                }))
            }
            Report::CancelAck { cl_ord_id, .. } => {
                self.set_left(cl_ord_id, 0);
                None
            }
            Report::KillState { .. } | Report::Confirmed { .. } => None,
        }
    }

    /// Sets what is left of an own order; 0 removes it.
    fn set_left(&mut self, cl_ord_id: u64, left: u64) {
        let Some(o) = self.own.get_mut(&cl_ord_id) else {
            return;
        };
        let key = (code(o.0), o.1);
        self.touched.insert(key);
        if left > 0 {
            o.2 = left;
            return;
        }
        self.own.remove(&cl_ord_id);
        if let Some(set) = self.own_at.get_mut(&key) {
            set.remove(&cl_ord_id);
            if set.is_empty() {
                self.own_at.remove(&key);
            }
        }
    }

    /// Brings the view up to date at every touched level (every level after
    /// a snapshot): first everything there is taken out, then the client's
    /// own orders and one placeholder for the rest are put back, so the view
    /// holds no more than its final state at any time and cannot cross.
    fn reconcile(&mut self, stats: &mut NetStats) {
        let keys: Vec<Key> = if self.full {
            let mut all: BTreeSet<Key> = self.touched.clone();
            all.extend(self.placeholders.keys().copied());
            all.extend(self.view_own.keys().copied());
            all.extend(self.own_at.keys().copied());
            for (code, side) in [(SIDE_BID, Side::Bid), (SIDE_ASK, Side::Ask)] {
                all.extend(self.feed.levels(side).keys().map(|&p| (code, p)));
            }
            all.into_iter().collect()
        } else {
            self.touched.iter().copied().collect()
        };
        self.touched.clear();
        self.full = false;
        for key in &keys {
            for id in self.placeholders.remove(key).unwrap_or_default() {
                let _ = self.view.cancel_order(id);
            }
            for id in self.view_own.remove(key).unwrap_or_default() {
                let _ = self.view.cancel_order(id);
            }
        }
        for &key in &keys {
            let side = side_of(key.0);
            let mut own_qty = 0u64;
            let mut ids = Vec::new();
            for &id in self.own_at.get(&key).into_iter().flatten() {
                if let Some(&(_, price, qty)) = self.own.get(&id) {
                    own_qty += qty;
                    ids.push(id);
                    let placed = self.view.add_limit_order(Order {
                        id,
                        agent_id: self.id,
                        side,
                        price,
                        quantity: qty,
                        timestamp: 0,
                    });
                    if placed.map_or(true, |t| !t.is_empty()) {
                        stats.crossed_views += 1;
                    }
                }
            }
            if !ids.is_empty() {
                self.view_own.insert(key, ids);
            }
            let total = self.feed.levels(side).get(&key.1).copied().unwrap_or(0);
            if total < own_qty {
                stats.negative_others += 1;
            }
            let mut others = total.saturating_sub(own_qty);
            let mut holders = Vec::new();
            while others > 0 {
                let qty = others.min(MAX_ORDER_QUANTITY);
                others -= qty;
                self.next_placeholder += 1;
                let id = PLACEHOLDER_BASE + self.next_placeholder;
                let placed = self.view.add_limit_order(Order {
                    id,
                    agent_id: OTHERS_ID,
                    side,
                    price: key.1,
                    quantity: qty,
                    timestamp: 0,
                });
                if placed.map_or(true, |t| !t.is_empty()) {
                    stats.crossed_views += 1;
                }
                holders.push(id);
            }
            if !holders.is_empty() {
                self.placeholders.insert(key, holders);
            }
        }
    }
}

/// Whether `view` answers every query the agents make as `book` does, for
/// agent `me`, and is not crossed.
pub fn same_answers(view: &OrderBook, book: &OrderBook, me: AgentId) -> bool {
    if view.best_bid() != book.best_bid()
        || view.best_ask() != book.best_ask()
        || view.best_bid_excluding(me) != book.best_bid_excluding(me)
        || view.best_ask_excluding(me) != book.best_ask_excluding(me)
    {
        return false;
    }
    if let (Some(b), Some(a)) = (view.best_bid(), view.best_ask()) {
        if b >= a {
            return false;
        }
    }
    for k in 0..=10 {
        for side in [Side::Bid, Side::Ask] {
            if view.depth_within(side, k, Some(me)) != book.depth_within(side, k, Some(me))
                || view.depth_within(side, k, None) != book.depth_within(side, k, None)
            {
                return false;
            }
        }
        let same = |x: Option<f64>, y: Option<f64>| x.map(f64::to_bits) == y.map(f64::to_bits);
        if !same(view.imbalance(k, Some(me)), book.imbalance(k, Some(me)))
            || !same(view.imbalance(k, None), book.imbalance(k, None))
        {
            return false;
        }
    }
    true
}

/// Every own resting order is in the view with what is left of it.
fn own_orders_in_view(c: &Client) -> bool {
    c.own.iter().all(|(&id, &(side, price, qty))| {
        c.view
            .order(id)
            .is_some_and(|o| o.side == side && o.price == price && o.quantity == qty)
    })
}

impl Venue for NetVenue {
    fn view(&self, agent: AgentId) -> &OrderBook {
        match self.clients.get(agent as usize) {
            Some(c) => &c.view,
            None => self.gateway.exchange().book(),
        }
    }

    fn book(&self) -> &OrderBook {
        self.gateway.exchange().book()
    }

    fn submit(&mut self, agent: AgentId, action: AgentAction, now_us: u64) {
        self.now_us = self.now_us.max(now_us);
        let Some(c) = self.clients.get_mut(agent as usize) else {
            return;
        };
        let request = match action {
            AgentAction::PlaceOrder(o) => {
                c.sent.insert(o.id, (o.side, o.price, o.quantity));
                Request::NewOrder {
                    cl_ord_id: o.id,
                    side: code(o.side),
                    price: o.price,
                    quantity: o.quantity,
                }
            }
            AgentAction::CancelOrder { order_id, .. } => Request::Cancel {
                cl_ord_id: order_id,
            },
        };
        let seq = c.next_seq;
        c.next_seq += 1;
        self.stats.requests_sent += 1;
        let bytes = ClientMsg::App { seq, request }.encode();
        self.send_to_gateway(agent, bytes, Some(action));
    }

    fn poll(&mut self, now_us: u64) -> Vec<VenueEvent> {
        self.now_us = self.now_us.max(now_us);
        self.timers();
        while let Some((&(due, _), _)) = self.queue.first_key_value() {
            if due > now_us {
                break;
            }
            let Some((_, msg)) = self.queue.pop_first() else {
                break;
            };
            self.now_us = due;
            self.process(msg);
            let next = self.queue.first_key_value().map(|(&(d, _), _)| d);
            if next != Some(due) {
                for c in self.clients.iter_mut() {
                    if c.full || !c.touched.is_empty() {
                        c.reconcile(&mut self.stats);
                    }
                }
            }
        }
        self.now_us = self.now_us.max(now_us);
        if self.cfg.check_views {
            self.check_views();
        }
        std::mem::take(&mut self.events)
    }

    fn next_due(&self) -> Option<u64> {
        self.queue.first_key_value().map(|(&(d, _), _)| d)
    }
}
