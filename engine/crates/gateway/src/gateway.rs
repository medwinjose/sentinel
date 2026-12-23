//! Sessions of the order-entry protocol, without I/O. The caller (the TCP
//! server, or a simulated network in tests) reports connections, received
//! bytes and the clock; the gateway returns the bytes to send and the
//! connections to close. It owns the matching core (or another
//! [`Machine`]), so every request of
//! every client is applied in the order the caller delivers it.
//!
//! Sessions belong to client ids and outlive connections: the server's
//! application reports are numbered per client from 1 and kept, so a client
//! that reconnects receives what it missed; the client's requests are
//! numbered per client from 1, a number below the expected one is a
//! duplicate and ignored, and a number above it ends the session.
//!
//! A client confirms the reports it has stored with a numbered request of its
//! own, and they are forgotten when that request is applied, at the same
//! point of the log on every replica. A client with
//! `GatewayConfig::max_unconfirmed` reports unconfirmed can only confirm; its
//! resting orders go on filling, and at twice that number the oldest reports
//! are forgotten. A logon that asks for a forgotten report is refused with the
//! number of the oldest one kept.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::exchange::Exchange;
use crate::machine::{Machine, Wire};
use crate::protocol::{
    content, ClientMessage, FrameBuffer, LogoutReason, Report, Request, ServerMessage,
};
use crate::risk::RiskConfig;
use crate::snapshot::{Dec, DecResult, Enc, MAX_COUNTER};

pub type ConnId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    Send(ConnId, Vec<u8>),
    Close(ConnId),
}

#[derive(Clone, Copy, Debug)]
pub struct GatewayConfig {
    /// A connection must log on within this time, in ms.
    pub logon_timeout_ms: u64,
    /// The heartbeat intervals a client may ask for, in ms.
    pub min_heartbeat_ms: u32,
    pub max_heartbeat_ms: u32,
    /// Pre-trade risk limits; every check is off by default.
    pub risk: RiskConfig,
    /// Reports a client may leave unconfirmed before its requests are
    /// refused. Part of the state's rules, like the risk limits: every
    /// replica and any recovery must use the same.
    pub max_unconfirmed: usize,
}

/// Default of [`GatewayConfig::max_unconfirmed`].
pub const MAX_UNCONFIRMED: usize = 100_000;

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            logon_timeout_ms: 5_000,
            min_heartbeat_ms: 100,
            max_heartbeat_ms: 60_000,
            risk: RiskConfig::default(),
            max_unconfirmed: MAX_UNCONFIRMED,
        }
    }
}

struct Session<R> {
    /// The client's next request number.
    next_expected: u64,
    /// The reports to this client that it has not confirmed, oldest first.
    journal: VecDeque<R>,
    /// How many came before them; the first one kept has the next number.
    forgotten: u64,
    conn: Option<ConnId>,
}

impl<R> Session<R> {
    fn new() -> Self {
        Self {
            next_expected: 1,
            journal: VecDeque::new(),
            forgotten: 0,
            conn: None,
        }
    }

    /// The number of the last report.
    fn last_report(&self) -> u64 {
        self.forgotten + self.journal.len() as u64
    }

    /// Forgets the reports up to number `through`, as far as they exist.
    fn forget(&mut self, through: u64) {
        while self.forgotten < through && self.journal.pop_front().is_some() {
            self.forgotten += 1;
        }
    }
}

struct Conn {
    frames: FrameBuffer,
    client: Option<u32>,
    heartbeat_ms: u64,
    opened_ms: u64,
    last_rx_ms: u64,
    last_tx_ms: u64,
}

/// Counters of what the gateway has seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GatewayStats {
    pub requests: u64,
    pub duplicates: u64,
    pub replayed: u64,
    pub malformed: u64,
    /// Requests applied, in the order of [`REQUEST_KINDS`].
    pub by_request: [u64; REQUEST_KINDS.len()],
    /// Reports produced, in the order of [`REPORT_KINDS`], also those of
    /// clients that are not connected.
    pub by_report: [u64; REPORT_KINDS.len()],
    /// Rejects, in the order of [`REJECT_REASONS`].
    pub by_reason: [u64; REJECT_REASONS.len()],
    pub trades: u64,
}

pub const REQUEST_KINDS: [&str; 6] = [
    "new_order",
    "cancel",
    "replace",
    "kill",
    "resume",
    "confirm",
];
pub const REPORT_KINDS: [&str; 6] = [
    "ack",
    "reject",
    "fill",
    "cancel_ack",
    "kill_state",
    "confirmed",
];
/// By reason code, from 1.
pub const REJECT_REASONS: [&str; 14] = [
    "invalid_price",
    "invalid_quantity",
    "invalid_side",
    "duplicate_client_order_id",
    "unknown_client_order_id",
    "rate_limit",
    "order_too_large",
    "notional_too_large",
    "price_collar",
    "position_limit",
    "open_notional_limit",
    "kill_switch_active",
    "not_permitted",
    "order_id_too_old",
];

impl GatewayStats {
    pub(crate) fn count_request(&mut self, r: &Request) {
        self.requests += 1;
        let i = match r {
            Request::NewOrder { .. } => 0,
            Request::Cancel { .. } => 1,
            Request::Replace { .. } => 2,
            Request::Kill { .. } => 3,
            Request::Resume { .. } => 4,
            Request::Confirm { .. } => 5,
        };
        self.by_request[i] += 1;
    }

    pub(crate) fn count_report(&mut self, r: &Report) {
        let i = match r {
            Report::Ack { .. } => 0,
            Report::Reject { reason, .. } => {
                if let Some(n) = self.by_reason.get_mut(*reason as usize - 1) {
                    *n += 1;
                }
                1
            }
            Report::Fill { liquidity, .. } => {
                // Each trade has one fill of the resting order.
                self.trades += u64::from(*liquidity == 0);
                2
            }
            Report::CancelAck { .. } => 3,
            Report::KillState { .. } => 4,
            Report::Confirmed { .. } => 5,
        };
        self.by_report[i] += 1;
    }
}

/// The sessions in front of the exchange.
pub type Gateway = Sessions<Exchange>;

pub struct Sessions<M: Machine> {
    cfg: GatewayConfig,
    machine: M,
    sessions: HashMap<u32, Session<M::Report>>,
    conns: BTreeMap<ConnId, Conn>,
    stats: GatewayStats,
    /// Requests applied since the last `take_applied` (client, the client's
    /// sequence number, request), when recording for the log is on.
    applied: Option<Vec<(u32, u64, M::Request)>>,
}

impl Gateway {
    pub fn new(cfg: GatewayConfig, mut exchange: Exchange) -> Self {
        exchange.set_risk(cfg.risk);
        Self::with(cfg, exchange)
    }

    pub fn exchange(&self) -> &Exchange {
        &self.machine
    }

    /// For taking the market data after requests are applied.
    pub fn exchange_mut(&mut self) -> &mut Exchange {
        &mut self.machine
    }

    pub fn into_exchange(self) -> Exchange {
        self.machine
    }
}

impl<M: Machine> Sessions<M> {
    /// A new machine with no sessions.
    pub fn start(cfg: GatewayConfig) -> Self {
        Self::with(cfg, M::start(&cfg))
    }

    fn with(cfg: GatewayConfig, machine: M) -> Self {
        Self {
            cfg,
            machine,
            sessions: HashMap::new(),
            conns: BTreeMap::new(),
            stats: GatewayStats::default(),
            applied: None,
        }
    }

    /// Records every applied request for the write-ahead log.
    pub fn record_applied(&mut self) {
        if self.applied.is_none() {
            self.applied = Some(Vec::new());
        }
    }

    /// The requests applied since the last call, in order.
    pub fn take_applied(&mut self) -> Vec<(u32, u64, M::Request)> {
        self.applied
            .as_mut()
            .map(std::mem::take)
            .unwrap_or_default()
    }

    /// Applies a request read back from the log, as if it had arrived from a
    /// connected client: the session's request number advances and its
    /// reports are journaled. Fails if `client_seq` is not the session's next
    /// request number.
    pub fn apply_logged(
        &mut self,
        client: u32,
        client_seq: u64,
        request: M::Request,
    ) -> Result<(), &'static str> {
        let s = self.sessions.entry(client).or_insert_with(Session::new);
        if client_seq != s.next_expected {
            return Err("request number out of order for its session");
        }
        let mut out = Vec::new();
        self.apply_request(client, request, 0, &mut out);
        Ok(())
    }

    /// None for a machine whose clients cannot confirm.
    fn max_unconfirmed(&self) -> usize {
        match M::Request::confirm(0) {
            Some(_) => self.cfg.max_unconfirmed,
            None => usize::MAX,
        }
    }

    fn apply_request(
        &mut self,
        client: u32,
        request: M::Request,
        now_ms: u64,
        out: &mut Vec<Output>,
    ) {
        let Some(s) = self.sessions.get_mut(&client) else {
            return;
        };
        let client_seq = s.next_expected;
        s.next_expected += 1;
        M::count_request(&mut self.stats, &request);
        if let Some(applied) = self.applied.as_mut() {
            applied.push((client, client_seq, request));
        }
        if let Some(through) = request.confirms() {
            s.forget(through);
            if let Some(report) = M::Report::confirmed(s.forgotten, client_seq) {
                M::count_report(&mut self.stats, &report);
                self.report(client, report, now_ms, out);
            }
            return;
        }
        for (to, report) in self.machine.apply(client, request) {
            M::count_report(&mut self.stats, &report);
            self.report(to, report, now_ms, out);
        }
    }

    /// The canonical encoding of the state a restart must keep: the
    /// matching core's (see `Exchange`) and, per client in ascending order,
    /// the next expected request number, the number of forgotten reports and
    /// the reports kept. Connections
    /// and counters are not part of it.
    pub fn encode_state(&self) -> Vec<u8> {
        let mut e = Enc::default();
        self.machine.encode(&mut e);
        // A session with no request and no report is what a logon alone
        // leaves; it is equivalent to no session and is left out.
        let mut clients: Vec<&u32> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.next_expected > 1 || s.last_report() > 0)
            .map(|(id, _)| id)
            .collect();
        clients.sort_unstable();
        e.u64(clients.len() as u64);
        for id in clients {
            let Some(s) = self.sessions.get(id) else {
                continue;
            };
            e.u32(*id);
            e.u64(s.next_expected);
            e.u64(s.forgotten);
            e.u64(s.journal.len() as u64);
            for (i, &report) in s.journal.iter().enumerate() {
                let frame = ServerMessage::App {
                    seq: s.forgotten + i as u64 + 1,
                    report,
                }
                .encode();
                let c = content(&frame);
                e.u8(c.len() as u8);
                e.bytes(c);
            }
        }
        e.0
    }

    /// A gateway with no connections in the state [`encode_state`]
    /// (Self::encode_state) wrote.
    pub fn decode_state(cfg: GatewayConfig, bytes: &[u8]) -> DecResult<Self> {
        let mut d = Dec(bytes);
        let machine = M::decode(&mut d, &cfg)?;
        let mut gw = Self::with(cfg, machine);
        let n = d.count(28)?;
        let mut prev = None;
        for _ in 0..n {
            let id = d.u32()?;
            if prev.is_some_and(|p| p >= id) {
                return Err("sessions not in ascending order");
            }
            prev = Some(id);
            let next_expected = d.u64()?;
            if !(1..=MAX_COUNTER).contains(&next_expected) {
                return Err("request number out of range");
            }
            let forgotten = d.u64()?;
            if forgotten > MAX_COUNTER {
                return Err("report number out of range");
            }
            let len = d.count(3)?;
            let mut journal = VecDeque::with_capacity(len);
            for i in 0..len {
                let size = usize::from(d.u8()?);
                let report = match ServerMessage::decode(d.take(size)?) {
                    Ok(ServerMessage::App { seq, report }) if seq == forgotten + i as u64 + 1 => {
                        report
                    }
                    _ => return Err("bad report in a journal"),
                };
                journal.push_back(report);
            }
            gw.sessions.insert(
                id,
                Session {
                    next_expected,
                    journal,
                    forgotten,
                    conn: None,
                },
            );
        }
        d.done()?;
        // Orders out of priority order, blank entries: one state, one encoding.
        if gw.encode_state() != bytes {
            return Err("state not in its canonical form");
        }
        Ok(gw)
    }

    pub fn machine(&self) -> &M {
        &self.machine
    }

    pub fn machine_mut(&mut self) -> &mut M {
        &mut self.machine
    }

    pub fn stats(&self) -> GatewayStats {
        self.stats
    }

    /// Starts the counts again (after a recovery's replay).
    pub fn clear_stats(&mut self) {
        self.stats = GatewayStats::default();
    }

    /// A client's reports after number `after`, with their numbers, as far
    /// as they are kept; none for a client with no session.
    pub fn reports_after(
        &self,
        client: u32,
        after: u64,
    ) -> impl Iterator<Item = (u64, M::Report)> + '_ {
        self.sessions.get(&client).into_iter().flat_map(move |s| {
            let first = after.max(s.forgotten);
            let kept = s.journal.iter().skip((first - s.forgotten) as usize);
            (first + 1..).zip(kept.copied())
        })
    }

    /// Every report kept for a client, oldest first.
    pub fn journal(&self, client: u32) -> Vec<M::Report> {
        self.reports_after(client, 0).map(|(_, r)| r).collect()
    }

    /// A client's session: the next request number it expects and the
    /// number of its last report.
    pub fn session(&self, client: u32) -> Option<(u64, u64)> {
        self.sessions
            .get(&client)
            .map(|s| (s.next_expected, s.last_report()))
    }

    /// How many of a client's reports are forgotten.
    pub fn forgotten(&self, client: u32) -> u64 {
        self.sessions.get(&client).map_or(0, |s| s.forgotten)
    }

    /// Number of open connections.
    pub fn connections(&self) -> usize {
        self.conns.len()
    }

    pub fn on_connect(&mut self, conn: ConnId, now_ms: u64) {
        self.conns.insert(
            conn,
            Conn {
                frames: FrameBuffer::default(),
                client: None,
                heartbeat_ms: 0,
                opened_ms: now_ms,
                last_rx_ms: now_ms,
                last_tx_ms: now_ms,
            },
        );
    }

    /// The connection is gone (closed by the peer or by the caller).
    pub fn on_disconnect(&mut self, conn: ConnId) {
        if let Some(c) = self.conns.remove(&conn) {
            if let Some(s) = c.client.and_then(|id| self.sessions.get_mut(&id)) {
                if s.conn == Some(conn) {
                    s.conn = None;
                }
            }
        }
    }

    pub fn on_data(&mut self, conn: ConnId, bytes: &[u8], now_ms: u64) -> Vec<Output> {
        let mut out = Vec::new();
        let Some(c) = self.conns.get_mut(&conn) else {
            return out;
        };
        c.frames.push(bytes);
        c.last_rx_ms = now_ms;
        // A logout removes the connection, which ends the loop.
        while let Some(c) = self.conns.get_mut(&conn) {
            let msg = match c.frames.next_frame() {
                Ok(Some(content)) => ClientMessage::decode(&content),
                Ok(None) => break,
                Err(e) => Err(e),
            };
            match msg {
                Ok(m) => self.on_msg(conn, m, now_ms, &mut out),
                Err(_) => {
                    self.stats.malformed += 1;
                    self.logout(conn, LogoutReason::Malformed, now_ms, &mut out);
                }
            }
        }
        out
    }

    /// Heartbeats and timeouts; call it regularly.
    pub fn on_tick(&mut self, now_ms: u64) -> Vec<Output> {
        let mut out = Vec::new();
        let ids: Vec<ConnId> = self.conns.keys().copied().collect();
        for conn in ids {
            let Some(c) = self.conns.get(&conn) else {
                continue;
            };
            if c.client.is_none() {
                if now_ms.saturating_sub(c.opened_ms) > self.cfg.logon_timeout_ms {
                    self.logout(conn, LogoutReason::LogonRequired, now_ms, &mut out);
                }
                continue;
            }
            if now_ms.saturating_sub(c.last_rx_ms) > 2 * c.heartbeat_ms {
                self.logout(conn, LogoutReason::Timeout, now_ms, &mut out);
            } else if now_ms.saturating_sub(c.last_tx_ms) >= c.heartbeat_ms {
                self.send(conn, &ServerMessage::Heartbeat, now_ms, &mut out);
            }
        }
        out
    }

    fn send(
        &mut self,
        conn: ConnId,
        msg: &ServerMessage<M::Report>,
        now_ms: u64,
        out: &mut Vec<Output>,
    ) {
        if let Some(c) = self.conns.get_mut(&conn) {
            c.last_tx_ms = now_ms;
            out.push(Output::Send(conn, msg.encode()));
        }
    }

    /// Sends a logout with its reason and closes the connection.
    fn logout(&mut self, conn: ConnId, reason: LogoutReason, now_ms: u64, out: &mut Vec<Output>) {
        self.logout_naming(conn, reason, 0, now_ms, out);
    }

    fn logout_naming(
        &mut self,
        conn: ConnId,
        reason: LogoutReason,
        first_report: u64,
        now_ms: u64,
        out: &mut Vec<Output>,
    ) {
        let msg = ServerMessage::Logout {
            reason,
            leader_port: 0,
            first_report,
        };
        self.send(conn, &msg, now_ms, out);
        out.push(Output::Close(conn));
        self.on_disconnect(conn);
    }

    fn on_msg(
        &mut self,
        conn: ConnId,
        msg: ClientMessage<M::Request>,
        now_ms: u64,
        out: &mut Vec<Output>,
    ) {
        let client = self.conns.get(&conn).and_then(|c| c.client);
        match (client, msg) {
            (
                None,
                ClientMessage::Logon {
                    client_id,
                    next_seq,
                    last_received,
                    heartbeat_ms,
                },
            ) => self.logon(
                conn,
                client_id,
                next_seq,
                last_received,
                heartbeat_ms,
                now_ms,
                out,
            ),
            (None, _) => self.logout(conn, LogoutReason::LogonRequired, now_ms, out),
            (Some(_), ClientMessage::Logon { .. }) => {
                self.logout(conn, LogoutReason::BadLogon, now_ms, out)
            }
            (Some(_), ClientMessage::Heartbeat) => {}
            (Some(_), ClientMessage::Logout) => {
                self.logout(conn, LogoutReason::ClientRequest, now_ms, out)
            }
            (Some(id), ClientMessage::App { seq, request }) => {
                let limit = self.max_unconfirmed();
                let Some(s) = self.sessions.get_mut(&id) else {
                    return;
                };
                if seq < s.next_expected {
                    self.stats.duplicates += 1;
                    return;
                }
                if seq > s.next_expected {
                    self.logout(conn, LogoutReason::SequenceGap, now_ms, out);
                    return;
                }
                if s.journal.len() >= limit && request.confirms().is_none() {
                    self.logout(conn, LogoutReason::Unconfirmed, now_ms, out);
                    return;
                }
                self.apply_request(id, request, now_ms, out);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn logon(
        &mut self,
        conn: ConnId,
        client_id: u32,
        next_seq: u64,
        last_received: u64,
        heartbeat_ms: u32,
        now_ms: u64,
        out: &mut Vec<Output>,
    ) {
        if !(self.cfg.min_heartbeat_ms..=self.cfg.max_heartbeat_ms).contains(&heartbeat_ms) {
            return self.logout(conn, LogoutReason::BadLogon, now_ms, out);
        }
        let s = self.sessions.entry(client_id).or_insert_with(Session::new);
        if s.conn.is_some() {
            return self.logout(conn, LogoutReason::AlreadyLoggedOn, now_ms, out);
        }
        // The client cannot be behind the requests already applied, nor
        // claim reports that were never sent.
        if next_seq < s.next_expected || last_received > s.last_report() {
            return self.logout(conn, LogoutReason::BadLogon, now_ms, out);
        }
        if last_received < s.forgotten {
            let first = s.forgotten + 1;
            let why = LogoutReason::ReportsForgotten;
            return self.logout_naming(conn, why, first, now_ms, out);
        }
        s.conn = Some(conn);
        let ack = ServerMessage::LogonAck {
            next_expected: s.next_expected,
            next_seq: s.last_report() + 1,
        };
        let replay: Vec<ServerMessage<M::Report>> = self
            .reports_after(client_id, last_received)
            .map(|(seq, report)| ServerMessage::App { seq, report })
            .collect();
        if let Some(c) = self.conns.get_mut(&conn) {
            c.client = Some(client_id);
            c.heartbeat_ms = u64::from(heartbeat_ms);
        }
        self.send(conn, &ack, now_ms, out);
        self.stats.replayed += replay.len() as u64;
        for m in replay {
            self.send(conn, &m, now_ms, out);
        }
    }

    /// Numbers a report in its client's session, keeps it, and sends it if
    /// the client is connected. At twice the limit of unconfirmed reports the
    /// oldest one is forgotten, connected or not, so that every replica
    /// forgets the same.
    fn report(&mut self, client: u32, report: M::Report, now_ms: u64, out: &mut Vec<Output>) {
        let most = self.max_unconfirmed().saturating_mul(2);
        let s = self.sessions.entry(client).or_insert_with(Session::new);
        s.journal.push_back(report);
        if s.journal.len() > most {
            s.forget(s.forgotten + 1);
        }
        let msg = ServerMessage::App {
            seq: s.last_report(),
            report,
        };
        if let Some(conn) = s.conn {
            self.send(conn, &msg, now_ms, out);
        }
    }
}
