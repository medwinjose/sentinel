//! Byzantine-fault-tolerant ordering of the gateway's requests: PBFT with
//! Ed25519 signatures among n = 3f + 1 replicas (`replica`), clients that
//! accept a result from f + 1 matching replies (`client`), evidence that
//! convicts a faulty replica and is checked from public keys (`proof`), the
//! replicated state (`exec`), and a seeded simulation with faulty replicas
//! and a lossy network that checks every run (`sim`). The design is
//! described in `docs/bft.md`.

pub mod client;
pub mod crypto;
pub mod exec;
pub mod faults;
pub mod keys;
pub mod msg;
pub mod net;
pub mod proof;
pub mod replica;
pub mod sim;
pub mod store;
pub mod wire;
