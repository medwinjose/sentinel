# Running it

The programs of SENTINEL, what each needs, which ports and files it uses, and what to do when one
stops. Everything runs on one machine: every port refuses an address that is not a loopback address,
and most have no authentication ([SECURITY.md](../SECURITY.md)). Commands are for `engine/` unless a
line says otherwise. How the parts fit together is in [architecture.md](architecture.md).

## Programs

| To do this | Command | Page |
|---|---|---|
| Run the market simulation once, or over many seeds | `cargo run --release -p sentinel-agents --bin sentinel-sim -- run --seed 42`, `sweep`, `phase-boundary`, `book-shape` | [threat-model](threat-model.md) |
| Compare ways of reading depth | `… -p sentinel-agents --bin depth-trust` | [depth-trust](depth-trust.md) |
| Start one gateway | `… -p sentinel-gateway --bin sentinel-gateway` | [protocol](protocol.md) |
| Start the whole exchange, with failures, and check it | `… -p sentinel-cluster` | [cluster](cluster.md) |
| The same with a replica that lies | `… -p sentinel-cluster -- byzantine` | [bft](bft.md) |
| Run experiments that survive lost workers | `… -p sentinel-jobs --bin sentinel-jobs -- local` | [scheduler](scheduler.md) |
| Replay a day of exchange data | `… -p sentinel-backtest --bin sentinel-backtest -- replay` | [backtester](backtester.md) |
| Search for faults in the ordering protocols | `consensus_campaign`, `bft_campaign`, `bft_restarts`, `jobs_campaign` | [consensus](consensus.md), [bft](bft.md), [scheduler](scheduler.md) |
| Measure | `consensus_bench`, `bft_bench`, `replication_bench`, `wal_throughput`, `long_run`, `feed_recovery`, `risk_bench`, `latency_study`, `tail_latency_harness` | the page of each part |
| Check the specifications | `python spec/check.py --tla2tools JAR`, from the repository's root | [formal-verification](formal-verification.md) |

`…` stands for `cargo run --release`. The options of each program are listed at the top of its source
file, `engine/crates/<crate>/src/bin/<program>.rs` (for the cluster, `engine/crates/cluster/src/main.rs`).
A program ends with exit code 0 only if it did what was asked and, where it checks something, every
check held.

## One gateway

```bash
cargo run --release -p sentinel-gateway --bin sentinel-gateway -- \
    --bind 127.0.0.1:7001 --feed 127.0.0.1:7002 --metrics 127.0.0.1:7003 --wal ./wal
```

| Port | Default | Serves |
|---|---|---|
| Orders | 127.0.0.1:7001 | clients ([protocol.md](protocol.md)); at most 64 at once |
| Market data | off, `--feed` | subscribers ([protocol.md](protocol.md#market-data-feed)); at most 64 |
| Metrics | off, `--metrics` | `GET /metrics` ([observability.md](observability.md)) |

It prints what it recovered and the addresses it listens on, and runs until it is stopped.

**Choose before the first start:**

- **A log directory or none.** Without `--wal` a restart loses the book and every session.
- **How often to sync.** `--fsync always`, the default, loses no acknowledged request, whatever stops
  the machine. `every:N` and `never` are faster and lose nothing when only the process dies, but may
  lose acknowledged requests when the power fails ([durability.md](durability.md#sync-policies-and-what-survives-a-crash)).
- **Limits on clients.** They are off unless named ([risk.md](risk.md)). They are not kept in the log, so
  **every restart must name the same ones**; with others the log may not give the state it gave before.

**Stopping it.** Stop the process; there is no command for it, and none is needed. What was acknowledged is
in the log under the policy chosen.

**Starting it again** on the same directory gives the state back. Clients log on again with the number of
their last report and are sent what they missed; feed subscribers begin with a snapshot. Only one
gateway may use a directory at a time. The program does not check this.

## When it does not start

The start fails, and changes nothing, if the log is damaged in a way that a crash cannot explain. The
message names the file and the byte.

| Message is about | What happened | What to do |
|---|---|---|
| a torn tail (a note, not an error) | a crash cut off the last append | nothing: it was never acknowledged under `always` |
| a skipped snapshot (a note) | the newest snapshot is damaged, the one before it was used | nothing; keep the file if you want to know why |
| a checksum, a number out of order, a missing segment | a file was changed, lost or damaged | stop, copy the directory, find out why; removing files by hand gives up the requests in them |
| an address | it is not a loopback address, or the port is taken | choose another |

The rules are in [durability.md](durability.md#recovery).

## Disk and memory

A gateway keeps two snapshots and the log since the older one. With clients that confirm their reports, as
the ones here do, 20 million requests took 73 MB of files and 0.7 MB of memory; without
confirmations 1 million took 189 and 118 MB ([durability.md](durability.md#a-long-run)). A node of the
replicated sequencer keeps a second copy of the state in memory ([consensus.md](consensus.md)).

The cluster, the benchmarks and the tests write under folders of their own in the system's temporary
directory and remove them. `sentinel-cluster` keeps its folder when a check fails, and says where; with
`--dir` it always does.

## Watching it

With `--metrics`, these say most ([every series](observability.md#the-endpoint)):

| Series | Worth a look when |
|---|---|
| `sentinel_gateway_inbound_queue` | it keeps growing: requests come faster than they are applied |
| `sentinel_gateway_stage_seconds{stage="log"}` | it rises: the disk is slow, and every answer waits for it |
| `sentinel_gateway_feed_dropped_total` | it rises: a subscriber is too slow for the load |
| `sentinel_gateway_malformed_total` | it is not 0: a client speaks another version or sends rubbish |
| `sentinel_node_elections_total` | it rises without a node having stopped: the nodes do not hear from their leader in time |
| `sentinel_node_follower_lag` | it does not come back: a follower is away or too slow |

No collector, dashboard or alert is included.

## Failures of the replicated exchange

| What fails | What happens | What to do |
|---|---|---|
| A follower | nothing for the clients | start it again on its directory; it catches up |
| The leader | another node leads after 0.2 s at the median; clients log on there and send again what was not answered | the same |
| A majority of nodes, or their disks | no request is answered until a majority is back; nothing acknowledged is lost | start them again |
| A replica that holds a wrong state | found at the next comparison and rebuilt from one that agrees | look for the cause: the same record gave another state |
| A member that lies, in the crash-tolerant cluster | not noticed | use the ordering that tolerates it ([bft.md](bft.md)) |
| A member that lies, in the Byzantine-tolerant ordering | excluded on a proof that anyone can check, if its fault leaves one | replace the group: members and keys are fixed at the start |

There is no program that starts a cluster to stay: `sentinel-cluster` starts one, takes it through its
scenario and stops it. A program of one's own can start nodes with
`sentinel_gateway::consensus_net::start_node`.
