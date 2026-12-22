//! An order-entry gateway in front of the order book: a versioned binary
//! protocol over TCP (`protocol`), sessions with sequence numbers, replay
//! and heartbeats (`gateway`, without I/O), the matching core (`exchange`),
//! a TCP server bound to loopback addresses (`server`), a blocking client
//! (`client`), and durability: a write-ahead log of applied requests
//! (`wal`), snapshots and recovery (`snapshot`) over a storage interface
//! (`storage`), replication of the state to replicas that check each
//! other (`replication`), and a replicated sequencer that survives the loss
//! of its leader (`consensus`). A server and a node can show counters,
//! latency histograms and traces of themselves (`instruments`,
//! `telemetry`). The protocol and the log are described in
//! `docs/protocol.md` and `docs/durability.md`.

pub mod client;
pub mod consensus;
pub mod consensus_net;
pub mod consensus_observers;
pub mod consensus_sim;
pub mod exchange;
pub mod feed;
pub mod feed_server;
pub mod follow;
pub mod gateway;
pub mod instruments;
pub mod intake;
pub mod linearizability;
pub mod machine;
pub mod outbox;
pub mod protocol;
pub mod replica_net;
pub mod replication;
pub mod risk;
pub mod server;
pub mod snapshot;
pub mod storage;
pub mod tail;
pub mod telemetry;
pub mod wal;
