//! An order-entry gateway in front of the order book: a versioned binary
//! protocol over TCP (`protocol`), sessions with sequence numbers, replay
//! and heartbeats (`gateway`, without I/O), the matching core (`exchange`),
//! a TCP server bound to loopback addresses (`server`) and a blocking client
//! (`client`). The protocol is described in `docs/protocol.md`.

pub mod client;
pub mod exchange;
pub mod feed;
pub mod gateway;
pub mod protocol;
pub mod server;
