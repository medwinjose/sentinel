# A replicated sequencer with leader failover

The sequencer of [replication.md](replication.md) orders every request, so when it stops, the
exchange stops. This page describes a cluster of 3 or 5 nodes, each a gateway with its own
write-ahead log, that keeps one order of requests while nodes crash, restart and lose messages,
and elects a new leader when the leader fails. The protocol follows Raft (Ongaro and Ousterhout,
"In Search of an Understandable Consensus Algorithm", 2014). The code is in
`engine/crates/gateway/src/consensus.rs` (no I/O and no clock), `consensus_sim.rs` (a seeded
simulation of a whole cluster) and `consensus_net.rs` (threads and loopback TCP).

## How it works

- **Terms and elections.** Time is divided into numbered terms with at most one leader each. A
  follower that hears from no leader for a random 150 to 300 ms starts an election for the next
  term. A node votes at most once per term, and only for a candidate whose log is at least as
  up to date as its own (a later last term, or the same term and at least as long). The term and
  the vote are written to disk before the vote is sent. A candidate with the votes of a majority
  becomes leader.
- **The log.** The leader applies each request at once, as a single gateway does, and appends it
  to its log with its term. It sends the new records to each follower with the index and term of
  the record before them; a follower that does not hold that record refuses, and the leader
  steps back until the two logs agree. A follower acknowledges only records that are durable
  under its sync policy; when the policy does not sync every record, records left unsynced are
  synced by the node's timer at most every 10 ms. A record is committed when a majority holds it
  and it belongs to the leader's current term; a new leader appends an empty record so that it
  can commit in its term.
- **Outputs wait for the commit.** Every output to a client (reports, logon acknowledgements,
  heartbeats, logouts) is held until the state it shows is committed. Followers apply only
  committed records. A leader that learns of a later term drops the outputs it held, closes its
  clients' connections and rebuilds its state from its newest snapshot and the committed records,
  so nothing of a request that was not committed leaves a node.
- **Client redirection.** A node that is not the leader answers a logon with a logout whose
  reason is "not the leader" and whose body carries the leader's order port when it knows it
  (protocol version 3, [protocol.md](protocol.md)). The client logs on there and resends what was
  not acknowledged; the session's request numbers make a resent request a duplicate, not a new
  order.
- **Snapshots and compaction.** Every 10,000 committed records (configurable), a node whose
  applied state equals the committed state writes a snapshot with the term of the record it
  covers, and the log segments the snapshot covers are removed. A follower so far behind that the
  leader no longer holds the records it needs is sent the leader's newest snapshot.

Each record carries its term in the log ([durability.md](durability.md)), and the term, the vote
and the index where the log starts are kept in one file written atomically.

## How it is checked

`engine/crates/gateway/tests/consensus.rs`, run by `cargo test -p sentinel-gateway --test consensus`
from `engine/`, holds 16 tests: one vote per term kept across a restart; no vote for a log that is
less up to date; messages of an older term refused; a late copy of an append that does not remove
later records; a commit only with a majority of five; no commit of an earlier term's record by
counting the nodes that hold it; a follower that commits only records it has matched with the
leader; a leader that loses its leadership, rolls back and sends nothing uncommitted; redirection
to the leader; message encoding and damaged messages; clusters of 1, 3 and 5 nodes without faults;
seeded runs with faults; exact replay from a seed; every sync policy; a node that restarts after a
crash at every point of 60 records with snapshots and compaction; and the timer's sync interval.
`tests/linearizability.rs` holds 7 tests of the history check described below.
`tests/consensus_tcp.rs` starts three nodes on loopback TCP with their logs in temporary
directories, stops the leader and checks that another node takes over with every answered request
committed and answers the client after it reconnects (20 of 20 runs passed when run in parallel).

The protocol is also specified in TLA+ (`spec/Sequencer.tla`) and model-checked on small models
([formal-verification.md](formal-verification.md#the-replication-protocol)).

**The fault campaign.** `consensus_campaign` runs the simulation for a range of seeds. In each run
four clients send 500 requests each: new orders at eleven prices, and cancels of acknowledged
orders (a cancel of an order that has filled is rejected). Faults come one at a time from a
shuffled plan until every kind has happened:

- a crash of the leader at each phase of a commit: before it appends the record, after it appends
  and before it sends it, after a majority holds it and before the leader knows, and after the
  commit and before the reply;
- crashes and restarts of followers;
- partitions that isolate a minority of followers, or the leader with up to a minority;
- throughout, 10 % of messages lost, 5 % duplicated, and delays of 1 to 15 ms that reorder them.

A crash keeps a random part of each file's unsynced bytes. When the faults stop, the network
heals and every node restarts. Each run checks, while it runs, that no two nodes commit
different records at one index, that no term has two leaders (roles are read after every event),
and that no output leaves a node before the state it shows is committed; and at the end, that
every node's state equals one gateway applying the committed records, that each request was
applied once, and that each client received exactly a prefix of its reports in that state,
none twice. A run fails if a leader is not working within 10 election timeouts after the faults
stop, or a pending request is not answered within 20.

```
cargo run --release -p sentinel-gateway --bin consensus_campaign -- --nodes 3 --seeds 1001..1200
cargo run --release -p sentinel-gateway --bin consensus_campaign -- --nodes 5 --seeds 2001..2100
```

| Nodes | Sync | Runs | Failed | Leader crashes (by phase) | Follower crashes | Partitions | Slowest leader after faults | Slowest pending answered |
|---|---|---|---|---|---|---|---|---|
| 3 | every record | 200 | 0 | 210, 208, 209, 207 | 368 | 407 | 527 ms | 553 ms |
| 5 | every record | 100 | 0 | 107, 107, 106, 104 | 184 | 206 | 393 ms | 419 ms |
| 3 | every 16 records | 200 | 0 | 214, 214, 213, 217 | 376 | 414 | 304 ms | 536 ms |
| 5 | every 16 records | 100 | 0 | 107, 109, 105, 107 | 194 | 205 | 312 ms | 316 ms |

Times are simulated. Every run had a leader crash at each of the four phases. The output of seeds
1001 to 1010 is byte-identical with one thread and with the default number of threads.

**Planted bugs.** Each of six bugs planted in the node made a test fail and made runs of the
campaign fail (seeds 1 to 30): a vote granted twice in one term (6 of 30 runs failed with 3 nodes,
20 of 30 with 5); a commit without a majority (21, 25); a committed record truncated (30, 30); an
output sent before its commit (30, 30); a message of an older term accepted (8, 7); a vote for a
candidate whose log is not up to date (26, 23).

**Client histories.** The checks above compare the nodes with one gateway applying the committed
log, so they cannot see a bug in the matching code that every node shares. Each run therefore
also checks what the clients observed against a sequential model of the exchange written
separately from the order book and the gateway (`linearizability.rs`): price-time priority,
trades at the resting order's price, exchange order ids and match ids counting from 1, the
reject reasons, and per trade the resting order's fill, then the incoming order's. A run's
history is each request with the event at which it was first sent and the event at which its
answer arrived, and each client's received reports in order. It passes if some order of all
requests puts each one before every request sent after its answer arrived, and the model,
applying them in that order, gives every client exactly the reports it received (reports not yet
delivered at the end are allowed). The search tries every request that no unplaced request's
answer precedes, backtracks on a mismatch and never visits a state twice. The model agrees
report for report with the gateway's matching core on 20,000 seeded requests covering every
report kind and reject reason, and the check rejects histories built to break real-time order and
simulated histories with one report changed.

For these campaigns each node's clock runs at its own rate, drawn from 0.95 to 1.05, from its own
offset, and after half of their reconnections clients resend every request they have no answer
for, including those the leader already holds, which the gateway must ignore as duplicates.

```
cargo run --release -p sentinel-gateway --bin consensus_campaign -- --nodes 3 --seeds 5001..5200 --skew 0.05 --resend-all 0.5
cargo run --release -p sentinel-gateway --bin consensus_campaign -- --nodes 5 --seeds 6001..6100 --skew 0.05 --resend-all 0.5
```

The same commands with `--policy every16` give the runs with the log synced every 16 records.

| Nodes | Sync | Runs | Failed | Leader crashes (by phase) | Duplicate resends | Slowest leader after faults | Slowest check of a history |
|---|---|---|---|---|---|---|---|
| 3 | every record | 200 | 0 | 215, 221, 215, 217 | 1,441 | 457 ms | 0.82 s |
| 5 | every record | 100 | 0 | 108, 107, 107, 107 | 836 | 319 ms | 0.89 s |
| 3 | every 16 records | 200 | 0 | 208, 212, 211, 210 | 1,718 | 499 ms | 0.97 s |
| 5 | every 16 records | 100 | 0 | 110, 108, 111, 111 | 1,013 | 275 ms | 0.76 s |

Every history of the 600 runs (2,000 requests each) was linearizable, and every run passed the
other checks with a leader crash at each phase. The search never had to undo a placement: a
wrong choice disagrees with the next report at once. The output of the 200 three-node runs with
every record synced is byte-identical with one thread and with twelve. Leader and answer times
are simulated; the check's time is wall-clock time on one laptop.

Planted alone, on seeds 5001 to 5020 with 3 nodes: the book matching the newest order of a price
first, and the incoming order's fill reported at its own limit price, each failed all 20 runs and
were caught only by the history check; a resent request applied a second time and an output sent
before its commit failed all 20 by the other checks as well. A follower that commits past the
leader's commit index failed no run with 3 nodes, where a record that two nodes hold cannot be
lost, and 14 of 20 with 5 nodes; two unit tests catch it.

### The feed and replicas on the committed log

With `--subscribers F --replicas R` (`ObserverConfig` in `consensus_observers`), the simulation
also runs a market-data publisher and R divergence-checking replicas
([replication.md](replication.md)) that follow the committed log: each record is given to them
in index order once the simulation has seen it committed. The publisher is a gateway that
applies each record and publishes the market data it produces to F feed subscribers over a
channel of its own, which delays and reorders messages and, while the cluster's faults run,
loses and duplicates them as the nodes' channel does; the subscribers' retransmission and
snapshot requests go back over it, and each answer goes to every subscriber. The replicas
receive the records over ordered links with a fixed delay, as the replication module's links
are, and report their state hashes at checkpoints to a monitor. They draw from a generator of
their own and add nothing to the cluster's events, so a run's report is the same with or
without them. After a run, they run on without faults until every subscriber is in step with
the publisher, and then every subscriber's book must equal the committed state's book, every
replica's state and the publisher's must equal the committed state, and no replica may have
been flagged.

`tests/consensus_observers.rs` holds 8 tests, one of them a longer check run by name. With 3
subscribers and 3 replicas checking every 50 records, the 600 runs above (seeds 8001 to 8200
with 3 nodes and 8201 to 8300 with 5, each with both sync policies) passed every check, and the
campaign's output was byte-identical to the same runs without observers and to the commit before
the observers were added. Over the 600 runs the subscribers received 11.2 million feed messages,
of which 384,000 were lost and 172,000 duplicated, opened 775,700 gaps and recovered from every
one, 3,025 of them by snapshot; the replicas agreed at 24,000 checkpoints and none was flagged.
On seeds 8301 to 8320, a replica planted to apply record 133 wrongly was flagged at checkpoint
140 and rebuilt in every run, and a publisher planted not to apply record 130 left subscribers
with a wrong book in every run. Of 10 bugs planted in the observers, 9 made a test fail; the
tenth, which removes the final settling, changes nothing in these runs, because the cluster's
run already continues for 1.7 s without faults after the last answer.

## Measurements

`consensus_bench` (from `engine/`) starts a cluster on loopback TCP, each node on its own threads
with its log and snapshots in a directory the program creates under the system's temporary
directory and removes afterwards:

```
cargo run --release -p sentinel-gateway --bin consensus_bench -- failover --nodes 3 --runs 50
cargo run --release -p sentinel-gateway --bin consensus_bench -- throughput --nodes 3 --policy always
```

One laptop (Intel i5-12450HX, 12 logical CPUs), Windows 11, release build; every node's log on
the same SSD. A disk sync of the log took a median of 0.9 to 2.4 ms on this machine, with single
syncs of up to 0.6 s ([durability.md](durability.md)).

**Failover** (50 runs each; in each run the cluster starts, a client sends 20 requests to the
leader, the leader is stopped, and the time is taken until another node is leader and has
committed a record in its own term; the last two columns add the client's reconnection and one
answered request):

| Nodes | Failover: min | median | 90th percentile | max | To the first answer: median | max |
|---|---|---|---|---|---|---|
| 3 | 167 ms | 222 ms | 457 ms | 1,295 ms | 227 ms | 1,300 ms |
| 5 | 171 ms | 218 ms | 259 ms | 482 ms | 223 ms | 487 ms |

A failover takes at least one election timeout (150 to 300 ms). In the slowest run with three
nodes the first leader to commit after the stop held term 6: terms 2 to 5 passed without a
leader that committed.

**Throughput** (four clients, each keeping 16 requests outstanding, for 10 s; three runs each;
requests answered per second, and the time from sending a request to its answer, which with 64
requests outstanding is mostly time spent waiting behind the others):

| Nodes | Sync | Requests per second | Median time to answer | 99th percentile |
|---|---|---|---|---|
| 3 | every record | 400 to 410 | 153 to 157 ms | 179 to 269 ms |
| 5 | every record | 281 to 283 | 218 to 223 ms | 280 to 298 ms |
| 3 | every 16 records | 5,349 to 5,606 | 10.9 ms | 18 to 22 ms |
| 5 | every 16 records | 1,721 to 3,738 | 15.4 to 17.4 ms | 78 to 144 ms |

With a sync for every record, the syncs of the leader and the followers set the rate. In one of
the twelve runs (three nodes, syncs every 16 records) the followers elected a new leader with no
fault injected, and the clients moved to it. The tool records the longest time a node's core thread
spent on one event: 135 to 269 ms in that run, and up to 164 ms in runs without an election. A
leader whose thread is held that long sends no heartbeat within a follower's election timeout.
The syncs on that thread are the likely cause (single syncs of up to 0.6 s were measured on this
machine); the steps were not broken down further. Of the five-node runs with syncs every 16 records, the two slower ones were also the two
with the longest steps (155 and 164 ms, against 66 ms); that variation was not traced further.

## Limits

- The cluster's members are fixed when it starts; there is no change of membership.
- Nodes are assumed to fail by stopping. A node that lies is not tolerated; the separate
  Byzantine-fault-tolerant ordering of [bft.md](bft.md) tolerates such nodes, so far in a
  simulation only. Messages between nodes carry checksums but are not
  authenticated, and the ports have no authentication.
- A node writes a snapshot only when its applied state equals its committed state. The leader
  applies requests before they commit, so under a steady stream of requests it may not snapshot,
  and its log is then not compacted until the stream pauses.
- A follower's snapshot is sent whole in one message.
- The log is synced on the thread that runs the protocol. A sync that takes longer than the
  election timeout (measured above) delays heartbeats and can start an election in a cluster with
  no fault.
- All nodes run on one machine on loopback addresses; the measurements are of one laptop.
- The simulation covers the sequencer cluster, its clients, and a feed publisher and replicas
  that follow the committed log. The publisher and replicas are not members of the cluster: they
  are fed what the simulation sees committed, not by a node over the network, and the replicas'
  links do not lose messages. The TCP layer is tested only by the loopback tests.
- The gateway binary does not start a cluster; the cluster is used by the tests, the campaign
  and the measurement tool.
