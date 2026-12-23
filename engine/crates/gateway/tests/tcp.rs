//! The gateway over real TCP connections on 127.0.0.1: concurrent clients
//! against an independent model of the expected reports, reconnect with
//! replay and resend, and the loopback-only rule.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::thread;
use std::time::Duration;

use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use sentinel_core::book::OrderBook;
use sentinel_core::order::{Order, Side};
use sentinel_gateway::client::Client;
use sentinel_gateway::protocol::*;
use sentinel_gateway::server::{start, Server, ServerConfig};

#[allow(clippy::expect_used)] // a server that cannot start fails the test
fn server() -> Server {
    start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        record_requests: true,
        ..ServerConfig::default()
    })
    .expect("start")
}

const T: Duration = Duration::from_secs(5);

/// The reports each client should receive, computed from the request log
/// with the order book used directly (written independently of
/// `Exchange`).
#[allow(clippy::expect_used)] // the log holds only orders the book accepts
fn model(log: &[(u32, Request)]) -> HashMap<u32, Vec<Report>> {
    let mut book = OrderBook::new();
    let mut out: HashMap<u32, Vec<Report>> = HashMap::new();
    let mut live: HashMap<(u32, u64), (u64, u8)> = HashMap::new();
    let mut owner: HashMap<u64, (u32, u64, u8)> = HashMap::new();
    let mut used: HashSet<(u32, u64)> = HashSet::new();
    let (mut next_id, mut next_match) = (0u64, 0u64);
    let push =
        |out: &mut HashMap<u32, Vec<Report>>, c: u32, r: Report| out.entry(c).or_default().push(r);
    let valid = |side: u8, price: i64, q: u64| -> Option<RejectReason> {
        if side > 1 {
            Some(RejectReason::InvalidSide)
        } else if price <= 0 {
            Some(RejectReason::InvalidPrice)
        } else if q == 0 || q > u64::from(u32::MAX) {
            Some(RejectReason::InvalidQuantity)
        } else {
            None
        }
    };
    for &(c, req) in log {
        let mut enter = |out: &mut HashMap<u32, Vec<Report>>,
                         book: &mut OrderBook,
                         live: &mut HashMap<(u32, u64), (u64, u8)>,
                         owner: &mut HashMap<u64, (u32, u64, u8)>,
                         cl: u64,
                         side: u8,
                         price: i64,
                         q: u64| {
            next_id += 1;
            let id = next_id;
            push(
                out,
                c,
                Report::Ack {
                    cl_ord_id: cl,
                    order_id: id,
                },
            );
            let trades = book
                .add_limit_order(Order {
                    id,
                    agent_id: c,
                    side: if side == 0 { Side::Bid } else { Side::Ask },
                    price,
                    quantity: q,
                    timestamp: id,
                })
                .expect("valid order");
            let mut left = q;
            for t in trades {
                next_match += 1;
                left -= t.quantity;
                let (mc, mcl, ms) = owner[&t.maker_order_id];
                let mleft = book.order(t.maker_order_id).map_or(0, |o| o.quantity);
                push(
                    out,
                    mc,
                    Report::Fill {
                        cl_ord_id: mcl,
                        order_id: t.maker_order_id,
                        side: ms,
                        price: t.price,
                        quantity: t.quantity,
                        leaves: mleft,
                        liquidity: 0,
                        match_id: next_match,
                    },
                );
                if mleft == 0 {
                    owner.remove(&t.maker_order_id);
                    live.remove(&(mc, mcl));
                }
                push(
                    out,
                    c,
                    Report::Fill {
                        cl_ord_id: cl,
                        order_id: id,
                        side,
                        price: t.price,
                        quantity: t.quantity,
                        leaves: left,
                        liquidity: 1,
                        match_id: next_match,
                    },
                );
            }
            if left > 0 {
                live.insert((c, cl), (id, side));
                owner.insert(id, (c, cl, side));
            }
        };
        match req {
            Request::Kill { .. } | Request::Resume { .. } | Request::Confirm { .. } => {
                unreachable!("not generated")
            }
            Request::NewOrder {
                cl_ord_id,
                side,
                price,
                quantity,
            } => {
                if let Some(reason) = valid(side, price, quantity) {
                    push(&mut out, c, Report::Reject { cl_ord_id, reason });
                } else if !used.insert((c, cl_ord_id)) {
                    push(
                        &mut out,
                        c,
                        Report::Reject {
                            cl_ord_id,
                            reason: RejectReason::DuplicateClientOrderId,
                        },
                    );
                } else {
                    enter(
                        &mut out, &mut book, &mut live, &mut owner, cl_ord_id, side, price,
                        quantity,
                    );
                }
            }
            Request::Cancel { cl_ord_id } => match live.remove(&(c, cl_ord_id)) {
                Some((id, _)) => {
                    let left = book.order(id).map_or(0, |o| o.quantity);
                    book.cancel_order(id).expect("resting");
                    owner.remove(&id);
                    push(
                        &mut out,
                        c,
                        Report::CancelAck {
                            cl_ord_id,
                            cancelled: left,
                        },
                    );
                }
                None => push(
                    &mut out,
                    c,
                    Report::Reject {
                        cl_ord_id,
                        reason: RejectReason::UnknownClientOrderId,
                    },
                ),
            },
            Request::Replace {
                cl_ord_id,
                new_cl_ord_id,
                price,
                quantity,
            } => {
                let Some(&(id, side)) = live.get(&(c, cl_ord_id)) else {
                    push(
                        &mut out,
                        c,
                        Report::Reject {
                            cl_ord_id,
                            reason: RejectReason::UnknownClientOrderId,
                        },
                    );
                    continue;
                };
                if let Some(reason) = valid(side, price, quantity) {
                    push(
                        &mut out,
                        c,
                        Report::Reject {
                            cl_ord_id: new_cl_ord_id,
                            reason,
                        },
                    );
                    continue;
                }
                if !used.insert((c, new_cl_ord_id)) {
                    push(
                        &mut out,
                        c,
                        Report::Reject {
                            cl_ord_id: new_cl_ord_id,
                            reason: RejectReason::DuplicateClientOrderId,
                        },
                    );
                    continue;
                }
                live.remove(&(c, cl_ord_id));
                let left = book.order(id).map_or(0, |o| o.quantity);
                book.cancel_order(id).expect("resting");
                owner.remove(&id);
                push(
                    &mut out,
                    c,
                    Report::CancelAck {
                        cl_ord_id,
                        cancelled: left,
                    },
                );
                enter(
                    &mut out,
                    &mut book,
                    &mut live,
                    &mut owner,
                    new_cl_ord_id,
                    side,
                    price,
                    quantity,
                );
            }
        }
    }
    out
}

/// Seeded random requests of one client: orders around 100, cancels and
/// replaces of its own ids (some unknown), a few invalid fields and
/// duplicate ids; the last request is a cancel of an id never used, whose
/// reject marks the end.
fn requests(client: u32, n: usize) -> Vec<Request> {
    let mut rng = StdRng::seed_from_u64(4800 + u64::from(client));
    let mut next = 1u64;
    let mut out = Vec::new();
    for _ in 0..n {
        let r: f64 = rng.random();
        let id_known = rng.random_range(1..next.max(2));
        if r < 0.65 {
            let dup = rng.random::<f64>() < 0.02 && next > 1;
            let cl = if dup { id_known } else { next };
            if !dup {
                next += 1;
            }
            out.push(Request::NewOrder {
                cl_ord_id: cl,
                side: if rng.random::<f64>() < 0.01 {
                    7
                } else {
                    rng.random_range(0..2)
                },
                price: if rng.random::<f64>() < 0.01 {
                    0
                } else {
                    rng.random_range(95..=105)
                },
                quantity: rng.random_range(1..=20),
            });
        } else if r < 0.85 {
            out.push(Request::Cancel {
                cl_ord_id: id_known,
            });
        } else {
            out.push(Request::Replace {
                cl_ord_id: id_known,
                new_cl_ord_id: next,
                price: rng.random_range(95..=105),
                quantity: rng.random_range(1..=20),
            });
            next += 1;
        }
    }
    out.push(Request::Cancel {
        cl_ord_id: u64::MAX,
    });
    out
}

fn is_end(r: &Report) -> bool {
    matches!(
        r,
        Report::Reject {
            cl_ord_id: u64::MAX,
            ..
        }
    )
}

#[test]
fn concurrent_clients_receive_what_the_book_produces() {
    let srv = server();
    let addr = srv.local_addr();
    let clients: Vec<u32> = vec![11, 12, 13, 14];
    let handles: Vec<_> = clients
        .iter()
        .map(|&id| {
            thread::spawn(move || {
                let mut c = Client::connect(addr, id, 1000).expect("connect");
                let mut got: Vec<(u64, Report)> = Vec::new();
                for r in requests(id, 400) {
                    c.send(r).expect("send");
                    while let Some(m) = c.recv(Duration::from_millis(0)).expect("recv") {
                        if let ServerMsg::App { seq, report } = m {
                            got.push((seq, report));
                        }
                    }
                }
                while !got.iter().any(|(_, r)| is_end(r)) {
                    match c.recv(T).expect("recv") {
                        Some(ServerMsg::App { seq, report }) => got.push((seq, report)),
                        Some(other) => panic!("unexpected {other:?}"),
                        None => panic!("no end marker"),
                    }
                }
                (c, got)
            })
        })
        .collect();
    let mut received: HashMap<u32, (Client, Vec<(u64, Report)>)> = HashMap::new();
    for (id, h) in clients.iter().zip(handles) {
        received.insert(*id, h.join().expect("client thread"));
    }
    // Every request has been applied; stop the server and collect the rest.
    let exchange = srv.shutdown().expect("shutdown");
    for (c, got) in received.values_mut() {
        while let Ok(Some(m)) = c.recv(Duration::from_millis(200)) {
            if let ServerMsg::App { seq, report } = m {
                got.push((seq, report));
            }
        }
    }
    let log = exchange.log();
    assert_eq!(log.len(), clients.len() * 401);
    let want = model(log);
    let mut fills = 0;
    for id in &clients {
        let got = &received[id].1;
        let seqs: Vec<u64> = got.iter().map(|(s, _)| *s).collect();
        assert_eq!(
            seqs,
            (1..=got.len() as u64).collect::<Vec<_>>(),
            "client {id}: report numbers"
        );
        let reports: Vec<Report> = got.iter().map(|(_, r)| *r).collect();
        assert_eq!(&reports, &want[id], "client {id}");
        fills += reports
            .iter()
            .filter(|r| matches!(r, Report::Fill { .. }))
            .count();
    }
    // The run must have exercised matching across clients.
    assert!(fills > 200, "fills {fills}");
}

#[test]
fn reconnect_replays_reports_and_resends_requests() {
    let srv = server();
    let addr = srv.local_addr();
    let mut a = Client::connect(addr, 1, 1000).expect("connect a");
    let mut b = Client::connect(addr, 2, 1000).expect("connect b");
    a.send(Request::NewOrder {
        cl_ord_id: 1,
        side: SIDE_ASK,
        price: 100,
        quantity: 5,
    })
    .expect("send");
    assert!(matches!(
        a.recv(T).expect("recv"),
        Some(ServerMsg::App {
            seq: 1,
            report: Report::Ack { .. }
        })
    ));
    a.disconnect();
    // While a is away, b takes 2 lots; and a's next request is lost with
    // the connection (written to a closed socket).
    b.send(Request::NewOrder {
        cl_ord_id: 1,
        side: SIDE_BID,
        price: 100,
        quantity: 2,
    })
    .expect("send");
    let mut b_msgs = Vec::new();
    while b_msgs.len() < 2 {
        b_msgs.push(b.recv(T).expect("recv").expect("report"));
    }
    assert!(a
        .send(Request::NewOrder {
            cl_ord_id: 2,
            side: SIDE_ASK,
            price: 101,
            quantity: 1
        })
        .is_err());
    a.reconnect().expect("reconnect");
    let mut a_msgs = Vec::new();
    while let Some(m) = a.recv(Duration::from_millis(300)).expect("recv") {
        a_msgs.push(m);
    }
    assert_eq!(
        a_msgs,
        vec![
            // Replayed: the fill of order 1 while a was away.
            ServerMsg::App {
                seq: 2,
                report: Report::Fill {
                    cl_ord_id: 1,
                    order_id: 1,
                    side: SIDE_ASK,
                    price: 100,
                    quantity: 2,
                    leaves: 3,
                    liquidity: 0,
                    match_id: 1
                }
            },
            // Resent and applied: order 2.
            ServerMsg::App {
                seq: 3,
                report: Report::Ack {
                    cl_ord_id: 2,
                    order_id: 3
                }
            },
        ]
    );
    // A duplicate of request 2 is ignored.
    a.send_raw(&ClientMsg::App {
        seq: 2,
        request: Request::NewOrder {
            cl_ord_id: 2,
            side: SIDE_ASK,
            price: 101,
            quantity: 1,
        },
    })
    .expect("send");
    assert_eq!(a.recv(Duration::from_millis(300)).expect("recv"), None);
    a.logout().expect("logout");
    let x = srv.shutdown().expect("shutdown");
    assert_eq!(x.log().len(), 3, "each request applied once");
}

#[test]
fn a_sequence_gap_over_tcp_ends_the_session() {
    let srv = server();
    let mut a = Client::connect(srv.local_addr(), 1, 1000).expect("connect");
    a.send_raw(&ClientMsg::App {
        seq: 5,
        request: Request::Cancel { cl_ord_id: 1 },
    })
    .expect("send");
    assert_eq!(
        a.recv(T).expect("recv"),
        Some(ServerMsg::Logout {
            reason: LogoutReason::SequenceGap,
            leader_port: 0,
            first_report: 0,
        })
    );
    assert!(a.recv(T).is_err(), "connection closed");
    srv.shutdown().expect("shutdown");
}

#[test]
fn only_loopback_addresses_are_accepted() {
    for addr in ["0.0.0.0:0", "192.168.1.10:7001", "[::]:0"] {
        let err = start(ServerConfig {
            bind: addr.parse().expect("address"),
            ..ServerConfig::default()
        })
        .err()
        .expect("refused");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{addr}");
    }
}

#[test]
fn connections_above_the_limit_are_closed() {
    let srv = start(ServerConfig {
        bind: SocketAddr::from(([127, 0, 0, 1], 0)),
        max_connections: 2,
        ..ServerConfig::default()
    })
    .expect("start");
    let a = Client::connect(srv.local_addr(), 1, 1000).expect("first");
    let b = Client::connect(srv.local_addr(), 2, 1000).expect("second");
    assert!(Client::connect(srv.local_addr(), 3, 1000).is_err());
    drop((a, b));
    srv.shutdown().expect("shutdown");
}

#[test]
#[allow(clippy::expect_used)] // a failed connection fails the test
fn a_receive_without_waiting_returns_what_has_arrived() {
    let srv = server();
    let mut c = Client::connect(srv.local_addr(), 1, 60_000).expect("connect");
    assert_eq!(c.recv(Duration::ZERO).expect("recv"), None);
    c.send(Request::Cancel { cl_ord_id: 7 }).expect("send");
    let deadline = std::time::Instant::now() + T;
    loop {
        if let Some(m) = c.recv(Duration::ZERO).expect("recv") {
            assert!(matches!(m, ServerMsg::App { seq: 1, .. }), "{m:?}");
            break;
        }
        assert!(std::time::Instant::now() < deadline, "nothing arrived");
    }
}
