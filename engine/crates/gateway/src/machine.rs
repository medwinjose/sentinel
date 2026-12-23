//! What the sessions, the write-ahead log and the replicated sequencer
//! carry: a deterministic state machine that takes numbered requests from
//! clients and answers with reports. The exchange is one
//! ([`Exchange`](crate::exchange::Exchange)); the types without a parameter
//! (`Gateway`, `Record`, `Node`, `Client`) are those of the exchange.

use std::fmt::Debug;

use crate::gateway::{GatewayConfig, GatewayStats};
use crate::protocol::{DecodeError, Reader, Writer};
use crate::snapshot::{Dec, DecResult, Enc};

/// A request or a report as it travels in a frame: a message type of its
/// own and a body of a size fixed by the type.
pub trait Wire: Copy + Debug + PartialEq + Eq + Send + Sync + 'static {
    /// The frame's message type. Requests use 0x10 to 0x7F or the
    /// exchange's, reports 0x90 to 0xFF or the exchange's; the session
    /// messages have the others.
    fn code(&self) -> u8;
    /// Appends the body that follows the sequence number.
    fn put(&self, w: Writer) -> Writer;
    /// The size of that body, `None` for a type that is not one of these.
    fn size(code: u8) -> Option<usize>;
    /// Reads a body whose size was checked.
    fn read(code: u8, r: &mut Reader) -> Result<Self, DecodeError>;

    /// Among requests: the one by which a client confirms that it has stored
    /// its reports up to number `through`, which the sessions then forget.
    /// `None` for a machine whose sessions keep every report.
    fn confirm(_through: u64) -> Option<Self> {
        None
    }
    /// The number in such a request; `None` for any other.
    fn confirms(&self) -> Option<u64> {
        None
    }
    /// Among reports: the answer to it, that the reports up to `through`
    /// are forgotten and that it was the client's request `request`.
    fn confirmed(_through: u64, _request: u64) -> Option<Self> {
        None
    }
    /// The two numbers in such a report; `None` for any other.
    fn as_confirmed(&self) -> Option<(u64, u64)> {
        None
    }
}

/// A deterministic state machine: the state after a request depends on the
/// requests before it and their order, on nothing else.
pub trait Machine: Sized + Send + 'static {
    type Request: Wire;
    type Report: Wire;

    fn start(cfg: &GatewayConfig) -> Self;
    /// Applies one request of `client`; the reports, each with the client it
    /// goes to.
    fn apply(&mut self, client: u32, request: Self::Request) -> Vec<(u32, Self::Report)>;
    /// The canonical encoding of the state: equal states, equal bytes.
    fn encode(&self, e: &mut Enc);
    fn decode(d: &mut Dec, cfg: &GatewayConfig) -> DecResult<Self>;

    /// Called after the requests of one step were applied by a node of a
    /// cluster, which passes nothing on but reports.
    fn discard_side_outputs(&mut self) {}
    fn count_request(stats: &mut GatewayStats, _request: &Self::Request) {
        stats.requests += 1;
    }
    fn count_report(_stats: &mut GatewayStats, _report: &Self::Report) {}
}
