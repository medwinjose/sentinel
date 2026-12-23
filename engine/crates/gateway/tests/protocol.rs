//! The codec: every message round-trips, random input never panics, a
//! stream split anywhere decodes the same, and malformed frames are named.

use proptest::prelude::*;
use sentinel_gateway::protocol::*;

fn reject_reason() -> impl Strategy<Value = RejectReason> {
    prop_oneof![
        Just(RejectReason::InvalidPrice),
        Just(RejectReason::InvalidQuantity),
        Just(RejectReason::InvalidSide),
        Just(RejectReason::DuplicateClientOrderId),
        Just(RejectReason::UnknownClientOrderId),
        Just(RejectReason::RateLimit),
        Just(RejectReason::OrderTooLarge),
        Just(RejectReason::NotionalTooLarge),
        Just(RejectReason::PriceCollar),
        Just(RejectReason::PositionLimit),
        Just(RejectReason::OpenNotionalLimit),
        Just(RejectReason::KillSwitchActive),
        Just(RejectReason::NotPermitted),
    ]
}

fn logout_reason() -> impl Strategy<Value = LogoutReason> {
    prop_oneof![
        Just(LogoutReason::ClientRequest),
        Just(LogoutReason::SequenceGap),
        Just(LogoutReason::Timeout),
        Just(LogoutReason::Malformed),
        Just(LogoutReason::LogonRequired),
        Just(LogoutReason::AlreadyLoggedOn),
        Just(LogoutReason::BadLogon),
        Just(LogoutReason::NotLeader),
    ]
}

fn client_msg() -> impl Strategy<Value = ClientMsg> {
    prop_oneof![
        (any::<u32>(), any::<u64>(), any::<u64>(), any::<u32>()).prop_map(|(c, n, l, h)| {
            ClientMsg::Logon {
                client_id: c,
                next_seq: n,
                last_received: l,
                heartbeat_ms: h,
            }
        }),
        (
            any::<u64>(),
            any::<u64>(),
            any::<u8>(),
            any::<i64>(),
            any::<u64>()
        )
            .prop_map(|(seq, id, side, price, quantity)| ClientMsg::App {
                seq,
                request: Request::NewOrder {
                    cl_ord_id: id,
                    side,
                    price,
                    quantity
                }
            }),
        (any::<u64>(), any::<u64>()).prop_map(|(seq, id)| ClientMsg::App {
            seq,
            request: Request::Cancel { cl_ord_id: id }
        }),
        (
            any::<u64>(),
            any::<u64>(),
            any::<u64>(),
            any::<i64>(),
            any::<u64>()
        )
            .prop_map(|(seq, a, b, price, quantity)| ClientMsg::App {
                seq,
                request: Request::Replace {
                    cl_ord_id: a,
                    new_cl_ord_id: b,
                    price,
                    quantity
                }
            }),
        (any::<u64>(), any::<u32>()).prop_map(|(seq, target)| ClientMsg::App {
            seq,
            request: Request::Kill { target }
        }),
        (any::<u64>(), any::<u32>()).prop_map(|(seq, target)| ClientMsg::App {
            seq,
            request: Request::Resume { target }
        }),
        (any::<u64>(), any::<u64>()).prop_map(|(seq, through)| ClientMsg::App {
            seq,
            request: Request::Confirm { through }
        }),
        Just(ClientMsg::Heartbeat),
        Just(ClientMsg::Logout),
    ]
}

fn server_msg() -> impl Strategy<Value = ServerMsg> {
    prop_oneof![
        (any::<u64>(), any::<u64>()).prop_map(|(e, n)| ServerMsg::LogonAck {
            next_expected: e,
            next_seq: n
        }),
        (any::<u64>(), any::<u64>(), any::<u64>()).prop_map(|(seq, c, o)| ServerMsg::App {
            seq,
            report: Report::Ack {
                cl_ord_id: c,
                order_id: o
            }
        }),
        (any::<u64>(), any::<u64>(), reject_reason()).prop_map(|(seq, c, reason)| {
            ServerMsg::App {
                seq,
                report: Report::Reject {
                    cl_ord_id: c,
                    reason,
                },
            }
        }),
        (
            any::<u64>(),
            (any::<u64>(), any::<u64>(), any::<u8>(), any::<i64>()),
            (any::<u64>(), any::<u64>(), any::<u8>(), any::<u64>())
        )
            .prop_map(
                |(seq, (c, o, side, price), (q, leaves, liq, m))| ServerMsg::App {
                    seq,
                    report: Report::Fill {
                        cl_ord_id: c,
                        order_id: o,
                        side,
                        price,
                        quantity: q,
                        leaves,
                        liquidity: liq,
                        match_id: m,
                    },
                }
            ),
        (any::<u64>(), any::<u64>(), any::<u64>()).prop_map(|(seq, c, q)| ServerMsg::App {
            seq,
            report: Report::CancelAck {
                cl_ord_id: c,
                cancelled: q
            }
        }),
        (
            any::<u64>(),
            any::<u32>(),
            any::<u8>(),
            any::<u64>(),
            any::<u64>()
        )
            .prop_map(|(seq, target, killed, orders, quantity)| ServerMsg::App {
                seq,
                report: Report::KillState {
                    target,
                    killed,
                    orders,
                    quantity
                }
            }),
        (any::<u64>(), any::<u64>(), any::<u64>()).prop_map(|(seq, through, request)| {
            ServerMsg::App {
                seq,
                report: Report::Confirmed { through, request },
            }
        }),
        Just(ServerMsg::Heartbeat),
        (logout_reason(), any::<u16>(), any::<u64>()).prop_map(
            |(reason, leader_port, first_report)| ServerMsg::Logout {
                reason,
                leader_port,
                first_report
            }
        ),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn client_messages_round_trip(m in client_msg()) {
        let frame = m.encode();
        let len = u16::from_le_bytes([frame[0], frame[1]]) as usize;
        prop_assert_eq!(len, frame.len() - 2);
        prop_assert!(len <= MAX_FRAME);
        prop_assert_eq!(ClientMsg::decode(content(&frame)), Ok(m));
    }

    #[test]
    fn server_messages_round_trip(m in server_msg()) {
        let frame = m.encode();
        prop_assert!(frame.len() - 2 <= MAX_FRAME);
        prop_assert_eq!(ServerMsg::decode(content(&frame)), Ok(m));
    }

    #[test]
    fn random_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..300)) {
        let _ = ClientMsg::decode(&bytes);
        let _ = ServerMsg::decode(&bytes);
        let mut fb = FrameBuffer::default();
        fb.push(&bytes);
        while let Ok(Some(c)) = fb.next_frame() {
            let _ = ClientMsg::decode(&c);
        }
    }

    #[test]
    fn a_stream_split_anywhere_decodes_the_same(
        msgs in proptest::collection::vec(client_msg(), 1..20),
        cuts in proptest::collection::vec(1usize..40, 1..50),
    ) {
        let stream: Vec<u8> = msgs.iter().flat_map(|m| m.encode()).collect();
        let mut fb = FrameBuffer::default();
        let mut got = Vec::new();
        let mut pos = 0;
        let mut i = 0;
        while pos < stream.len() {
            let n = cuts[i % cuts.len()].min(stream.len() - pos);
            fb.push(&stream[pos..pos + n]);
            pos += n;
            i += 1;
            while let Some(c) = fb.next_frame().map_err(|e| TestCaseError::fail(e.to_string()))? {
                got.push(ClientMsg::decode(&c).map_err(|e| TestCaseError::fail(e.to_string()))?);
            }
        }
        prop_assert_eq!(got, msgs);
        prop_assert_eq!(fb.pending(), 0);
    }
}

#[test]
fn malformed_frames_are_named() {
    let logon = ClientMsg::Logon {
        client_id: 1,
        next_seq: 1,
        last_received: 0,
        heartbeat_ms: 1000,
    }
    .encode();
    // Earlier versions are no longer accepted, later ones not yet.
    for v in [0u8, 1, 2, 3, 5] {
        let mut bad_version = content(&logon).to_vec();
        bad_version[0] = v;
        assert_eq!(
            ClientMsg::decode(&bad_version),
            Err(DecodeError::BadVersion(v))
        );
    }
    let mut unknown = content(&logon).to_vec();
    unknown[1] = 0x7f;
    assert_eq!(
        ClientMsg::decode(&unknown),
        Err(DecodeError::UnknownType(0x7f))
    );
    let short = &content(&logon)[..content(&logon).len() - 1];
    assert_eq!(
        ClientMsg::decode(short),
        Err(DecodeError::BadBody {
            msg_type: 0x01,
            len: 23
        })
    );
    // A server message type is not a client message.
    let ack = ServerMsg::Heartbeat.encode();
    assert!(matches!(
        ClientMsg::decode(content(&ack)),
        Err(DecodeError::UnknownType(_))
    ));
    // An undefined reason code.
    let mut logout = ServerMsg::Logout {
        reason: LogoutReason::Timeout,
        leader_port: 0,
        first_report: 0,
    }
    .encode();
    logout[4] = 99;
    assert_eq!(
        ServerMsg::decode(content(&logout)),
        Err(DecodeError::BadReason(99))
    );
    // Length prefixes out of range.
    for len in [0u16, 1, (MAX_FRAME + 1) as u16, u16::MAX] {
        let mut fb = FrameBuffer::default();
        fb.push(&len.to_le_bytes());
        assert_eq!(fb.next_frame(), Err(DecodeError::BadLength(len as usize)));
    }
    // An incomplete frame waits for more bytes.
    let mut fb = FrameBuffer::default();
    fb.push(&logon[..10]);
    assert_eq!(fb.next_frame(), Ok(None));
    fb.push(&logon[10..]);
    assert_eq!(fb.next_frame(), Ok(Some(content(&logon).to_vec())));
}

#[test]
fn layouts_are_fixed() {
    // Frame sizes on the wire, including the 2-byte length prefix.
    let sizes = [
        (
            ClientMsg::Logon {
                client_id: 0,
                next_seq: 0,
                last_received: 0,
                heartbeat_ms: 0,
            }
            .encode()
            .len(),
            28,
        ),
        (
            ClientMsg::App {
                seq: 0,
                request: Request::NewOrder {
                    cl_ord_id: 0,
                    side: 0,
                    price: 0,
                    quantity: 0,
                },
            }
            .encode()
            .len(),
            37,
        ),
        (ClientMsg::Heartbeat.encode().len(), 4),
        (
            ClientMsg::App {
                seq: 0,
                request: Request::Kill { target: 0 },
            }
            .encode()
            .len(),
            16,
        ),
        (
            ClientMsg::App {
                seq: 0,
                request: Request::Resume { target: 0 },
            }
            .encode()
            .len(),
            16,
        ),
        (
            ServerMsg::App {
                seq: 0,
                report: Report::KillState {
                    target: 0,
                    killed: 0,
                    orders: 0,
                    quantity: 0,
                },
            }
            .encode()
            .len(),
            33,
        ),
        (
            ServerMsg::App {
                seq: 0,
                report: Report::Fill {
                    cl_ord_id: 0,
                    order_id: 0,
                    side: 0,
                    price: 0,
                    quantity: 0,
                    leaves: 0,
                    liquidity: 0,
                    match_id: 0,
                },
            }
            .encode()
            .len(),
            62,
        ),
    ];
    for (got, want) in sizes {
        assert_eq!(got, want);
    }
    // A new order for 5 lots at 100 on the bid, sequence 7, client order 9.
    let m = ClientMsg::App {
        seq: 7,
        request: Request::NewOrder {
            cl_ord_id: 9,
            side: SIDE_BID,
            price: 100,
            quantity: 5,
        },
    };
    let mut want = vec![35, 0, 4, 0x02];
    want.extend_from_slice(&7u64.to_le_bytes());
    want.extend_from_slice(&9u64.to_le_bytes());
    want.push(0);
    want.extend_from_slice(&100i64.to_le_bytes());
    want.extend_from_slice(&5u64.to_le_bytes());
    assert_eq!(m.encode(), want);
    // A logout by a node that is not the leader, naming the leader's port.
    let m = ServerMsg::Logout {
        reason: LogoutReason::NotLeader,
        leader_port: 7002,
        first_report: 0,
    };
    let mut want = vec![14, 0, 4, 0x87, 8, 0];
    want.extend_from_slice(&7002u16.to_le_bytes());
    want.extend_from_slice(&[0; 8]);
    assert_eq!(m.encode(), want);
    assert_eq!(ServerMsg::decode(content(&want)), Ok(m));
}
