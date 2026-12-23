# Security Policy

## Supported versions

No version has been released. Only the current `master` branch is maintained.

## Scope

SENTINEL is a simulator and analysis pipeline. It does not trade, place orders on any exchange or
handle credentials.

- The order-entry gateway (`engine/crates/gateway`, binary `sentinel-gateway`) listens on a TCP
  port and refuses to bind any address that is not a loopback address (127.0.0.1 by default), so
  only processes on the same machine can connect. It has no authentication: any local process can
  log on as any client id, including the operator id that may kill and resume other clients when
  per-client risk limits are configured ([docs/risk.md](docs/risk.md); the limits are off by
  default). Its per-client records are held in memory without a bound, so a
  local client can exhaust memory by sending requests for long enough; what one connection can
  have waiting, in either direction, is bounded, and the code that reads bytes from clients,
  peers and files is fuzzed ([docs/fuzzing.md](docs/fuzzing.md)). With `--wal DIR` it writes a log of every applied
  request and snapshots of its state to DIR, without a bound on their size; the files are
  checksummed against accidental corruption but neither encrypted nor authenticated, so anyone
  who can write to DIR can change the state the gateway recovers
  ([docs/durability.md](docs/durability.md)). With `--feed` it opens a second port, under the same
  loopback-only rule, for a market-data feed without authentication; each subscriber's queues are
  bounded. With `--metrics` it opens a third, also loopback only and without authentication, that
  answers `GET /metrics` with counts and latencies: it can change nothing and shows no client
  ids, prices or orders, limits a request to 8 KiB and one second, and serves eight at once
  ([docs/observability.md](docs/observability.md)). It is off by default. Its tests open ports on
  127.0.0.1 only. The protocol is described in
  [docs/protocol.md](docs/protocol.md).
- The replication library in the same crate (not started by the gateway binary) sends the log to
  replicas over in-process channels or over TCP, under the same loopback-only rule. Frames are
  checksummed against accidental damage but not authenticated: any local process that can reach a
  replica's port can send it records, and the monitor trusts each replica's report of its own
  state hash ([docs/replication.md](docs/replication.md)).
- The replicated sequencer in the same crate (not started by the gateway binary) runs its nodes
  on loopback ports only, one for the other nodes and one for clients, and when switched on one
  for the same kind of metrics endpoint, which also serves the times (no contents) of traced
  records. Messages between nodes
  carry checksums but are not authenticated: any local process that can reach a node's port can
  send it votes and records. A node serves at most 64 clients at once; connections to its port for
  peers are not limited. Its measurement tool writes logs only under a directory it creates in
  the system's temporary directory and removes it afterwards ([docs/consensus.md](docs/consensus.md)).
- The Byzantine-fault-tolerant ordering (`engine/crates/bft`) opens no port: it runs only in a
  seeded simulation. Its messages are signed with Ed25519 (`ed25519-dalek`, with strict
  verification) and its checkpoints hashed with SHA-256 (`sha2`). The simulation derives every
  replica's and client's key from the run's seed, so its keys are not secret; there is no key
  management, and the keys and members are fixed ([docs/bft.md](docs/bft.md)).
- The experiment scheduler (`engine/crates/jobs`, binary `sentinel-jobs`) runs its nodes on
  loopback ports only, without authentication: any local process that can reach one can submit
  jobs, or register as a worker and return results. A worker therefore starts only the programs
  named on its command line (`--allow`), but with any arguments and environment, so allowing an
  interpreter such as Python lets any local process run code as the user who started the worker.
  Start workers only while an experiment runs. The shared folder is trusted; its files are
  checked against accidental damage only ([docs/scheduler.md](docs/scheduler.md)).
- The one-command cluster (`engine/crates/cluster`) starts the parts above as processes on loopback
  ports it finds free, without authentication, for as long as its scenario runs. Its nodes also
  serve their committed log, orders and prices included, to any local process that connects to
  their tail port; no other program opens one. It writes under a folder of its own in the system's
  temporary directory, removed after a run that passes ([docs/cluster.md](docs/cluster.md)).
- No other Rust code opens a network connection or a port.
- `analysis/sentinel_analysis/data/fetch_binance_l2.py` reads Binance's public market-data REST
  endpoints when it is run by hand; no test calls it. The data is under Binance's own
  non-commercial terms, linked in the file.

## Reporting a vulnerability

Please open a GitHub issue describing the problem.
