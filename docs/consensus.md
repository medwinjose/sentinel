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
  so nothing of a request that was not committed leaves a node. A leader that a partition has cut
  off may not know that another was elected, and its state may be behind what a client has already
  seen; before it refuses a logon as invalid it therefore has an empty record committed, which
  only the real leader can do.
- **Client redirection.** A node that is not the leader answers a logon with a logout whose
  reason is "not the leader" and whose body carries the leader's order port when it knows it
  (protocol version 4, [protocol.md](protocol.md)). The client logs on there and resends what was
  not acknowledged; the session's request numbers make a resent request a duplicate, not a new
  order.
- **Snapshots and compaction.** Every 10,000 committed records (configurable), a node writes a
  snapshot of the committed state with the term of the record it covers, and the log segments the
  snapshot covers are removed. With the disk work off the protocol thread, a leader's log waits
  for a follower that still answers and is a little behind, for up to 20 snapshots' worth of
  records. A follower so far behind that the leader no longer holds the records it needs is sent
  the leader's newest snapshot.
- **Disk work off the protocol thread.** On TCP, one thread per node writes and syncs the log
  and another builds and writes the snapshots and removes the files they cover
  (`NodeConfig::deferred_sync`; off, the node does all of it itself). The
  node hands over one batch of records at a time and goes on handling messages; records that
  arrive meanwhile stay in memory and go into the next batch. A write is held up while the disk
  flushes, on Windows also when it is another file that is flushed. A record
  counts as durable, for the leader's own vote and for a follower's acknowledgement, only when a
  sync that covers it is reported done, and a report about records that were replaced since is
  ignored. The log is compacted only when the snapshot that covers it is reported written. A node whose own thread
  was held for more than 25 ms handles the messages that were waiting before it runs its timers,
  so that it does not judge its leader dead while heartbeats lie unread. The file with the term
  and the vote, written in an election, and the cut of records that a new leader replaces stay on
  the protocol thread.
- **Snapshots from a second copy.** The snapshot thread keeps a copy of the state of its own. A
  snapshot job carries the records committed since the last snapshot (at most 250,000), and the
  thread applies them to its copy and encodes that, so the node never encodes its state and a
  leader can take snapshots while requests wait for their commit. It costs the memory of a second
  state and the work of applying each record twice.
- **Clients at the pace of the commits.** What a client sent keeps its place in the queue in front
  of the node ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)) until the
  requests in it are committed, so a client that never pauses fills its own socket and not the
  leader's memory.

Each record carries its term in the log ([durability.md](durability.md)), and the term, the vote
and the index where the log starts are kept in one file written atomically.

## How it is checked

`engine/crates/gateway/tests/consensus.rs`, run by `cargo test -p sentinel-gateway --test consensus`
from `engine/`, holds 35 tests: one vote per term kept across a restart; no vote for a log that is
less up to date; messages of an older term refused; a late copy of an append that does not remove
later records; a commit only with a majority of five; no commit of an earlier term's record by
counting the nodes that hold it; a follower that commits only records it has matched with the
leader; a leader that loses its leadership, rolls back and sends nothing uncommitted; redirection
to the leader; message encoding and damaged messages; clusters of 1, 3 and 5 nodes without faults;
seeded runs with faults; exact replay from a seed; every sync policy; a node that restarts after a
crash at every point of 60 records with snapshots and compaction; the timer's sync interval; a candidate that
is behind and does not put off an election; no committed record asked for again; and a leader that stops
when it meets another leader of its term.
Ten of them cover the disk threads: a follower that does not acknowledge, and a leader that does not
commit, before the sync is done; one sync at a time, covering only what was written when it was
issued; reports about replaced records ignored; a log compacted only when its snapshot is written
and kept for a live follower that is behind;
a late snapshot that does not replace a newer one; a failed sync or snapshot that stops the node;
and seeded runs with faults and slow disks. The last checks that a leader refuses a logon that
does not fit its state only once a majority has confirmed that it still leads.
`tests/linearizability.rs` holds 8 tests of the history check described below.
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

With the disk work off the protocol thread (above), the simulated disk takes 1 to 10 ms for a
sync or a snapshot file, 200 to 600 ms for 2 % of them, and a crash loses what is under way:

```
cargo run --release -p sentinel-gateway --bin consensus_campaign -- --nodes 3 --seeds 9701..9900 --skew 0.05 --resend-all 0.5 --deferred-sync
cargo run --release -p sentinel-gateway --bin consensus_campaign -- --nodes 5 --seeds 9901..10000 --skew 0.05 --resend-all 0.5 --deferred-sync
```

These and seeds 10001 to 10200 with 3 nodes and 10201 to 10300 with 5, each also with a sync every
16 records, are 1,200 runs; every check passed, client histories included. An earlier version
failed two of the first 600: a leader cut off by a partition refused a client's logon from an
outdated state. That is the refusal that now waits for a commit.

With the snapshots built from a second copy of the state (above), 600 further runs (seeds 11001 to
11200 with 3 nodes, 11201 to 11300 with 5, each with both sync policies, with a feed and replicas)
pass as well, and each of the 9,761 snapshots written in them is byte for byte the state of a
gateway that applied the same committed records.

**Planted bugs.** Each of six bugs planted in the node made a test fail and made runs of the
campaign fail (seeds 1 to 30): a vote granted twice in one term (6 of 30 runs failed with 3 nodes,
20 of 30 with 5); a commit without a majority (21, 25); a committed record truncated (30, 30); an
output sent before its commit (30, 30); a message of an older term accepted (8, 7); a vote for a
candidate whose log is not up to date (26, 23). Each of 14 more planted in the disk hand-over
and the refusal of a logon made a unit test fail, and so did 23 of 24 planted in the second copy,
the hand-over of the log's writes and the pacing of clients, five of them only after a further
test was written; the last removes a condition that always holds.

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
| 3 | 166 ms | 203 ms | 258 ms | 505 ms | 208 ms | 510 ms |
| 5 | 166 ms | 200 ms | 334 ms | 626 ms | 205 ms | 632 ms |

A failover takes at least one election timeout (150 to 300 ms), and more when votes split.

**Throughput** (four clients, each keeping 16 requests outstanding, for 10 s; five runs each, in
alternating order with the disk work on its own threads and, `--sync-thread off`, on the thread
that runs the protocol):

| Nodes | Sync | Disk work | Requests per second: median (range) | Median time to answer | Runs with an election |
|---|---|---|---|---|---|
| 3 | every record | own threads | 12,401 (3,859 to 12,459) | 4.7 to 5.0 ms | 0 of 5 |
| 3 | every record | protocol thread | 316 (180 to 432) | 146 to 151 ms | 1 of 5 |
| 5 | every record | own threads | 9,522 (5,023 to 9,564) | 6.3 ms | 0 of 5 |
| 5 | every record | protocol thread | 291 (287 to 304) | 205 to 216 ms | 0 of 5 |
| 3 | every 16 records | own threads | 12,762 (5,753 to 12,854) | 4.6 to 4.7 ms | 0 of 5 |
| 3 | every 16 records | protocol thread | 5,937 (3,659 to 6,316) | 9.7 to 9.9 ms | 1 of 5 |
| 5 | every 16 records | own threads | 9,513 (8,003 to 9,623) | 6.3 ms | 0 of 5 |
| 5 | every 16 records | protocol thread | 4,241 (1,007 to 4,570) | 13.6 to 15.0 ms | 3 of 5 |

Most of the gain comes from syncing all records that arrive during one sync with the next. No
fault is injected in these runs, so every election is one that a slow disk caused: a leader whose
thread waits for the disk sends no heartbeats. Three operations had to leave the protocol thread
before the elections stopped: the log's syncs, the snapshot files, and writes to the log while it
is being flushed, which Windows held up for as long as 217 ms in a run with a competing disk load.
With only the first moved, 9 of 20 runs still had an election; with the first two, 4 of 20. The
lowest rates are runs in which the disk itself stalled, which every arrangement pays for.

**A flood** (two clients that send new orders without waiting for answers, each cancelled 200
orders later, for 10 s, and a third client that sends an order every 20 ms; usual timeouts):

```
cargo run --release -p sentinel-gateway --bin consensus_bench -- flood --clients 2 --seconds 10 --runs 20
```

| Build and processors | Runs | Runs with an election | Longest step of the protocol thread |
|---|---|---|---|
| Release, Windows, 12 | 20 | 0 | 8 to 23 ms |
| Release, Linux, 2 | 20 | 0 | 8 to 17 ms |
| Unoptimised, Linux, 2 | 20 | 0 | 46 to 71 ms |
| Before the second copy: release, Windows, 12 | 3 | 3 | 407 to 2,146 ms |

The nodes committed up to 6.2 million requests in a run. Steps are counted from the start of the
flood; the first election before it took up to 139 ms on Windows in other runs, when the disk was
slow to store a vote. Throughput as in the table above did not
change measurably (14,358 requests per second against 14,132 before, medians of four alternating
runs of 5 s each with every record synced).

The table was measured before a thread per client took over the writing of answers; with 3 nodes
that version answers 5 to 8 % more requests per second ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)).
The time to answer at a fixed request rate is in
[observability.md](observability.md#latency-objectives).

## Limits

- The cluster's members are fixed when it starts; there is no change of membership.
- Nodes are assumed to fail by stopping. A node that lies is not tolerated; the separate
  Byzantine-fault-tolerant ordering of [bft.md](bft.md) tolerates such nodes and signs its
  messages. Here messages between nodes carry checksums but are not
  authenticated, and the ports have no authentication.
- With the disk work on the protocol thread, a node writes a snapshot only when its applied state
  equals its committed state. Its leader applies requests before they commit, so under a steady
  stream of requests it may not snapshot, and its log is then not compacted until the stream
  pauses.
- A follower's snapshot is sent whole in one message, and the follower reads and writes it on its
  protocol thread.
- A disk stall no longer holds up the protocol, but no request commits while a majority's disks
  are stalled. The file with the term and the vote is still written on the protocol thread: an
  election on a stalled disk took it up to 0.27 s.
- All nodes run on one machine on loopback addresses; the measurements are of one laptop.
- A node serves at most 64 clients at once. Its port for other nodes accepts any number of
  connections. With the disk work on the protocol thread, a client that sends without pause can
  load the nodes so much that they elect a new leader
  ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)).
- The simulation covers the sequencer cluster, its clients, and a feed publisher and replicas
  that follow the committed log. The publisher and replicas are not members of the cluster: they
  are fed what the simulation sees committed, not by a node over the network, and the replicas'
  links do not lose messages. The TCP layer is tested only by the loopback tests.
- The gateway binary does not start a cluster. One command starts one with everything around it
  ([cluster.md](cluster.md)); otherwise the cluster is used by the tests, the campaign
  and the measurement tool.
