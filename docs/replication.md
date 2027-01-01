# Replication: a sequencer, replicas and divergence checks

The gateway's matching state can be copied to replicas that apply the same requests in the same
order and check each other. The design follows state-machine replication: the order book is
deterministic, so every copy that applies the same log reaches the same state, and copies whose
state differs show a fault. The code is in `engine/crates/gateway/src/replication.rs` (no I/O)
and `replica_net.rs` (threads and loopback TCP).

## How it works

- **Sequencer.** The gateway with its write-ahead log ([durability.md](durability.md)). It applies
  requests in the order it receives them, and each applied request becomes a log record with a
  global sequence number. Records go to replicas only after the log has committed them, so a
  replica never holds a request the sequencer could lose in a crash.
- **Replicas.** Each replica is a single-threaded copy of the gateway state. It receives frames of
  log records, checks each frame's checksum and each record's checksums and sequence number, and
  applies the records in order. Every K records (a checkpoint) it reports a hash of its whole
  state: the book, the order maps, and each client's request number and report journal.
- **Monitor.** Beside the sequencer, the monitor collects the hashes. When every voting replica
  has reported a checkpoint, the hash held by a strict majority of them is the agreed one. A
  replica with another hash is flagged with the evidence (replica, checkpoint, its hash, the
  majority's hash) and taken out of the vote. With no strict majority nothing is flagged or
  rebuilt, and the checkpoint is reported as having none.
- **Rebuild.** A flagged replica is rebuilt from a replica that agreed at the last decided
  checkpoint: that replica sends its whole state, the monitor forwards it with its hash, and the
  log's records after it follow from the sequencer's log. The rebuilt replica reports the hash of
  the state it installed; when it equals the hash of the state sent, the replica votes again from
  the next checkpoint, where the records applied after the copy are checked like anyone else's.
- **Restart.** A replica that crashed restarts empty and is rebuilt either by state transfer, as
  above, or by replaying the whole log. A replay is checked at every checkpoint already decided,
  and the replica votes again once it has reached the newest.
- **Lost and damaged frames.** A frame or record that fails its checksum is never applied, and
  neither is a record that does not follow the last one applied. The replica asks for the records
  from its next sequence number, and the sequencer resends them from its log. If the replica asks
  before confirming a state it was sent, the state is sent again.

Frames are length-prefixed and carry a CRC-32 of their content. Replicas run on the caller's
thread, on their own threads behind channels, or as servers on loopback TCP ports (non-loopback
addresses are refused, as for the gateway).

## How it is checked

`engine/crates/gateway/tests/replication.rs`, run by `cargo test -p sentinel-gateway --test replication`
from `engine/`. The voting and rebuilding rules are also specified in TLA+ (`spec/Divergence.tla`,
[formal-verification.md](formal-verification.md#the-replication-protocol)). Request streams are
seeded: four clients send 5,000 new orders, cancels and replaces, some invalid; checkpoints every
50 records.

- **Agreement.** In 20 runs each with 1, 3 and 5 replicas, every checkpoint is decided by all
  replicas with the hash of a single gateway that applied the same requests directly, and at
  the end the sequencer and every replica hold that gateway's state byte for byte. The same holds
  with replicas on threads and over loopback TCP.
- **A faulty replica.** In 20 runs one of three replicas applies one request wrongly (one more lot,
  or a cancel of another order). It is flagged at the first checkpoint after the fault and at no
  other, no honest replica is flagged, it is rebuilt, and every replica ends with the reference
  state. A fault that changes no state cannot be seen, so the tests use faults that change it
  before the next checkpoint. Five replicas catch two faulty ones. With three replicas, two faults
  that disagree with each other give no majority, and nothing is flagged or rebuilt; two faults
  that agree outvote the honest replica, which is then flagged (a test states this limit). When
  two of five replicas are wrong in different ways, both are rebuilt from replicas that agreed. A
  rebuild whose source goes down asks another replica, and a report from before a crash does not
  judge the replica that restarted.
- **Damaged frames.** Every one of the 17,960 single-bit flips of a frame of 40 records is
  rejected and the frame is asked for again; a frame that overlaps records already applied has
  them skipped. In 20 runs with 1 % of frames damaged at random (1,015
  frames), and in 10 runs with 10 % damaged and a faulty replica (5,587 frames), every checkpoint
  is decided correctly and all replicas end with the reference state.
- **Crash and restart.** In 20 runs for each way of rejoining, a replica is stopped at a random
  record and restarted empty a few records later; it is rebuilt, votes again no later than the
  checkpoint after the restart, and ends with the reference state.
- **The write-ahead rule.** When the log cannot sync, the batch is not sent to any replica.
- **Planted bugs.** Each of 12 bugs planted in the monitor, the replica and the log commit made a
  test fail: hashes not compared, a plurality in place of a strict majority, a rebuild without the
  log after the state, frame checksums not checked, gaps not detected, records already applied
  not skipped (two ways), records sent after a failed commit, the installed state's hash not
  compared, a damaged state not resent, the log sent to a replica that is waiting for a state, and
  a replay accepted at its first matching checkpoint. A thirteenth, a rebuild from a replica that
  did not agree, left every test passing (the runs still ended with the correct state); the test
  of rebuilds from replicas that agreed was added for it and fails on it.

## Measurements

`replication_bench` (from `engine/`):

```
cargo run --release -p sentinel-gateway --bin replication_bench -- throughput
cargo run --release -p sentinel-gateway --bin replication_bench -- recovery
```

The sequencer's log is kept in memory, without a disk sync, so these figures are for the
replication path alone; with a log on disk, the sync of each batch dominates
([durability.md](durability.md)). One laptop (Intel i5-12450HX, 12 logical CPUs), release
build, Windows 11; another single-threaded computation occupied one core during the runs.

**Throughput** (200,000 requests from four clients, batches of 16; records per second until
every replica has reported the last checkpoint; three runs with a checkpoint every 10,000
records, one run for the other intervals):

| Replicas | Transport | Checkpoint every 1,000 | every 10,000 | every 100,000 |
|---|---|---|---|---|
| 1 | caller's thread | 16,195 | 119,631 to 120,529 | 333,273 |
| 3 | caller's thread | 5,548 | 45,220 to 46,096 | 167,845 |
| 5 | caller's thread | 3,323 | 27,985 to 28,572 | 110,955 |
| 1 | threads | 16,663 | 140,174 to 148,778 | 438,910 |
| 3 | threads | 13,793 | 116,311 to 119,049 | 348,737 |
| 5 | threads | 12,056 | 76,054 to 102,583 | 321,423 |
| 1 | loopback TCP | 16,310 | 128,774 to 133,660 | 281,544 |
| 3 | loopback TCP | 13,498 | 95,799 to 97,450 | 203,141 |
| 5 | loopback TCP | 11,900 | 76,765 to 79,671 | 145,913 |

The checkpoint dominates: each hash encodes the whole state, and in these runs the state includes
every report to every client, because the clients do not confirm them
([protocol.md](protocol.md#sessions)). A checkpoint therefore costs more as the log grows, and
checking more often lowers throughput in proportion. With confirmations the state stays small.

A replica that needs records the log no longer holds gets the state of another replica instead of
the records; if there is no other, that is reported and nothing partial is sent.

**Detection delay.** In the 20 test runs with a faulty replica (a checkpoint every 50 records),
the fault was flagged 1 to 48 records after the faulty record.

**Recovery** (three replicas on threads, a checkpoint every 1,000 records; one replica stopped
after the log has reached the length shown and restarted empty; time from the restart until the
replica has reported the hash of the first checkpoint after it, which takes 1,000 more requests,
and votes again; three runs):

| Log length | State transfer (s) | Replay of the whole log (s) |
|---|---|---|
| 10,000 | 0.034 to 0.040 | 0.050 to 0.052 |
| 50,000 | 0.162 to 0.179 | 0.805 to 0.922 |
| 100,000 | 0.338 to 0.348 | 3.08 to 4.87 |

## Limits

- A replica is checked only at checkpoints. Between them it may hold a wrong state; the delay
  until detection is at most K records.
- A strict majority decides, so three replicas tolerate one faulty replica. Two replicas that
  make the same mistake outvote a correct one.
- A replica that reports a false hash is flagged and rebuilt, but nothing proves to a third party
  which replica was wrong: the messages are not signed. The Byzantine-fault-tolerant ordering
  ([bft.md](bft.md)) signs its messages and can prove it.
- The sequencer is a single point of failure: when it stops, ordering stops. The replicated
  sequencer of [consensus.md](consensus.md) is the alternative: each node is a gateway with its
  own log, and a new leader is elected when the leader fails. Its own state is not compared at checkpoints,
  because it applies requests in batches; the tests compare it with the replicas at the end of
  each run.
- The replication port has no authentication. The resent log is read from the start of the log
  on each request. Where the sequencer writes snapshots, the log behind the older of the last two is
  removed ([durability.md](durability.md)); a replica that needs a removed record gets a state instead.
- The gateway's binary does not start replicas. The one-command cluster does, on the committed log of
  the replicated sequencer ([cluster.md](cluster.md)).
