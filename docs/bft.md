# Byzantine-fault-tolerant ordering

The replicated sequencer of [consensus.md](consensus.md) survives nodes that stop, but it trusts
every message: one node that lies about its log or its votes can make the others commit different
requests. This page describes an ordering protocol for 3f + 1 replicas of the gateway state that
keeps one order of requests while up to f of them behave arbitrarily, and that excludes a replica
when it leaves evidence of its fault that any party can check. The protocol follows PBFT with
signatures (Castro and Liskov, "Practical Byzantine Fault Tolerance", OSDI 1999). The code is the
crate `engine/crates/bft` (`sentinel-bft`); it depends on `ed25519-dalek` for signatures and `sha2`
for hashes, the only cryptographic code in the project.

Today the replicas run only inside a seeded simulation (`sentinel_bft::sim`); there is no network
runner, and the gateway binary does not start them.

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
  or the stable checkpoint certificate.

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

`engine/crates/bft/tests/bft.rs`, run by `cargo test -p sentinel-bft` from `engine/`, holds 15
tests: signatures that break when any signed field changes; each kind of proof accepted when it
is valid and refused when it is not (two headers for two different slots, a quorum of only f + 1
checkpoints, a quorum that repeats one replica or contains the accused, a vote whose embedded
signature holds); a new view refused when a proposal is altered, added or missing, or when it
has fewer than 2f + 1 view changes; a replica that executes only with commits of 2f + 1 distinct
replicas, counts no vote with a bad signature or one signed with another replica's key, refuses
to prepare a batch with a forged client request and convicts its primary, and convicts a primary
whose two headers it sees through a backup's prepare; a state transfer that installs only the
state whose hash, reply table included, matches the stable checkpoint; and short simulations of
every faulty behaviour with 4 replicas, two of them with 7, exact replay from a seed, and a view
change that replaces a silent primary.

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

**Planted bugs.** Each of 11 bugs planted in the protocol made a test fail: a batch prepared with
2f − 1 prepares; commits from one replica counted more than once; replicas' signatures not
checked; clients' signatures not checked; view changes without their prepared certificates; a
new view whose proposals are not compared in number, or not recomputed at all; batches executed
out of sequence order; a checkpoint hash that leaves out the reply table; a checkpoint-minority
proof without a quorum; and conflicting headers accepted for two different slots.

## Measurements

`bft_bench` (from `engine/`) runs the BFT simulation and, for comparison, the simulation of the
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

- The replicas run only inside the seeded simulation, on one thread: there is no network runner,
  the gateway binary does not start them, and the messages have a canonical encoding for signing
  and counting but no decoder from the wire.
- Replicas keep their state in memory only. A replica that crashes counts as one of the f faulty
  ones; there is no recovery of a replica from its own disk.
- Members and keys are fixed when the replicas start. In the simulation every key is derived from
  the run's seed, so the keys are not secret.
- Faults that leave no evidence are tolerated but not excluded: silence, delaying requests,
  proposing a client's requests out of order in one consistent proposal, and telling different
  stories to different replicas where no correct replica receives both.
- The checkpoint-minority proof holds only under the protocol's assumption that at most f
  replicas are faulty and execution is deterministic; every other proof needs only the public
  keys.
- Exclusion does not shrink the quorums: 2f + 1 of n replicas are still needed, so a cluster with
  f excluded replicas and one more failure stops making progress.
- The protocol has no TLA+ specification; it is checked by the tests and the seeded campaign
  above.
- The measurements are of one laptop with other applications running. Signing on this machine
  was about twice as slow in these measurements as in a measurement of the same library earlier
  the same day (17 µs to sign, 30 µs to verify); the cause was not traced.
