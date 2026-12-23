//! The gateway behind arbitrary connections.

use std::collections::{BTreeMap, BTreeSet};

use arbitrary::Arbitrary;
use sentinel_core::order::Side;
use sentinel_gateway::gateway::{Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::{ClientMsg, FrameBuffer, Request, ServerMsg};
use sentinel_gateway::risk::RiskConfig;

const CLIENTS: u32 = 4;
/// Reports a client may leave unconfirmed when there are limits.
const MOST: usize = 12;

#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum Num {
    Small(u8),
    Edge(u8),
    Any(u64),
}

impl Num {
    pub fn get(self) -> u64 {
        match self {
            Num::Small(v) => u64::from(v),
            Num::Edge(v) if v < 128 => u64::MAX - u64::from(v),
            Num::Edge(v) => (1 << 32) - 64 + u64::from(v - 128),
            Num::Any(v) => v,
        }
    }
}

#[derive(Arbitrary, Debug, Clone, Copy)]
pub enum Req {
    New {
        id: Num,
        side: bool,
        price: i8,
        quantity: Num,
    },
    Wild {
        id: Num,
        side: u8,
        price: i64,
        quantity: Num,
    },
    Cancel {
        id: Num,
    },
    Replace {
        id: Num,
        new: Num,
        price: i8,
        quantity: Num,
    },
    Kill {
        target: u8,
    },
    Resume {
        target: u8,
    },
    Confirm {
        through: Num,
    },
}

impl Req {
    pub fn request(self) -> Request {
        match self {
            Req::New {
                id,
                side,
                price,
                quantity,
            } => Request::NewOrder {
                cl_ord_id: id.get(),
                side: u8::from(side),
                price: 1_000 + i64::from(price),
                quantity: quantity.get(),
            },
            Req::Wild {
                id,
                side,
                price,
                quantity,
            } => Request::NewOrder {
                cl_ord_id: id.get(),
                side,
                price,
                quantity: quantity.get(),
            },
            Req::Cancel { id } => Request::Cancel {
                cl_ord_id: id.get(),
            },
            Req::Replace {
                id,
                new,
                price,
                quantity,
            } => Request::Replace {
                cl_ord_id: id.get(),
                new_cl_ord_id: new.get(),
                price: 1_000 + i64::from(price),
                quantity: quantity.get(),
            },
            Req::Kill { target } => Request::Kill {
                target: u32::from(target) % 6,
            },
            Req::Resume { target } => Request::Resume {
                target: u32::from(target) % 6,
            },
            Req::Confirm { through } => Request::Confirm {
                through: through.get(),
            },
        }
    }
}

#[derive(Arbitrary, Debug)]
pub enum Op {
    Connect {
        conn: u8,
    },
    Disconnect {
        conn: u8,
    },
    /// A logon as a well-behaved client sends it.
    Logon {
        conn: u8,
    },
    WildLogon {
        conn: u8,
        client: u8,
        next: Num,
        last: Num,
        heartbeat: u32,
    },
    /// A request with the number the session expects.
    Request {
        conn: u8,
        req: Req,
    },
    /// The same with any number.
    Numbered {
        conn: u8,
        seq: Num,
        req: Req,
    },
    Bytes {
        conn: u8,
        bytes: Vec<u8>,
    },
    Heartbeat {
        conn: u8,
    },
    Logout {
        conn: u8,
    },
    Tick {
        ms: u16,
    },
    /// Encode the state, decode it, go on with the copy.
    Restart,
}

#[derive(Arbitrary, Debug)]
pub struct Input {
    limits: bool,
    ops: Vec<Op>,
}

fn limits() -> RiskConfig {
    RiskConfig {
        max_order_quantity: 100,
        max_order_notional: 100_000,
        max_position: 150,
        // High enough for the position limit to be reached first.
        max_open_notional: 170_000,
        collar_bps: Some(500),
        initial_reference: Some(1_000),
        rate: Some((8, 20)),
        operator: Some(0),
    }
}

/// What the client side of the wire has seen.
#[derive(Default)]
struct Seen {
    /// Last report number of each client.
    last: BTreeMap<u32, u64>,
    /// Client logged on, by connection.
    who: BTreeMap<u64, u32>,
}

impl Seen {
    fn take(&mut self, outputs: &[Output]) {
        for o in outputs {
            let (conn, bytes) = match o {
                Output::Close(conn) => {
                    self.who.remove(conn);
                    continue;
                }
                Output::Send(conn, bytes) => (conn, bytes),
            };
            let mut fb = FrameBuffer::default();
            fb.push(bytes);
            let mut n = 0;
            while let Some(f) = fb.next_frame().expect("the gateway's own frame") {
                n += 1;
                if let ServerMsg::App { seq, .. } = ServerMsg::decode(&f).expect("its own message")
                {
                    let client = self.who[conn];
                    let last = self.last.entry(client).or_insert(0);
                    assert_eq!(seq, *last + 1, "a report out of sequence");
                    *last = seq;
                }
            }
            assert!(n == 1 && fb.pending() == 0);
        }
    }
}

fn check(gw: &Gateway, limited: bool) {
    let book = gw.exchange().book();
    if let (Some(b), Some(a)) = (book.best_bid(), book.best_ask()) {
        assert!(b < a, "crossed at rest: {b} {a}");
    }
    if limited {
        for c in 0..CLIENTS {
            assert!(gw.journal(c).len() <= 2 * MOST, "reports without end");
            let position = i128::from(gw.exchange().position(c));
            let (buy, sell) = gw.exchange().open_quantity(c);
            assert!(position + i128::from(buy) <= 150 && position - i128::from(sell) >= -150);
        }
        for side in [Side::Bid, Side::Ask] {
            for (_, orders) in book.levels(side) {
                assert!(orders.iter().all(|o| o.quantity <= 100));
            }
        }
    }
}

pub fn run(input: Input) {
    let cfg = GatewayConfig {
        risk: if input.limits {
            limits()
        } else {
            RiskConfig::default()
        },
        max_unconfirmed: if input.limits { MOST } else { 100_000 },
        ..GatewayConfig::default()
    };
    let mut gw = Gateway::new(cfg, Default::default());
    let mut seen = Seen::default();
    let mut open: BTreeMap<u64, ()> = BTreeMap::new();
    // Connections sent raw bytes: part of a frame may still wait there.
    let mut raw: BTreeSet<u64> = BTreeSet::new();
    let mut now = 0u64;
    for op in input.ops.into_iter().take(400) {
        let slot = |c: u8| u64::from(c) % 6;
        let client_of = |conn: u64| (conn as u32) % CLIENTS;
        let send = |gw: &mut Gateway, conn: u64, m: ClientMsg| gw.on_data(conn, &m.encode(), now);
        let outputs = match op {
            Op::Connect { conn } => {
                let conn = slot(conn);
                if open.insert(conn, ()).is_none() {
                    raw.remove(&conn);
                    gw.on_connect(conn, now);
                }
                Vec::new()
            }
            Op::Disconnect { conn } => {
                let conn = slot(conn);
                open.remove(&conn);
                seen.who.remove(&conn);
                gw.on_disconnect(conn);
                Vec::new()
            }
            Op::Logon { conn } => {
                let conn = slot(conn);
                let client_id = client_of(conn);
                let (next_seq, _) = gw.session(client_id).unwrap_or((1, 0));
                let last_received = seen.last.get(&client_id).copied().unwrap_or(0);
                logon(
                    &mut gw,
                    &mut seen,
                    conn,
                    client_id,
                    next_seq,
                    last_received,
                    1_000,
                    now,
                )
            }
            Op::WildLogon {
                conn,
                client,
                next,
                last,
                heartbeat,
            } => {
                let id = u32::from(client) % CLIENTS;
                logon(
                    &mut gw,
                    &mut seen,
                    slot(conn),
                    id,
                    next.get(),
                    last.get(),
                    // Mostly one the gateway accepts, or nothing else is tried.
                    if heartbeat % 8 == 0 {
                        heartbeat
                    } else {
                        100 + heartbeat % 59_901
                    },
                    now,
                )
            }
            Op::Request { conn, req } => {
                let conn = slot(conn);
                let seq = seen
                    .who
                    .get(&conn)
                    .and_then(|c| gw.session(*c))
                    .map_or(1, |s| s.0);
                send(
                    &mut gw,
                    conn,
                    ClientMsg::App {
                        seq,
                        request: req.request(),
                    },
                )
            }
            Op::Numbered { conn, seq, req } => {
                let conn = slot(conn);
                let expected = |gw: &Gateway| {
                    let client = seen.who.get(&conn)?;
                    Some(gw.session(*client)?.0)
                };
                let before = expected(&gw);
                // Often near the number expected.
                let seq = match (seq, before) {
                    (Num::Small(d), Some(n)) => {
                        n.saturating_add(u64::from(d % 8)).saturating_sub(3)
                    }
                    (n, _) => n.get(),
                };
                let request = req.request();
                // A client with too many unconfirmed reports may do nothing
                // but confirm.
                let confirms = matches!(request, Request::Confirm { .. });
                let kept = seen.who.get(&conn).map_or(0, |c| gw.journal(*c).len());
                let stopped = input.limits && !confirms && kept >= MOST;
                let out = send(&mut gw, conn, ClientMsg::App { seq, request });
                if let Some(n) = before.filter(|_| !raw.contains(&conn)) {
                    let applied = u64::from(seq == n && !stopped);
                    assert_eq!(expected(&gw), Some(n + applied), "request {seq}");
                }
                out
            }
            Op::Bytes { conn, bytes } => {
                raw.insert(slot(conn));
                gw.on_data(slot(conn), &bytes, now)
            }
            Op::Heartbeat { conn } => send(&mut gw, slot(conn), ClientMsg::Heartbeat),
            Op::Logout { conn } => send(&mut gw, slot(conn), ClientMsg::Logout),
            Op::Tick { ms } => {
                now += u64::from(ms);
                gw.on_tick(now)
            }
            Op::Restart => {
                let state = gw.encode_state();
                gw = Gateway::decode_state(cfg, &state).expect("its own state");
                assert!(gw.encode_state() == state, "a state changed by a restart");
                open.clear();
                seen.who.clear();
                Vec::new()
            }
        };
        for o in &outputs {
            if let Output::Close(conn) = o {
                open.remove(conn);
            }
        }
        seen.take(&outputs);
        let _ = gw.exchange_mut().take_market_data();
        check(&gw, input.limits);
    }
}

#[allow(clippy::too_many_arguments)]
fn logon(
    gw: &mut Gateway,
    seen: &mut Seen,
    conn: u64,
    client_id: u32,
    next_seq: u64,
    last_received: u64,
    heartbeat_ms: u32,
    now: u64,
) -> Vec<Output> {
    let fresh = !seen.who.contains_key(&conn);
    let m = ClientMsg::Logon {
        client_id,
        next_seq,
        last_received,
        heartbeat_ms,
    };
    let out = gw.on_data(conn, &m.encode(), now);
    let accepted = out.iter().any(|o| {
        matches!(o, Output::Send(_, b)
            if matches!(ServerMsg::decode(&b[2..]), Ok(ServerMsg::LogonAck { .. })))
    });
    if accepted {
        let sent = gw.session(client_id).map_or(0, |s| s.1);
        assert!(
            last_received <= sent,
            "has {last_received} of {sent} reports"
        );
    }
    if accepted && fresh {
        seen.who.insert(conn, client_id);
        // The replay starts after what the client says it has.
        seen.last.insert(client_id, last_received);
    }
    out
}

/// A decoded state serves orders, cancels and a kill without a panic, and
/// every request gets a report.
pub fn serves(mut gw: Gateway) {
    for client in 0..3u32 {
        let mut seq = gw.session(client).map_or(1, |s| s.0);
        for (i, request) in [
            Request::NewOrder {
                cl_ord_id: 1 << 40,
                side: 0,
                price: 102,
                quantity: 50,
            },
            Request::NewOrder {
                cl_ord_id: 1 << 41,
                side: 1,
                price: 98,
                quantity: 70,
            },
            Request::Cancel { cl_ord_id: 1 << 40 },
            Request::Kill { target: client },
        ]
        .into_iter()
        .enumerate()
        {
            if gw.apply_logged(client, seq, request).is_err() {
                // The state's own request number cannot be raised further.
                assert!(seq == u64::MAX, "request {i} of client {client} refused");
                return;
            }
            seq = seq.saturating_add(1);
        }
    }
    check(&gw, false);
}
