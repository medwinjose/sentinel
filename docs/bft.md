# Byzantine-fault-tolerant ordering

The replicated sequencer of [consensus.md](consensus.md) survives nodes that stop, but it trusts
every message: one node that lies about its log or its votes can make the others commit different
requests. This page describes an ordering protocol for 3f + 1 replicas of the gateway state that
keeps one order of requests while up to f of them behave arbitrarily, and that excludes a replica
when it leaves evidence of its fault that any party can check. The protocol follows PBFT with
signatures (Castro and Liskov, "Practical Byzantine Fault Tolerance", OSDI 1999). The code is the
crate `engine/crates/bft` (`sentinel-bft`); it depends on `ed25519-dalek` for signatures, `sha2`
for hashes and `getrandom` for keys. The rest of the project uses no cryptography, but for the SHA-256
names of the experiment scheduler's files ([scheduler.md](scheduler.md)).

The same replica code runs in two places: as processes over loopback TCP with its memory on disk
([below](#over-a-network)), and inside a seeded simulation (`sentinel_bft::sim`), where faults are
injected by the thousand and every run repeats exactly. The gateway binary does not start it.

## How it works

- **Signed messages.** Every message between replicas, every client request and every reply
  is signed with Ed25519 over a canonical encoding that starts with a tag naming its kind, so a
  signature on one kind of message cannot be passed off as another. Clients sign their own
  requests, so a replica cannot invent or change one. Each replica and each client has one key
  pair; in the simulation the keys are derived from the run's seed.
- **Normal case.** Views are numbered; the primary of view v is replica v mod n. The primary
  collects client requests into batches and sends each batch with a signed header (view,
  sequence number, SHA-256 digest of the batch). A backup that accepts the header sends a signed
  prepare to every replica; a replica that holds the header and 2f matching prepares of
  distinct backups has prepared the batch and sends a signed commit. A batch is executed, in
  sequence-number order, once 2f + 1 matching commits of distinct replicas have arrived. Every
  prepare and commit carries the primary's signature on the header, so a replica cannot vouch for
  a batch the primary did not sign.
- **Execution and replies.** Each request is applied through the gateway's own entry point, in
  session order: a request whose number is not its client's next is skipped, identically on every
  replica, and a repeated request receives the reply kept for it. The reply is the list of reports
  the request added to the client's journal. A client sends each request to every replica and
  accepts a result when f + 1 replicas send the same signed result.
- **Checkpoints.** Every 16 sequence numbers each replica signs the SHA-256 hash of its state: the
  gateway's canonical encoding and each client's recent replies (FNV, used by the crash-tolerant
  replication, is not collision resistant and is not used here). 2f + 1 matching checkpoints make
  the checkpoint stable; older protocol state is discarded and the primary may run up to 64
  sequence numbers ahead of it. A replica that is behind fetches the state from any replica and
  installs it only if its hash matches the stable checkpoint.
- **View change.** A replica that has seen a request wait 400 ms without being executed (the
  wait doubles with each view change that brings no progress, up to 6.4 s) asks for the next view, sending its stable checkpoint with its certificate and a certificate for every batch
  it prepared above it. The new primary gathers 2f + 1 such requests and sends them in its new-view
  message with the proposals they determine: for each sequence number, the batch prepared in the
  highest view, or an empty batch. Every replica recomputes these proposals from the view changes
  and rejects a new view that differs. A replica joins a view change when f + 1 replicas ask for
  a later view, and moves beyond the next view only when 2f + 1 asked for it, so a replica that
  is cut off cannot run ahead of the others alone.
- **Catch-up.** Replicas announce their progress every 50 ms; a replica that sees another behind
  sends it its signed headers and commits for the missing batches, the current new-view message,
  or the stable checkpoint certificate. A replica collects single checkpoint messages for at most
  256 sequence numbers ahead, to bound its memory; one that is further behind is sent the whole
  certificate in one message, which it can check at once.
- **What one replica can make another keep.** Correctly signed messages prove no fault, so a liar
  could send them without end. A replica keeps headers, batches and votes only for the 64 sequence
  numbers above its stable checkpoint and for views up to 16 above its own, of each replica only the
  view change for the highest view, and of each client only requests up to 256 above its next one. What it drops is
  sent again when it is needed. 40,000 signed view changes for different views raised the memory of a
  replica from 3 to 81 MB before these limits; with them it stays at 3 MB.

## Over a network

```
cargo run --release -p sentinel-cluster -- byzantine --behaviour equivocating-primary
```

starts four replicas and, once these are connected, four clients as processes on 127.0.0.1. One
replica lies in the way named
(any of the eight behaviours [below](#how-it-is-checked), or `none`), and one correct replica is
killed after a third of the answers and started again 0.7 s later. The command then checks that

- each of the 1,200 requests has a result that two replicas signed;
- the correct replicas executed the same batch at every place;
- every accepted result, and the final state of every correct replica, is the one these batches
  give when a separate process applies them in order;
- the killed replica went on from its files;
- every correct replica excluded the one that lies, if its fault leaves evidence, and no other;
- a separate program, given only the public keys and the proof each of them wrote to a file, names
  the same replica.

**Who is there.** Whoever accepts a connection sends 32 random bytes; the other side answers with
its role, its number and a signature over them and the acceptor's number, so an answer cannot be
used again or elsewhere. A client's connection takes requests of at most 1 KiB and nothing else;
between replicas a message has at most 15 MiB. The decoder is the exact inverse of the encoding
that is signed: whatever it accepts encodes to the same bytes, and it takes no memory for more
items than the bytes that arrived can hold. Each connection has 64 places for input that waits, so
a replica that floods another waits itself, and what waits to be written has the limits of the
gateway ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)).

**What makes it faster over a network.** Three things, none of which changes what a message says, what
a proof needs or what is on disk before it is said:

- *A signature that held is not checked again.* The primary's signature on one header arrives once by
  itself and again inside every prepare and commit. A replica keeps the SHA-256 of key, signature and
  message of the last 33,000 to 65,000 signatures that passed the strict check. Only passes are kept, so
  what it accepts is exactly what the strict check accepts. The threads that read the connections
  check what they receive first, on other processors; the replica then finds the result.
- *Replies are signed while the disk writes* what they rest on, and leave only when it has.
- *One batch at a time, of up to 256 requests.* What arrives while a batch is on its way makes the next
  one larger. Each batch costs two waits for the disk at every replica, so fewer and larger batches
  order more. The simulation keeps four batches of at most 64.

Checking many signatures in one step was not used: the library's version of it does not accept exactly
what the strict check accepts, so two replicas could disagree about a proof. Nor is space for the log
reserved in advance, which would shorten the waits on Linux: a record torn by a power cut could then
not be told from a damaged one, and a replica must not start with a damaged memory of what it signed.

**Keys** are made for each run from the operating system's random source, one file per member,
readable by the owner only on Unix, and removed with the run's folder.

**What a restarted replica must remember.** A replica that forgot what it had signed could sign the
opposite, and would then be a faulty one. So before it says so it writes down, and waits for the
disk: each header it accepts, with its batch; each batch it prepared, with the prepares; that it
leaves a view, or enters one; and each exclusion with its proof. Everything else it says follows
from these, and Ed25519 signatures are deterministic, so what it says again is the same message.
When a checkpoint becomes stable it writes a new file with the certificate, the state and what it
knows above it, begins an empty log and removes the older files. A record cut off at the end of the
log was never acted on and is dropped; any other damage stops the start with an error. After a
restart it goes on in the view it was in, a primary after the last number it gave out, and gets what
it missed by the catch-up above.

## Evidence and exclusion

A replica acts against another only on a proof, and a proof is checked by `verify_proof` from the
replicas' and clients' public keys alone:

| Proof | What it shows | Convicts |
|---|---|---|
| Conflicting headers | two headers signed by one primary for one view and sequence number with different digests | the primary |
| Forged request | a header signed by the primary whose batch holds a request without a valid client signature | the primary |
| Bad new view | a new view signed by its primary whose view changes are not a valid quorum, or whose proposals differ from what they determine | the primary |
| Bad embedded signature | a prepare or commit signed by a replica, carrying a primary signature that does not verify | the voter |
| Conflicting checkpoints | two checkpoints signed by one replica for one sequence number with different hashes | the replica |
| Checkpoint minority | a replica's signed checkpoint that differs from 2f + 1 signed checkpoints of other replicas for the same sequence number | the replica |

The last kind holds only under the protocol's assumption that at most f replicas are faulty and
execution is deterministic: 2f + 1 replicas signed one state, so at least f + 1 correct replicas
hold it. A replica that verifies a proof ignores every later message of the replica it names,
sends the proof to the others (each checks it again, so no replica excludes on hearsay), and, if
that replica is the primary, starts a view change. Quorums stay 2f + 1 of n: an excluded replica
loses its influence and its turn as primary, not its place in the count.

Some faults leave no such evidence, and are handled without exclusion: a replica that sends
nothing (a view change replaces a silent primary); a primary that delays requests; a primary that
proposes a client's requests out of their numbers in one consistent proposal (the requests out of
order are skipped at execution and sent again by the client, and a network that reorders messages
looks the same); and a replica that tells different replicas different stories where no correct
replica receives both.

## How it is checked

`engine/crates/bft/tests/bft.rs`, run by `cargo test -p sentinel-bft` from `engine/`, holds 36
tests: signatures that break when any signed field changes; each kind of proof accepted when it
is valid and refused when it is not (two headers for two different slots, a quorum of only f + 1
checkpoints, a quorum that repeats one replica or contains the accused, a vote whose embedded
signature holds); a new view refused when a proposal is altered, added or missing, or when it
has fewer than 2f + 1 view changes; a replica that executes only with commits of 2f + 1 distinct
replicas, counts no vote with a bad signature or one signed with another replica's key, refuses
to prepare a batch with a forged client request and convicts its primary, and convicts a primary
whose two headers it sees through a backup's prepare; no vote counted of an excluded replica or outside
the window; a backup that still has its vote after a restart; the new view sent only to a replica that is
behind; a state transfer that installs only the
state whose hash, reply table included, matches the stable checkpoint; and short simulations of
every faulty behaviour with 4 replicas, two of them with 7, exact replay from a seed, and a view
change that replaces a silent primary. One sends a replica 600 signed messages of each of five kinds and
counts what it keeps. Five came from planting the bugs of the
[specification](formal-verification.md) in the code: what a view change may hold, where a new view starts
and which batch it takes, and that a primary signs one new view for a view and keeps the whole of it.

**The fault campaign.** `bft_campaign` runs the simulation for a range of seeds. In each run four
clients send 150 signed requests each (new orders at seven prices and cancels), so each run
orders 600 requests. Until half of them are answered (or 20 s pass) the network loses 2 % of
messages, duplicates 2 % and delays each by 1 to 20 ms, which reorders them, and one correct
replica is cut off for 0.3 to 1.5 s. The faulty replicas (f of them: the first primaries for the
faults of a primary, the last replicas otherwise) run the correct code with their messages or
their execution altered:

- **silent:** sends nothing;
- **equivocating primary:** sends the backups with odd ids another batch for the same slot;
- **forged request:** adds to its batches a client request whose signature does not hold;
- **forged embedding:** votes with a primary signature that does not verify;
- **corrupt state:** applies every new order with one more lot than requested;
- **bad new view:** as primary of a new view, alters one of the proposals the view changes
  determine (replica 0 is cut off early so that a view change happens);
- **consistent reorder:** as primary, proposes each batch's requests in reverse order, the same
  to every backup;
- **conflicting checkpoints:** signs and sends two different states for each checkpoint;
- and a control run with no faulty replica.

Each run checks at the end that no two correct replicas executed different batches at one
sequence number; that every correct replica's state at each of its checkpoints, and at the end,
equals, byte for byte, the state of a reference that applies the agreed batches; that every
result a client accepted equals the reference's, and every applied request was validly signed;
that every request was answered within 60 s after the network faults stopped; that every
exclusion rests on a proof that convicts the replica it names, and that no correct replica was
excluded; and that every faulty replica whose fault reached a correct replica in a form that
leaves evidence was excluded by every correct replica. Each run is executed twice and must give
the same history of events.

```
cargo run --release -p sentinel-bft --bin bft_campaign -- --n 4 --from 1001 --seeds 20 --twice
cargo run --release -p sentinel-bft --bin bft_campaign -- --n 7 --from 2001 --seeds 10 --twice
```

| Replicas | Runs | Failed | Runs with a fault that leaves evidence | Exclusions of the faulty replicas | Exclusions of correct replicas | Slowest: every request answered after the network faults |
|---|---|---|---|---|---|---|
| 4 (f = 1) | 180 | 0 | 120 | 360, all with the fault's own proof | 0 | 2,331 ms |
| 7 (f = 2) | 90 | 0 | 60 | 600, all with the fault's own proof | 0 | 2,231 ms |

Times are simulated. Every one of the 54,000 requests was answered. For signed conflicting
checkpoints, a replica sometimes received the second checkpoint after the other replicas had
already agreed on the first, and excluded the faulty replica on that quorum instead (40 of the
160 exclusions). Silent and reordering replicas, whose faults leave no evidence, were never
excluded; the requests a reordering primary put out of order were skipped and executed in their
clients' order in later batches.

**Restarts.** `tests/durable.rs` and the binary `bft_restarts` run the simulation with replicas that
keep their memory on simulated disks and stop a correct replica at every single write of a run: with
the write lost, with it kept but nothing said yet, and with it kept and its messages sent; and all
correct replicas at once. Every message a replica sends in all its lives is compared with what it
sent before: no two headers, votes or checkpoints for one place, no vote in a view it had left, and
in every view change a certificate for each commit it signed above its stable checkpoint. The other
checks are those of the campaign.

```
cargo run --release -p sentinel-bft --bin bft_restarts -- --seeds 3
```

| The faulty replica | Runs | Writes stopped at | Failed | Ended a few batches behind | Slowest answer |
|---|---|---|---|---|---|
| none | 2,464 | 616 | 0 | 0 | 498 ms |
| silent | 1,792 | 448 | 0 | 0 | 1,256 ms |
| equivocates as primary | 1,956 | 489 | 0 | 0 | 552 ms |
| forges a request | 1,928 | 482 | 0 | 0 | 555 ms |
| embeds a forged message | 2,024 | 506 | 0 | 0 | 523 ms |
| corrupts its state | 2,076 | 519 | 0 | 2 | 785 ms |
| sends a bad new view | 1,716 | 429 | 0 | 105 | 2,550 ms |
| reorders requests | 3,332 | 833 | 0 | 0 | 810 ms |
| signs conflicting checkpoints | 2,080 | 520 | 0 | 0 | 812 ms |

In all 19,395 runs with 4 replicas (these, and one run without a stop for each behaviour and seed)
every request was answered, no two correct replicas executed different batches, no replica
contradicted what it had said in an earlier life and no correct one was excluded. The replicas that
ended behind are the case described under Limits: nothing they hold is wrong.

Both programs run four batches at once. With one, as the processes have (`--pipeline 1`), none of the
270 campaign runs and none of 10,375 restart runs failed; 123 of the latter ended a few batches behind.
With or without the memory of signatures (`--remember`) the campaign gives the same histories, event
for event, as the code before it.

`tests/net.rs` runs four replicas in one process over TCP: all stopped and started again; a liar
excluded while a correct replica is away; connections that answer with another key, an old answer,
an answer meant for another replica or a role they do not have; and frames that are too long or that
their sender may not send.

**Planted bugs.** Each of 11 bugs planted in the protocol made a test fail: a batch prepared with
2f − 1 prepares; commits from one replica counted more than once; replicas' signatures not
checked; clients' signatures not checked; view changes without their prepared certificates; a
new view whose proposals are not compared in number, or not recomputed at all; batches executed
out of sequence order; a checkpoint hash that leaves out the reply table; a checkpoint-minority
proof without a quorum; and conflicting headers accepted for two different slots.

In the network version 39 more were planted: in the wire decoder, the store, what is written before
it is said, the restart, the admission of connections, the state transfer and the queues. A test
failed for 37 of them, for 9 only after tests had been added. The other two change nothing that can
be seen, because a second check guards the same case: a limit on the number of items, behind which
the frame's own length limits them, and the rule that an older certificate does not replace a newer
one.

In the faster version 27 more were planted: 17 made a test fail at once and 5 after tests were added.
The other five change only how fast it is, when a thread ends, or what a replica that lies anyway
says. The [fuzz target](fuzzing.md) runs a second replica that remembers signatures beside one that
does not; both must say the same. It found two bugs planted in the memory within five seconds.

## Measurements

**Over a network.** Replicas and clients on one laptop over loopback TCP, every record on the one
disk they share before it is said, the same orders on both sides, medians:

```
cargo run --release -p sentinel-bft --bin bft_bench -- network --runs 3 --requests 3000
cargo run --release -p sentinel-gateway --bin consensus_bench -- throughput --nodes 3 --policy always
```

| Tolerates one node that | Nodes | Requests per second, 4 clients with 16 out each | Time to an answer (99th percentile) | One request at a time |
|---|---|---|---|---|
| lies | 4 | 3,682 (12 runs, 3,158 to 3,939 and one of 587) | 14 ms (40 to 92 ms, in that one 545 ms) | 146 per second, 6 ms |
| stops | 3 | 14,813 (4 runs, 14,232 to 14,879) | 4.2 ms (5.9 to 6.3 ms) | 412 per second, 2.2 ms |

Tolerating a lie costs about four times the throughput here. In the slow run the disk paused so long
that the replicas changed the view six times. The thread that owns a replica spends about two thirds
of its time waiting for the disk and a tenth handling messages.

**What the faster version gained,** old and new in turns on one machine, medians, 4 clients with 16
requests out each:

| | Requests per second | 99th percentile |
|---|---|---|
| Windows, before | 1,680 (12 runs) | 109 ms |
| Windows, before, but one batch at a time | 2,930 (12 runs) | 47 ms |
| Windows, now, but four batches at once | 2,311 (12 runs) | 51 ms |
| **Windows, now** | **3,529** (12 runs): 2.1 times | 45 ms |
| Linux (WSL2, ext4), before | 1,234 (24 runs) | 105 ms |
| **Linux, now** | **2,068** (24 runs): 1.7 times | 88 ms |

The aim set beforehand was twice the throughput on both; on Linux it was missed. Most of the gain is
the one batch at a time, the rest the signatures. On Linux single runs differ by up to five times, old
and new alike, because the disk pauses. With 16 clients the new version answered 5,210 to 6,051
requests per second on Windows and the old one about 3,000; with one request at a time 140 against 121.

**In simulation.** `bft_bench` (from `engine/`) runs the BFT simulation and, for comparison, the simulation of the
crash-tolerant sequencer of [consensus.md](consensus.md), each with the same load (four clients,
150 requests each, at most four outstanding per client), no faults and a fixed network delay of
5 ms:

```
cargo run --release -p sentinel-bft --bin bft_bench -- overhead --n 4 --runs 10
cargo run --release -p sentinel-bft --bin bft_bench -- raft --n 3 --runs 10
cargo run --release -p sentinel-bft --bin bft_bench -- view-change --n 4 --runs 20
cargo run --release -p sentinel-bft --bin bft_bench -- crypto
```

One laptop (Intel i5-12450HX), Windows 11, release build, one thread per simulation, with other
applications using 18 to 38 % of the processor; medians of 10 runs:

| Protocol | Nodes | Messages between nodes per request | Bytes per request | Processor time per request | Median time to an answer |
|---|---|---|---|---|---|
| Crash-tolerant (Raft-style) | 3 | 4.24 | 283 | 0.028 ms | 12 ms (2.4 delays) |
| Crash-tolerant (Raft-style) | 5 | 8.47 | 567 | 0.044 ms | 12 ms (2.4 delays) |
| Byzantine-fault-tolerant | 4 | 24.4 | 4,842 | 5.2 ms | 30 ms (6 delays) |
| Byzantine-fault-tolerant | 7 | 85.3 | 16,645 | 16.0 ms | 30 ms (6 delays) |

Processor time is that of the whole simulation, every node on one thread, divided by the number
of requests. In the BFT protocol it is dominated by signatures: an Ed25519 signature took 35 to
36 µs and a strict verification 86 to 90 µs, and every replica verifies every request and every
vote it receives (SHA-256 of 1 KiB: 0.6 µs). The BFT counts include the status messages every
replica sends every 50 ms. An answer takes six network delays (request, pre-prepare, prepare,
commit, reply, and up to one 10 ms timer step before the primary proposes) against the
crash-tolerant protocol's 2.4. These are simulations of message counts and computation, not
measurements over a network.

**View change.** With a silent first primary, the first correct replica asked for a new view 410
ms after the clients started (the 400 ms timer). With 4 replicas every correct replica was in the
new view 10 ms (two delays) later, in each of 20 runs; with 7 replicas and the first two primaries
silent, 410 ms later, because the next view's primary was silent too and a second timer had to
expire.

## Limits

- What a faulty replica can make another keep is limited per view, and the views already left count
  too until the next stable checkpoint. It cannot change the view alone.
- The replicas have run on one machine only, on loopback ports, and refuse any other address.
  Messages are signed, not encrypted.
- While a replica is stopped it counts as one of the f faulty ones. With four replicas, one that
  lies and is excluded and one that is stopped, nothing is ordered until the stopped one is back.
- A state of more than 15 MiB is not sent, so a replica that needs one cannot catch up. The states
  here have 30 to 90 KB, because clients confirm their reports.
- A correct replica that misses the last batches of a view while another is excluded gets them at
  the next view change or checkpoint, not before: too few replicas are left to commit them again.
  Without further requests it stays a few batches behind.
- Members and keys are fixed when the replicas start; there is no way to replace a key.
  In the simulation every key is derived from the run's seed, so those keys are not secret.
- Faults that leave no evidence are tolerated but not excluded: silence, delaying requests,
  proposing a client's requests out of order in one consistent proposal, and telling different
  stories to different replicas where no correct replica receives both.
- The checkpoint-minority proof holds only under the protocol's assumption that at most f
  replicas are faulty and execution is deterministic; every other proof needs only the public
  keys.
- Exclusion does not shrink the quorums: 2f + 1 of n replicas are still needed, so a cluster with
  f excluded replicas and one more failure stops making progress.
- The TLA+ specification covers agreement and what a restarted replica may say, on small models, and
  not progress ([formal-verification.md](formal-verification.md#the-ordering-that-tolerates-lying-replicas)).
- The measurements are of one laptop with other applications running. Signing on this machine
  was about twice as slow in these measurements as in a measurement of the same library earlier
  the same day (17 µs to sign, 30 µs to verify); the cause was not traced.
