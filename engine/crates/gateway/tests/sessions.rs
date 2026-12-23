//! Sessions and the matching core, driven without a network: logon rules,
//! malformed input, sequence numbers, heartbeats, replay after reconnect,
//! and the reports each request produces.

use sentinel_gateway::exchange::Exchange;
use sentinel_gateway::gateway::{Gateway, GatewayConfig, Output};
use sentinel_gateway::protocol::*;

fn gw() -> Gateway {
    Gateway::new(GatewayConfig::default(), Exchange::new())
}

/// The messages sent to `conn`, and whether it was closed.
#[allow(clippy::unwrap_used)] // an undecodable frame fails the test
fn to(conn: u64, outs: &[Output]) -> (Vec<ServerMsg>, bool) {
    let mut msgs = Vec::new();
    let mut closed = false;
    for o in outs {
        match o {
            Output::Send(c, b) if *c == conn => msgs.push(ServerMsg::decode(content(b)).unwrap()),
            Output::Close(c) if *c == conn => closed = true,
            _ => {}
        }
    }
    (msgs, closed)
}

fn logon(client_id: u32, next_seq: u64, last_received: u64) -> Vec<u8> {
    ClientMsg::Logon {
        client_id,
        next_seq,
        last_received,
        heartbeat_ms: 1000,
    }
    .encode()
}

fn new_order(seq: u64, cl_ord_id: u64, side: u8, price: i64, quantity: u64) -> Vec<u8> {
    ClientMsg::App {
        seq,
        request: Request::NewOrder {
            cl_ord_id,
            side,
            price,
            quantity,
        },
    }
    .encode()
}

fn logged_on(g: &mut Gateway, conn: u64, client: u32) {
    g.on_connect(conn, 0);
    let (m, closed) = to(conn, &g.on_data(conn, &logon(client, 1, 0), 0));
    assert_eq!(
        m,
        vec![ServerMsg::LogonAck {
            next_expected: 1,
            next_seq: 1
        }]
    );
    assert!(!closed);
}

fn logout(reason: LogoutReason) -> ServerMsg {
    ServerMsg::Logout {
        reason,
        leader_port: 0,
        first_report: 0,
    }
}

#[test]
fn a_message_before_logon_ends_the_connection() {
    let mut g = gw();
    g.on_connect(1, 0);
    let out = g.on_data(1, &new_order(1, 1, SIDE_BID, 100, 1), 0);
    assert_eq!(
        to(1, &out),
        (vec![logout(LogoutReason::LogonRequired)], true)
    );
    assert_eq!(g.connections(), 0);
    assert!(g.exchange().book().best_bid().is_none());
}

#[test]
fn malformed_frames_end_the_connection() {
    let mut bad_version = logon(1, 1, 0);
    bad_version[2] = 9;
    let mut bad_type = logon(1, 1, 0);
    bad_type[3] = 0x7e;
    let too_long = ((MAX_FRAME + 1) as u16).to_le_bytes().to_vec();
    let mut short_body = new_order(1, 1, SIDE_BID, 100, 1);
    short_body.truncate(20);
    short_body[0] = 18; // length prefix consistent with the truncated body
    for bytes in [bad_version, bad_type, too_long, short_body] {
        let mut g = gw();
        logged_on(&mut g, 1, 7);
        let out = g.on_data(1, &bytes, 0);
        assert_eq!(to(1, &out), (vec![logout(LogoutReason::Malformed)], true));
        assert_eq!(g.stats().malformed, 1);
    }
}

#[test]
fn logon_rules() {
    // Heartbeat interval out of range.
    let mut g = gw();
    g.on_connect(1, 0);
    let bad = ClientMsg::Logon {
        client_id: 1,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 10,
    }
    .encode();
    assert_eq!(
        to(1, &g.on_data(1, &bad, 0)),
        (vec![logout(LogoutReason::BadLogon)], true)
    );
    // A second connection for a client that is logged on.
    let mut g = gw();
    logged_on(&mut g, 1, 5);
    g.on_connect(2, 0);
    assert_eq!(
        to(2, &g.on_data(2, &logon(5, 1, 0), 0)),
        (vec![logout(LogoutReason::AlreadyLoggedOn)], true)
    );
    assert_eq!(g.connections(), 1);
    // A logon on a connection that is already logged on.
    assert_eq!(
        to(1, &g.on_data(1, &logon(5, 1, 0), 0)),
        (vec![logout(LogoutReason::BadLogon)], true)
    );
    // Claims of reports never sent, or a request number behind the server.
    let mut g = gw();
    g.on_connect(1, 0);
    assert_eq!(
        to(1, &g.on_data(1, &logon(5, 1, 3), 0)),
        (vec![logout(LogoutReason::BadLogon)], true)
    );
    let mut g = gw();
    logged_on(&mut g, 1, 5);
    g.on_data(1, &new_order(1, 1, SIDE_BID, 100, 1), 0);
    g.on_disconnect(1);
    g.on_connect(2, 0);
    assert_eq!(
        to(2, &g.on_data(2, &logon(5, 1, 1), 0)),
        (vec![logout(LogoutReason::BadLogon)], true)
    );
    // No logon within the timeout.
    let mut g = gw();
    g.on_connect(1, 0);
    assert_eq!(to(1, &g.on_tick(5_000)), (vec![], false));
    assert_eq!(
        to(1, &g.on_tick(5_001)),
        (vec![logout(LogoutReason::LogonRequired)], true)
    );
}

#[test]
fn sequence_numbers_duplicates_and_gaps() {
    let mut g = gw();
    logged_on(&mut g, 1, 3);
    let (m, _) = to(1, &g.on_data(1, &new_order(1, 10, SIDE_BID, 100, 1), 0));
    assert_eq!(m.len(), 1);
    // The same number again is a duplicate: ignored.
    let out = g.on_data(1, &new_order(1, 11, SIDE_BID, 101, 1), 0);
    assert!(out.is_empty());
    assert_eq!(g.stats().duplicates, 1);
    assert_eq!(g.exchange().book().best_bid(), Some(100));
    // Skipping number 2 ends the session; nothing is applied.
    let out = g.on_data(1, &new_order(3, 12, SIDE_BID, 102, 1), 0);
    assert_eq!(to(1, &out), (vec![logout(LogoutReason::SequenceGap)], true));
    assert_eq!(g.exchange().book().best_bid(), Some(100));
    assert_eq!(g.stats().requests, 1);
}

#[test]
fn heartbeats_and_timeouts() {
    let mut g = gw();
    logged_on(&mut g, 1, 3);
    assert_eq!(to(1, &g.on_tick(999)), (vec![], false));
    assert_eq!(
        to(1, &g.on_tick(1_000)),
        (vec![ServerMsg::Heartbeat], false)
    );
    // A client heartbeat at 1 500 keeps the session until 3 500.
    assert!(g
        .on_data(1, &ClientMsg::Heartbeat.encode(), 1_500)
        .is_empty());
    assert_eq!(
        to(1, &g.on_tick(2_000)),
        (vec![ServerMsg::Heartbeat], false)
    );
    assert_eq!(
        to(1, &g.on_tick(3_500)),
        (vec![ServerMsg::Heartbeat], false)
    );
    assert_eq!(
        to(1, &g.on_tick(3_501)),
        (vec![logout(LogoutReason::Timeout)], true)
    );
}

#[test]
fn client_logout() {
    let mut g = gw();
    logged_on(&mut g, 1, 3);
    let out = g.on_data(1, &ClientMsg::Logout.encode(), 0);
    assert_eq!(
        to(1, &out),
        (vec![logout(LogoutReason::ClientRequest)], true)
    );
}

#[test]
fn reports_missed_while_disconnected_are_replayed_once() {
    let mut g = gw();
    logged_on(&mut g, 1, 1);
    logged_on(&mut g, 2, 2);
    g.on_data(1, &new_order(1, 100, SIDE_ASK, 50, 4), 0);
    g.on_disconnect(1);
    // Client 2 takes 3 of client 1's 4 lots while client 1 is away.
    let out = g.on_data(2, &new_order(1, 200, SIDE_BID, 50, 3), 0);
    assert!(to(1, &out).0.is_empty());
    // Client 1 had report 1 (its acknowledgement).
    g.on_connect(3, 10);
    let (m, closed) = to(3, &g.on_data(3, &logon(1, 2, 1), 10));
    assert!(!closed);
    assert_eq!(
        m,
        vec![
            ServerMsg::LogonAck {
                next_expected: 2,
                next_seq: 3
            },
            ServerMsg::App {
                seq: 2,
                report: Report::Fill {
                    cl_ord_id: 100,
                    order_id: 1,
                    side: SIDE_ASK,
                    price: 50,
                    quantity: 3,
                    leaves: 1,
                    liquidity: 0,
                    match_id: 1
                }
            }
        ]
    );
    assert_eq!(g.stats().replayed, 1);
    // Reconnecting with everything received replays nothing.
    g.on_disconnect(3);
    g.on_connect(4, 20);
    let (m, _) = to(4, &g.on_data(4, &logon(1, 2, 2), 20));
    assert_eq!(m.len(), 1);
}

fn apply(x: &mut Exchange, client: u32, r: Request) -> Vec<(u32, Report)> {
    x.apply(client, r)
}

#[test]
fn exchange_reports_for_each_request() {
    let mut x = Exchange::new();
    let new = |id, side, price, quantity| Request::NewOrder {
        cl_ord_id: id,
        side,
        price,
        quantity,
    };
    assert_eq!(
        apply(&mut x, 1, new(1, SIDE_ASK, 101, 5)),
        vec![(
            1,
            Report::Ack {
                cl_ord_id: 1,
                order_id: 1
            }
        )]
    );
    apply(&mut x, 2, new(1, SIDE_ASK, 102, 5));
    // Client 3 buys 7 up to 102: 5 from client 1 at 101, 2 from client 2 at 102.
    let r = apply(&mut x, 3, new(9, SIDE_BID, 102, 7));
    let fill = |cl, oid, side, price, q, leaves, liq, m| Report::Fill {
        cl_ord_id: cl,
        order_id: oid,
        side,
        price,
        quantity: q,
        leaves,
        liquidity: liq,
        match_id: m,
    };
    assert_eq!(
        r,
        vec![
            (
                3,
                Report::Ack {
                    cl_ord_id: 9,
                    order_id: 3
                }
            ),
            (1, fill(1, 1, SIDE_ASK, 101, 5, 0, 0, 1)),
            (3, fill(9, 3, SIDE_BID, 101, 5, 2, 1, 1)),
            (2, fill(1, 2, SIDE_ASK, 102, 2, 3, 0, 2)),
            (3, fill(9, 3, SIDE_BID, 102, 2, 0, 1, 2)),
        ]
    );
    // Client 1's order is gone; client 2's rests with 3.
    let unknown = Report::Reject {
        cl_ord_id: 1,
        reason: RejectReason::UnknownClientOrderId,
    };
    assert_eq!(
        apply(&mut x, 1, Request::Cancel { cl_ord_id: 1 }),
        vec![(1, unknown)]
    );
    // Client order ids belong to their client: client 1 cannot touch client 2's id 1.
    assert_eq!(x.book().best_ask(), Some(102));
    // Replace client 2's order: cancel (3 left) and a new order at 103.
    assert_eq!(
        apply(
            &mut x,
            2,
            Request::Replace {
                cl_ord_id: 1,
                new_cl_ord_id: 2,
                price: 103,
                quantity: 4
            }
        ),
        vec![
            (
                2,
                Report::CancelAck {
                    cl_ord_id: 1,
                    cancelled: 3
                }
            ),
            (
                2,
                Report::Ack {
                    cl_ord_id: 2,
                    order_id: 4
                }
            ),
        ]
    );
    assert_eq!(x.book().best_ask(), Some(103));
    // A replace with a bad new order leaves the old one in place.
    assert_eq!(
        apply(
            &mut x,
            2,
            Request::Replace {
                cl_ord_id: 2,
                new_cl_ord_id: 3,
                price: 0,
                quantity: 4
            }
        ),
        vec![(
            2,
            Report::Reject {
                cl_ord_id: 3,
                reason: RejectReason::InvalidPrice
            }
        )]
    );
    assert_eq!(x.book().best_ask(), Some(103));
    // Field checks and duplicate ids.
    let reject = |id, reason| {
        vec![(
            4,
            Report::Reject {
                cl_ord_id: id,
                reason,
            },
        )]
    };
    assert_eq!(
        apply(&mut x, 4, new(1, 2, 100, 1)),
        reject(1, RejectReason::InvalidSide)
    );
    assert_eq!(
        apply(&mut x, 4, new(2, SIDE_BID, -1, 1)),
        reject(2, RejectReason::InvalidPrice)
    );
    assert_eq!(
        apply(&mut x, 4, new(3, SIDE_BID, 1, 0)),
        reject(3, RejectReason::InvalidQuantity)
    );
    assert_eq!(
        apply(&mut x, 4, new(4, SIDE_BID, 1, u64::from(u32::MAX) + 1)),
        reject(4, RejectReason::InvalidQuantity)
    );
    apply(&mut x, 4, new(5, SIDE_BID, 1, 1));
    assert_eq!(
        apply(&mut x, 4, new(5, SIDE_BID, 1, 1)),
        reject(5, RejectReason::DuplicateClientOrderId)
    );
    // A cancelled order's id cannot be reused.
    apply(&mut x, 4, Request::Cancel { cl_ord_id: 5 });
    assert_eq!(
        apply(&mut x, 4, new(5, SIDE_BID, 1, 1)),
        reject(5, RejectReason::DuplicateClientOrderId)
    );
}

#[test]
fn a_logon_split_into_single_bytes_is_accepted() {
    let mut g = gw();
    g.on_connect(1, 0);
    let mut msgs = Vec::new();
    for b in logon(9, 1, 0) {
        msgs.extend(to(1, &g.on_data(1, &[b], 0)).0);
    }
    assert_eq!(
        msgs,
        vec![ServerMsg::LogonAck {
            next_expected: 1,
            next_seq: 1
        }]
    );
}
