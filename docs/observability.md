# Observability and latency

What a running gateway and a node of the replicated sequencer show about themselves, how the
numbers are checked, and the latency measured on one laptop. The code is in
`engine/crates/gateway/src/telemetry.rs` (series, text format, endpoint), `instruments.rs` (what is
measured) and `consensus_net.rs` (the nodes); standard library only.

## The endpoint

```
cargo run --release -p sentinel-gateway --bin sentinel-gateway -- --feed 127.0.0.1:7002 --metrics 127.0.0.1:7003
curl http://127.0.0.1:7003/metrics
```

The endpoint is off by default. It serves `GET /metrics` in the Prometheus text format (version
0.0.4) on a loopback address only; any other address is refused at start. It has no authentication
and can change nothing: any process on the machine can read the counts, which include no client
ids, prices or orders. A request may take one second and 8 KiB, eight are served at once, other
methods and paths get 405 and 404. The core thread only stores numbers in atomics; formatting and
sending happen on the endpoint's threads. No dashboard or collector is included.

**The gateway** (`sentinel_gateway_…`):

| Series | Kind | Meaning |
|---|---|---|
| `requests_total{kind}`, `reports_total{kind}`, `rejects_total{reason}`, `trades_total` | counter | What was applied and reported since the start; requests replayed from the log at a restart are not counted |
| `duplicate_requests_total`, `malformed_total` | counter | Requests ignored as already applied; connections closed for bytes that are not a message |
| `connections`, `feed_subscribers`, `inbound_queue` | gauge | Open connections; events waiting for the core thread |
| `feed_published_total` | counter | Market-data messages published once |
| `feed_queued_total`, `feed_dropped_total`, `feed_answers_total`, `feed_overrun_total` | counter | Per subscriber and summed: messages queued, messages dropped at a full queue, answers to requests, subscribers closed with too many answers unread |
| `log_records_total`, `log_syncs_total` | counter | Write-ahead log |
| `stage_seconds{stage}` | histogram | For each batch of received bytes that applied a request: `queue` (waiting for the core), `apply`, `log` (append and sync), `send` (handing its outputs to the clients' writer threads), `total` |

**A node of the replicated sequencer** (`sentinel_node_…`, one endpoint per node when the cluster
is started with `Observe { metrics: true, .. }`):

| Series | Kind | Meaning |
|---|---|---|
| `leader`, `term`, `last_index`, `durable_index`, `commit_index`, `applied_index`, `held_outputs`, `inbound_queue` | gauge | The node's state |
| `follower_lag{follower}` | gauge | Records of the leader's log that a follower has not acknowledged |
| `elections_total`, `leaderships_won_total`, `leaderships_lost_total` | counter | Elections started; terms led; terms lost to a later one |
| `snapshots_total`, `installs_sent_total`, `installs_taken_total` | counter | Snapshots written, sent to a follower, taken over from a leader |
| `messages_sent_total`, `messages_dropped_total` | counter | Messages to other nodes, and those dropped at a full queue |
| `step_seconds`, `queue_seconds`, `sync_seconds` | histogram | One step of the core thread; an event waiting for it; a sync on the sync thread |
| `commit_seconds`, `request_seconds` | histogram | On the leader: from appending a batch to its commit; from receiving it to handing its reports to the clients' writer threads |

Histogram buckets are 1, 2 and 5 times each power of ten from 1 µs to 5 s.

## Traces

With `Observe { trace_every: E, .. }` each node keeps the times at which every E-th record passed
its stages: received (leader), appended, durable, committed, applied, replied (leader). `GET /trace`
prints the last 1,024 as CSV, keyed by the record's index and term, so the rows of the nodes can be
joined. All nodes of a cluster run in one process and share one clock; across machines the times
would not be comparable. A record that is replaced, or whose node changes its role, is dropped from
the trace.

## Latency objectives

The objectives were written down before the first measurement. `consensus_bench latency` sends
requests on a schedule fixed in advance and counts each one's time from the moment it was due, so
a request that waits behind a stall counts in full. Two clients, 5 runs of 20 s each with a fresh
cluster, all requests pooled; one laptop (Intel i5-12450HX, Windows 11, release build), loopback
TCP, every node's log on the same SSD:

| Setting | Requests per second | Median: objective | measured | 99th percentile: objective | measured | 99.9th | Longest |
|---|---|---|---|---|---|---|---|
| 3 nodes, every record synced | 200 | 15 ms | 2.18 ms | 100 ms | 3.15 ms | 186 ms | 283 ms |
| 5 nodes, every record synced | 200 | 25 ms | 2.92 ms | 150 ms | 101 ms | 224 ms | 284 ms |
| 3 nodes, synced every 16 records | 1,000 | 15 ms | 6.12 ms | 60 ms | 10.4 ms | 13.2 ms | 41.8 ms |
| One gateway, no log | 5,000 | 1 ms | 0.038 ms | 5 ms | 0.151 ms | 0.48 ms | 4.1 ms |

All four are met. An early version, which still wrote to the log on the protocol thread, missed
the first one (99th percentile 111 ms). In the first two rows the 99th percentile depends on disk
stalls, which occurred in 1 of the 5 runs with 3 nodes and 3 of the 5 with 5; it is 87 to 174 ms in
those runs and 2.8 to 3.8 ms in the others. When the version before this one was measured, with
stalls in 2 of 5 runs each, the pooled figures were 61.6 and 98.0 ms. They say more about this disk
than about the program. That version, whose core thread wrote to the clients itself, had medians of
1.90, 2.75, 6.02 and 0.031 ms.

```
cargo run --release -p sentinel-gateway --bin consensus_bench -- latency --nodes 3 --rate 200 --clients 2 --runs 5 --seconds 20
```

Where the time goes (3 nodes, every record synced, 200 requests per second, medians over the last
1,024 records, from the arrival at the leader; `--trace 1`):

| Stage | Time |
|---|---|
| Appended on the leader | 0.05 ms |
| Appended on a follower | 0.18 ms |
| Durable on the leader | 0.96 ms |
| Committed | 1.85 ms |
| Reply written | 1.89 ms |
| Durable on a follower | 2.00 ms |
| Applied on a follower | 5.18 ms |

Almost all of it is disk: a commit waits for the leader's sync and the faster follower's. The
followers' syncs start 0.13 ms after the leader's and end about 1 ms after it; the cause was not
traced (all nodes share one disk). A follower applies a record when the next
message tells it of the commit.

**Cost of measuring.** Throughput with 3 nodes, with the endpoint on and every 100th record traced
against neither, in five pairs of alternating order: 0.1 to 0.6 % lower in the three pairs without
a disk stall; the other two differ by the stalls.

## Feed recovery under load

`feed_recovery` sends orders at a fixed rate to a gateway while four subscribers read slowly
through a small queue, so that they keep losing messages. Before, a subscriber's answers waited in
the queue that was full and were dropped with it; now they have a queue of their own. Medians of
5 runs of 5 s, the two servers in alternating order:

| Setting | Polls that found the subscriber in step: before | now | 99th percentile of a recovery: before | now |
|---|---|---|---|---|
| 20,000 requests per second, queue 2, reads every 2 ms | 43 % | 65 % | 365 ms | 70 ms |
| 40,000 requests per second, queue 8, reads every 5 ms | 0.3 % | 0.2 % | 161 ms | 121 ms |

Recovery got faster, but a subscriber that is too slow for the load stays behind: in the second
setting it is practically never in step.

## Limits

- One laptop, loopback only: network time is absent and all nodes compete for one disk.
- The counters start at zero with the process; nothing is stored, and no alert is raised.
- The gateway and the nodes have separate endpoints; the gateway binary does not start a cluster.
