//! The order-entry protocol: framing, message layouts, encoding and decoding.
//! No I/O here.
//!
//! A frame is a little-endian `u16` length of the rest, then a `u8` version
//! ([`VERSION`]), a `u8` message type and a fixed-size body whose layout
//! depends on the type. All integers are little-endian. A frame whose
//! length, version, type or body size is not one of those below is
//! malformed. The full description is in `docs/protocol.md`.

use std::fmt;

use crate::machine::Wire;

pub const VERSION: u8 = 4;
/// Largest value of the length prefix (version + type + body), in bytes.
pub const MAX_FRAME: usize = 128;

/// Side codes on the wire.
pub const SIDE_BID: u8 = 0;
pub const SIDE_ASK: u8 = 1;

/// Why an order request was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum RejectReason {
    InvalidPrice = 1,
    InvalidQuantity = 2,
    InvalidSide = 3,
    DuplicateClientOrderId = 4,
    UnknownClientOrderId = 5,
    /// More order entries within the rate window than the limit allows.
    RateLimit = 6,
    /// The order's quantity is above the per-order limit.
    OrderTooLarge = 7,
    /// The order's price x quantity is above the per-order limit.
    NotionalTooLarge = 8,
    /// The price is too far from the reference price.
    PriceCollar = 9,
    /// The order could take the client's position past its limit.
    PositionLimit = 10,
    /// The client's resting notional with this order would pass its limit.
    OpenNotionalLimit = 11,
    /// The client has been killed and may not enter orders.
    KillSwitchActive = 12,
    /// The client may not kill or resume the target.
    NotPermitted = 13,
    /// The client order id is at or below one the server no longer keeps
    /// among the client's newest ids, so it may have been used before.
    OrderIdTooOld = 14,
}

/// Why the server ended a session or refused a logon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum LogoutReason {
    ClientRequest = 1,
    SequenceGap = 2,
    Timeout = 3,
    Malformed = 4,
    LogonRequired = 5,
    AlreadyLoggedOn = 6,
    BadLogon = 7,
    /// The server is a node of a replicated cluster that is not its leader;
    /// the logout carries the leader's order port when the node knows it.
    NotLeader = 8,
    /// The client has as many reports unconfirmed as the server allows. The
    /// request was not applied; the client logs on again and confirms.
    Unconfirmed = 9,
    /// The logon asked for reports that are forgotten; the logout carries
    /// the number of the oldest one the server still has.
    ReportsForgotten = 10,
}

impl RejectReason {
    fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            1 => Self::InvalidPrice,
            2 => Self::InvalidQuantity,
            3 => Self::InvalidSide,
            4 => Self::DuplicateClientOrderId,
            5 => Self::UnknownClientOrderId,
            6 => Self::RateLimit,
            7 => Self::OrderTooLarge,
            8 => Self::NotionalTooLarge,
            9 => Self::PriceCollar,
            10 => Self::PositionLimit,
            11 => Self::OpenNotionalLimit,
            12 => Self::KillSwitchActive,
            13 => Self::NotPermitted,
            14 => Self::OrderIdTooOld,
            _ => return None,
        })
    }
}

impl LogoutReason {
    fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            1 => Self::ClientRequest,
            2 => Self::SequenceGap,
            3 => Self::Timeout,
            4 => Self::Malformed,
            5 => Self::LogonRequired,
            6 => Self::AlreadyLoggedOn,
            7 => Self::BadLogon,
            8 => Self::NotLeader,
            9 => Self::Unconfirmed,
            10 => Self::ReportsForgotten,
            _ => return None,
        })
    }
}

/// Application requests from a client; each carries the client's sequence
/// number for its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    NewOrder {
        cl_ord_id: u64,
        side: u8,
        price: i64,
        quantity: u64,
    },
    Cancel {
        cl_ord_id: u64,
    },
    /// Cancel `cl_ord_id` and enter a new order `new_cl_ord_id` on the same
    /// side; the new order joins the back of its price level.
    Replace {
        cl_ord_id: u64,
        new_cl_ord_id: u64,
        price: i64,
        quantity: u64,
    },
    /// Cancel every resting order of `target` and refuse its new orders
    /// until it is resumed. A client may kill itself; the operator may kill
    /// anyone.
    Kill {
        target: u32,
    },
    /// Lift the kill of `target`; only the operator may.
    Resume {
        target: u32,
    },
    /// The client has stored its reports up to number `through`: the server
    /// may forget them. Handled by the client's session, not the exchange.
    Confirm {
        through: u64,
    },
}

/// The exchange's messages from a client and from the server.
pub type ClientMsg = ClientMessage<Request>;
pub type ServerMsg = ServerMessage<Report>;

/// Messages a client sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientMessage<Q> {
    /// `next_seq`: the sequence number of the client's next request;
    /// `last_received`: the last server application sequence number it has
    /// (0 for none); `heartbeat_ms`: the interval both sides keep.
    Logon {
        client_id: u32,
        next_seq: u64,
        last_received: u64,
        heartbeat_ms: u32,
    },
    App {
        seq: u64,
        request: Q,
    },
    Heartbeat,
    Logout,
}

/// Application reports from the server; each carries the server's sequence
/// number for the client's session and is kept for replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Report {
    /// The order was accepted with exchange id `order_id`.
    Ack { cl_ord_id: u64, order_id: u64 },
    Reject {
        cl_ord_id: u64,
        reason: RejectReason,
    },
    /// A fill of the client's order. `liquidity` is 0 for the resting
    /// (maker) order, 1 for the incoming (taker) order; `leaves` is what of
    /// the order still rests or is still to match; `match_id` is shared by
    /// both sides of one trade.
    Fill {
        cl_ord_id: u64,
        order_id: u64,
        side: u8,
        price: i64,
        quantity: u64,
        leaves: u64,
        liquidity: u8,
        match_id: u64,
    },
    /// The order was cancelled with `cancelled` lots still resting.
    CancelAck { cl_ord_id: u64, cancelled: u64 },
    /// Answer to a kill or a resume: `killed` is 1 after a kill and 0 after
    /// a resume; `orders` and `quantity` are what the kill cancelled (0 for
    /// a resume).
    KillState {
        target: u32,
        killed: u8,
        orders: u64,
        quantity: u64,
    },
    /// Answer to a confirmation, the client's request `request`: the
    /// reports up to `through` are forgotten.
    Confirmed { through: u64, request: u64 },
}

/// Messages the server sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerMessage<R> {
    /// `next_expected`: the client sequence number the server expects next
    /// (the client resends from there); `next_seq`: the server's next
    /// application sequence number after the replay that follows.
    LogonAck {
        next_expected: u64,
        next_seq: u64,
    },
    App {
        seq: u64,
        report: R,
    },
    Heartbeat,
    /// `leader_port`: with reason `NotLeader`, the leader's order port on
    /// the same host if known; otherwise 0. `first_report`: with reason
    /// `ReportsForgotten`, the oldest report the server has; otherwise 0.
    Logout {
        reason: LogoutReason,
        leader_port: u16,
        first_report: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// The length prefix is 0, below the header size or above [`MAX_FRAME`].
    BadLength(usize),
    BadVersion(u8),
    UnknownType(u8),
    /// The body size does not match the message type.
    BadBody {
        msg_type: u8,
        len: usize,
    },
    /// A reason code that is not defined.
    BadReason(u16),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for DecodeError {}

const T_LOGON: u8 = 0x01;
const T_NEW: u8 = 0x02;
const T_CANCEL: u8 = 0x03;
const T_REPLACE: u8 = 0x04;
const T_HEARTBEAT: u8 = 0x05;
const T_LOGOUT: u8 = 0x06;
const T_KILL: u8 = 0x07;
const T_RESUME: u8 = 0x08;
const T_CONFIRM: u8 = 0x09;
const T_LOGON_ACK: u8 = 0x81;
const T_ACK: u8 = 0x82;
const T_REJECT: u8 = 0x83;
const T_FILL: u8 = 0x84;
const T_CANCEL_ACK: u8 = 0x85;
const T_S_HEARTBEAT: u8 = 0x86;
const T_S_LOGOUT: u8 = 0x87;
const T_KILL_STATE: u8 = 0x88;
const T_CONFIRMED: u8 = 0x89;

/// Little-endian writer for one frame.
pub struct Writer(Vec<u8>);

impl Writer {
    pub(crate) fn new(msg_type: u8) -> Self {
        Self(vec![0, 0, VERSION, msg_type])
    }
    pub fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    pub fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(mut self, v: i64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
    pub(crate) fn finish(mut self) -> Vec<u8> {
        // Every body is fixed and far below MAX_FRAME, so the length fits.
        let len = (self.0.len() - 2) as u16;
        self.0[..2].copy_from_slice(&len.to_le_bytes());
        self.0
    }
}

/// Little-endian reader over a body whose size was checked first.
pub struct Reader<'a>(pub(crate) &'a [u8]);

impl Reader<'_> {
    pub fn take<const N: usize>(&mut self) -> [u8; N] {
        let mut out = [0u8; N];
        let n = N.min(self.0.len());
        out[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        out
    }
    pub fn u8(&mut self) -> u8 {
        self.take::<1>()[0]
    }
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.take())
    }
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.take())
    }
    pub fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.take())
    }
    pub fn i64(&mut self) -> i64 {
        i64::from_le_bytes(self.take())
    }
}

impl Wire for Request {
    fn code(&self) -> u8 {
        match self {
            Request::NewOrder { .. } => T_NEW,
            Request::Cancel { .. } => T_CANCEL,
            Request::Replace { .. } => T_REPLACE,
            Request::Kill { .. } => T_KILL,
            Request::Resume { .. } => T_RESUME,
            Request::Confirm { .. } => T_CONFIRM,
        }
    }

    fn put(&self, w: Writer) -> Writer {
        match *self {
            Request::NewOrder {
                cl_ord_id,
                side,
                price,
                quantity,
            } => w.u64(cl_ord_id).u8(side).i64(price).u64(quantity),
            Request::Cancel { cl_ord_id } => w.u64(cl_ord_id),
            Request::Replace {
                cl_ord_id,
                new_cl_ord_id,
                price,
                quantity,
            } => w.u64(cl_ord_id).u64(new_cl_ord_id).i64(price).u64(quantity),
            Request::Kill { target } | Request::Resume { target } => w.u32(target),
            Request::Confirm { through } => w.u64(through),
        }
    }

    fn size(code: u8) -> Option<usize> {
        Some(match code {
            T_NEW => 25,
            T_CANCEL | T_CONFIRM => 8,
            T_REPLACE => 32,
            T_KILL | T_RESUME => 4,
            _ => return None,
        })
    }

    fn read(code: u8, r: &mut Reader) -> Result<Self, DecodeError> {
        Ok(match code {
            T_NEW => Request::NewOrder {
                cl_ord_id: r.u64(),
                side: r.u8(),
                price: r.i64(),
                quantity: r.u64(),
            },
            T_CANCEL => Request::Cancel { cl_ord_id: r.u64() },
            T_REPLACE => Request::Replace {
                cl_ord_id: r.u64(),
                new_cl_ord_id: r.u64(),
                price: r.i64(),
                quantity: r.u64(),
            },
            T_KILL => Request::Kill { target: r.u32() },
            T_RESUME => Request::Resume { target: r.u32() },
            T_CONFIRM => Request::Confirm { through: r.u64() },
            t => return Err(DecodeError::UnknownType(t)),
        })
    }

    fn confirm(through: u64) -> Option<Self> {
        Some(Request::Confirm { through })
    }

    fn confirms(&self) -> Option<u64> {
        match *self {
            Request::Confirm { through } => Some(through),
            _ => None,
        }
    }
}

impl Wire for Report {
    fn code(&self) -> u8 {
        match self {
            Report::Ack { .. } => T_ACK,
            Report::Reject { .. } => T_REJECT,
            Report::Fill { .. } => T_FILL,
            Report::CancelAck { .. } => T_CANCEL_ACK,
            Report::KillState { .. } => T_KILL_STATE,
            Report::Confirmed { .. } => T_CONFIRMED,
        }
    }

    fn put(&self, w: Writer) -> Writer {
        match *self {
            Report::Ack {
                cl_ord_id,
                order_id,
            } => w.u64(cl_ord_id).u64(order_id),
            Report::Reject { cl_ord_id, reason } => w.u64(cl_ord_id).u16(reason as u16),
            Report::Fill {
                cl_ord_id,
                order_id,
                side,
                price,
                quantity,
                leaves,
                liquidity,
                match_id,
            } => w
                .u64(cl_ord_id)
                .u64(order_id)
                .u8(side)
                .i64(price)
                .u64(quantity)
                .u64(leaves)
                .u8(liquidity)
                .u64(match_id),
            Report::CancelAck {
                cl_ord_id,
                cancelled,
            } => w.u64(cl_ord_id).u64(cancelled),
            Report::KillState {
                target,
                killed,
                orders,
                quantity,
            } => w.u32(target).u8(killed).u64(orders).u64(quantity),
            Report::Confirmed { through, request } => w.u64(through).u64(request),
        }
    }

    fn size(code: u8) -> Option<usize> {
        Some(match code {
            T_ACK | T_CANCEL_ACK | T_CONFIRMED => 16,
            T_REJECT => 10,
            T_FILL => 50,
            T_KILL_STATE => 21,
            _ => return None,
        })
    }

    fn read(code: u8, r: &mut Reader) -> Result<Self, DecodeError> {
        Ok(match code {
            T_ACK => Report::Ack {
                cl_ord_id: r.u64(),
                order_id: r.u64(),
            },
            T_REJECT => {
                let cl_ord_id = r.u64();
                let code = r.u16();
                let reason = RejectReason::from_code(code).ok_or(DecodeError::BadReason(code))?;
                Report::Reject { cl_ord_id, reason }
            }
            T_FILL => Report::Fill {
                cl_ord_id: r.u64(),
                order_id: r.u64(),
                side: r.u8(),
                price: r.i64(),
                quantity: r.u64(),
                leaves: r.u64(),
                liquidity: r.u8(),
                match_id: r.u64(),
            },
            T_CANCEL_ACK => Report::CancelAck {
                cl_ord_id: r.u64(),
                cancelled: r.u64(),
            },
            T_KILL_STATE => Report::KillState {
                target: r.u32(),
                killed: r.u8(),
                orders: r.u64(),
                quantity: r.u64(),
            },
            T_CONFIRMED => Report::Confirmed {
                through: r.u64(),
                request: r.u64(),
            },
            t => return Err(DecodeError::UnknownType(t)),
        })
    }

    fn confirmed(through: u64, request: u64) -> Option<Self> {
        Some(Report::Confirmed { through, request })
    }

    fn as_confirmed(&self) -> Option<(u64, u64)> {
        match *self {
            Report::Confirmed { through, request } => Some((through, request)),
            _ => None,
        }
    }
}

/// A reader over the body if it has the size its type asks for.
fn sized(msg_type: u8, body: &[u8], want: usize) -> Result<Reader<'_>, DecodeError> {
    if body.len() != want {
        return Err(DecodeError::BadBody {
            msg_type,
            len: body.len(),
        });
    }
    Ok(Reader(body))
}

impl<Q: Wire> ClientMessage<Q> {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            ClientMessage::Logon {
                client_id,
                next_seq,
                last_received,
                heartbeat_ms,
            } => Writer::new(T_LOGON)
                .u32(client_id)
                .u64(next_seq)
                .u64(last_received)
                .u32(heartbeat_ms),
            ClientMessage::App { seq, request } => {
                request.put(Writer::new(request.code()).u64(seq))
            }
            ClientMessage::Heartbeat => Writer::new(T_HEARTBEAT),
            ClientMessage::Logout => Writer::new(T_LOGOUT),
        }
        .finish()
    }

    /// Decodes one frame's content (version, type and body, without the
    /// length prefix).
    pub fn decode(content: &[u8]) -> Result<Self, DecodeError> {
        let (msg_type, body) = header(content)?;
        Ok(match msg_type {
            T_LOGON => {
                let mut r = sized(msg_type, body, 24)?;
                ClientMessage::Logon {
                    client_id: r.u32(),
                    next_seq: r.u64(),
                    last_received: r.u64(),
                    heartbeat_ms: r.u32(),
                }
            }
            T_HEARTBEAT => sized(msg_type, body, 0).map(|_| ClientMessage::Heartbeat)?,
            T_LOGOUT => sized(msg_type, body, 0).map(|_| ClientMessage::Logout)?,
            t => {
                let size = Q::size(t).ok_or(DecodeError::UnknownType(t))?;
                let mut r = sized(t, body, 8 + size)?;
                ClientMessage::App {
                    seq: r.u64(),
                    request: Q::read(t, &mut r)?,
                }
            }
        })
    }
}

impl<R: Wire> ServerMessage<R> {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            ServerMessage::LogonAck {
                next_expected,
                next_seq,
            } => Writer::new(T_LOGON_ACK).u64(next_expected).u64(next_seq),
            ServerMessage::App { seq, report } => report.put(Writer::new(report.code()).u64(seq)),
            ServerMessage::Heartbeat => Writer::new(T_S_HEARTBEAT),
            ServerMessage::Logout {
                reason,
                leader_port,
                first_report,
            } => Writer::new(T_S_LOGOUT)
                .u16(reason as u16)
                .u16(leader_port)
                .u64(first_report),
        }
        .finish()
    }

    pub fn decode(content: &[u8]) -> Result<Self, DecodeError> {
        let (msg_type, body) = header(content)?;
        Ok(match msg_type {
            T_LOGON_ACK => {
                let mut r = sized(msg_type, body, 16)?;
                ServerMessage::LogonAck {
                    next_expected: r.u64(),
                    next_seq: r.u64(),
                }
            }
            T_S_HEARTBEAT => sized(msg_type, body, 0).map(|_| ServerMessage::Heartbeat)?,
            T_S_LOGOUT => {
                let mut r = sized(msg_type, body, 12)?;
                let code = r.u16();
                ServerMessage::Logout {
                    reason: LogoutReason::from_code(code).ok_or(DecodeError::BadReason(code))?,
                    leader_port: r.u16(),
                    first_report: r.u64(),
                }
            }
            t => {
                let size = R::size(t).ok_or(DecodeError::UnknownType(t))?;
                let mut r = sized(t, body, 8 + size)?;
                ServerMessage::App {
                    seq: r.u64(),
                    report: R::read(t, &mut r)?,
                }
            }
        })
    }
}

pub(crate) fn header(content: &[u8]) -> Result<(u8, &[u8]), DecodeError> {
    if content.len() < 2 || content.len() > MAX_FRAME {
        return Err(DecodeError::BadLength(content.len()));
    }
    if content[0] != VERSION {
        return Err(DecodeError::BadVersion(content[0]));
    }
    Ok((content[1], &content[2..]))
}

/// Splits a byte stream into frame contents. Bytes are pushed as they
/// arrive; [`FrameBuffer::next_frame`] returns each complete frame's content
/// (version, type and body). A bad length prefix is an error, after which the
/// stream cannot be resynchronised and the connection should be closed.
#[derive(Default)]
pub struct FrameBuffer {
    buf: Vec<u8>,
}

impl FrameBuffer {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    pub fn next_frame(&mut self) -> Result<Option<Vec<u8>>, DecodeError> {
        if self.buf.len() < 2 {
            return Ok(None);
        }
        let len = u16::from_le_bytes([self.buf[0], self.buf[1]]) as usize;
        if !(2..=MAX_FRAME).contains(&len) {
            return Err(DecodeError::BadLength(len));
        }
        if self.buf.len() < 2 + len {
            return Ok(None);
        }
        let content = self.buf[2..2 + len].to_vec();
        self.buf.drain(..2 + len);
        Ok(Some(content))
    }

    /// Bytes received but not yet returned as a frame.
    pub fn pending(&self) -> usize {
        self.buf.len()
    }
}

/// The content of an encoded frame (everything after the length prefix).
pub fn content(frame: &[u8]) -> &[u8] {
    frame.get(2..).unwrap_or(&[])
}
