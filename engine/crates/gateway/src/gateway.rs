//! Sessions of the order-entry protocol, without I/O. The caller (the TCP
//! server, or a simulated network in tests) reports connections, received
//! bytes and the clock; the gateway returns the bytes to send and the
//! connections to close. It owns the matching core, so every request of
//! every client is applied in the order the caller delivers it.
//!
//! Sessions belong to client ids and outlive connections: the server's
//! application reports are numbered per client from 1 and kept, so a client
//! that reconnects receives what it missed; the client's requests are
//! numbered per client from 1, a number below the expected one is a
//! duplicate and ignored, and a number above it ends the session.

use std::collections::{BTreeMap, HashMap};

use crate::exchange::Exchange;
use crate::protocol::{ClientMsg, FrameBuffer, LogoutReason, Report, ServerMsg};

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
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            logon_timeout_ms: 5_000,
            min_heartbeat_ms: 100,
            max_heartbeat_ms: 60_000,
        }
    }
}

struct Session {
    /// The client's next request number.
    next_expected: u64,
    /// Every report sent to this client; report n has number n + 1.
    journal: Vec<Report>,
    conn: Option<ConnId>,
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
}

pub struct Gateway {
    cfg: GatewayConfig,
    exchange: Exchange,
    sessions: HashMap<u32, Session>,
    conns: BTreeMap<ConnId, Conn>,
    stats: GatewayStats,
}

impl Gateway {
    pub fn new(cfg: GatewayConfig, exchange: Exchange) -> Self {
        Self {
            cfg,
            exchange,
            sessions: HashMap::new(),
            conns: BTreeMap::new(),
            stats: GatewayStats::default(),
        }
    }

    pub fn exchange(&self) -> &Exchange {
        &self.exchange
    }

    /// For taking the market data after requests are applied.
    pub fn exchange_mut(&mut self) -> &mut Exchange {
        &mut self.exchange
    }

    pub fn into_exchange(self) -> Exchange {
        self.exchange
    }

    pub fn stats(&self) -> GatewayStats {
        self.stats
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
                Ok(Some(content)) => ClientMsg::decode(&content),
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
                self.send(conn, &ServerMsg::Heartbeat, now_ms, &mut out);
            }
        }
        out
    }

    fn send(&mut self, conn: ConnId, msg: &ServerMsg, now_ms: u64, out: &mut Vec<Output>) {
        if let Some(c) = self.conns.get_mut(&conn) {
            c.last_tx_ms = now_ms;
            out.push(Output::Send(conn, msg.encode()));
        }
    }

    /// Sends a logout with its reason and closes the connection.
    fn logout(&mut self, conn: ConnId, reason: LogoutReason, now_ms: u64, out: &mut Vec<Output>) {
        self.send(conn, &ServerMsg::Logout { reason }, now_ms, out);
        out.push(Output::Close(conn));
        self.on_disconnect(conn);
    }

    fn on_msg(&mut self, conn: ConnId, msg: ClientMsg, now_ms: u64, out: &mut Vec<Output>) {
        let client = self.conns.get(&conn).and_then(|c| c.client);
        match (client, msg) {
            (
                None,
                ClientMsg::Logon {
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
            (Some(_), ClientMsg::Logon { .. }) => {
                self.logout(conn, LogoutReason::BadLogon, now_ms, out)
            }
            (Some(_), ClientMsg::Heartbeat) => {}
            (Some(_), ClientMsg::Logout) => {
                self.logout(conn, LogoutReason::ClientRequest, now_ms, out)
            }
            (Some(id), ClientMsg::App { seq, request }) => {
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
                s.next_expected += 1;
                self.stats.requests += 1;
                for (to, report) in self.exchange.apply(id, request) {
                    self.report(to, report, now_ms, out);
                }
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
        let s = self.sessions.entry(client_id).or_insert(Session {
            next_expected: 1,
            journal: Vec::new(),
            conn: None,
        });
        if s.conn.is_some() {
            return self.logout(conn, LogoutReason::AlreadyLoggedOn, now_ms, out);
        }
        // The client cannot be behind the requests already applied, nor
        // claim reports that were never sent.
        if next_seq < s.next_expected || last_received > s.journal.len() as u64 {
            return self.logout(conn, LogoutReason::BadLogon, now_ms, out);
        }
        s.conn = Some(conn);
        let ack = ServerMsg::LogonAck {
            next_expected: s.next_expected,
            next_seq: s.journal.len() as u64 + 1,
        };
        let replay: Vec<ServerMsg> = s
            .journal
            .iter()
            .enumerate()
            .skip(last_received as usize)
            .map(|(i, &report)| ServerMsg::App {
                seq: i as u64 + 1,
                report,
            })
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
    /// the client is connected.
    fn report(&mut self, client: u32, report: Report, now_ms: u64, out: &mut Vec<Output>) {
        let s = self.sessions.entry(client).or_insert(Session {
            next_expected: 1,
            journal: Vec::new(),
            conn: None,
        });
        s.journal.push(report);
        let msg = ServerMsg::App {
            seq: s.journal.len() as u64,
            report,
        };
        if let Some(conn) = s.conn {
            self.send(conn, &msg, now_ms, out);
        }
    }
}
