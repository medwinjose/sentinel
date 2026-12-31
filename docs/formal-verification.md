# Formal verification

The order book's behaviour, as its callers see it, is specified in TLA+ and model-checked with
TLC on a bounded model. Behaviours generated from the specification are replayed through the
Rust order book in its tests, so the specification and the implementation are checked against
each other. Separately, the Rust code of the book's queues and of matching within a price level
is checked by bounded proofs with the Kani model checker
([below](#bounded-proofs-on-the-rust-code-kani)). The replicated sequencer and the replicas'
divergence check have specifications of their own ([below](#the-replication-protocol)), and so has
the ordering that tolerates lying replicas ([below](#the-ordering-that-tolerates-lying-replicas)).

## Files

| File | What it holds |
|---|---|
| [`spec/OrderBook.tla`](../spec/OrderBook.tla) | The specification: one step per call of `add_limit_order` or `cancel_order`, the invariants and the step properties below, and a constant `Bug` that plants a known error. |
| [`spec/MC.cfg`](../spec/MC.cfg) | The standard bounded model, for running TLC by hand. |
| [`spec/Sequencer.tla`](../spec/Sequencer.tla) | The replicated sequencer: elections, log replication, commit, durability and held outputs ([below](#the-replication-protocol)). |
| [`spec/Divergence.tla`](../spec/Divergence.tla) | The replicas' divergence check: checkpoint votes, flags and rebuilds ([below](#the-replication-protocol)). |
| [`spec/Byzantine.tla`](../spec/Byzantine.tla) | The Byzantine-fault-tolerant ordering: votes, view changes, checkpoints, restarts and one replica that lies ([below](#the-ordering-that-tolerates-lying-replicas)). |
| [`spec/check.py`](../spec/check.py) | Runs every check below against its expected outcome, and exports behaviours for the replay test. |
| [`spec/traces.jsonl`](../spec/traces.jsonl) | 400 behaviours exported from TLC's simulation mode, committed. |
| [`engine/crates/core/tests/spec_conformance.rs`](../engine/crates/core/tests/spec_conformance.rs) | Replays them through `OrderBook`. Runs with the other Rust tests and in CI. |

## What is modelled

The book is the sequence of resting orders in arrival order. An order is submitted with an id,
an owner, a side, a limit price and a quantity, and is matched in one step against the opposite
side, best price first and at one price earliest arrival first; each fill trades at the resting
order's price, and what remains rests. A cancel removes the order with that id. Each step
records what the call returns: the trades in order, or an error (`InvalidPrice`,
`InvalidQuantity`, `DuplicateOrderId`, `OrderNotFound`), checked in the order the book checks
them.

Not modelled: the book's data structures (price levels, the slab, the id index), timestamps, the
read-only queries (depth, imbalance, best prices excluding one agent), and the upper limit on an
order's quantity (2^32 − 1 lots), which the Rust unit tests check.

## Properties and the Rust tests that check them

The step properties are stated from the book before the step, the book after it and what the
call returned, not from the matching procedure, so a different matching procedure that keeps
them would satisfy them too.

| Property | Statement | Rust tests |
|---|---|---|
| `TypeOK`, `RestingValid` | Every resting order has a price of at least one tick and a quantity of at least one lot. | `test_invalid_orders`, `test_quantity_above_the_maximum_is_rejected`; the differential test |
| `UniqueIds` | No two resting orders share an id. | `test_invalid_orders`; the differential test |
| `NoCrossedBook` | At rest, every bid is below every ask. | `spec_conformance` (after every step); the differential test |
| `Conservation` | Every lot of a submitted order is traded or rests, and every resting order loses exactly the lots it traded as maker. | `test_conservation` (property test); the differential test |
| `PriorityRespected` | No resting order ahead of a filled maker in price-time priority is passed over while it crosses, and fills come in priority order. | `test_price_time_priority` (unit and property test); the differential test |
| `TradeAtMakerPrice`, `TradeWithinLimit` | Each fill is at the resting order's price, within the incoming order's limit. | `test_price_time_priority`, `test_partial_fill_across_multiple_levels`; the differential test |
| `OwnersAttributed` | Each trade carries the maker's and the taker's ids and owners and the taker's side. | `test_trade_carries_owners_and_aggressor_side`; the differential test |
| `TimePriorityKept` | Orders that stay keep their relative arrival order (a partial fill does not move an order back), and an order that comes to rest is the latest. | `test_levels_in_priority_order`, `test_freed_slots_are_reused`; the differential test |
| `CancelExact` | A cancel removes that order and changes no other. | `test_cancel_order`, `test_levels_in_priority_order`; the differential test |
| `RejectsChangeNothing` | A rejected call returns no trades and leaves the book as it was. | `test_invalid_orders`; the differential test |

Every property is also checked by the replay test, which requires the book to return what the
specification returns and to hold the same orders after every step.

## Results

The standard model has ids 1 to 3, owners 1 and 2, prices 0 to 3 and quantities 0 to 2 (a price
or quantity of 0 is invalid and must be rejected), and every sequence of up to 4 calls: any order
over these values or a cancel of any id. TLC 2.19 checked all of it with 12 workers on one laptop
in 3 min 8 s (3 min 40 s in an earlier run) and found no violation of any invariant or step
property:

```
Model checking completed. No error has been found.
51271249 states generated, 5333926 distinct states found, 0 states left on queue.
The depth of the complete state graph search is 5.
```

TLC estimated the probability that two distinct states shared a fingerprint, so that a state went
unchecked, at 1.3 × 10⁻⁵ (optimistic), and at 2.0 × 10⁻⁶ and 9.9 × 10⁻⁶ in the two runs from the
fingerprints it saw. The same model with up to 5 calls did not finish within 30 minutes and is not
claimed.

### Planted bugs

Each check below sets `Bug` and must make TLC report the property named for it, which shows that
the property can fail.

| Check | Bug planted in the specification | Reported by TLC |
|---|---|---|
| `lifo` | At one price, the latest order trades first. | `AlwaysPriorityRespected` |
| `taker-price` | A fill trades at the incoming order's limit. | `AlwaysTradeAtMakerPrice` |
| `no-reduce` | A partly filled resting order keeps its full quantity. | `AlwaysConservation` |
| `keep-filled` | A filled resting order stays in the book with no quantity. | `RestingValid` |
| `strict-cross` | An order at the opposite best price does not trade with it and rests. | `NoCrossedBook` |
| `swap-owners` | The trade's maker and taker owners are swapped. | `AlwaysOwnersAttributed` |
| `requeue-partial` | A partly filled resting order moves to the back of the queue. | `AlwaysTimePriorityKept` |
| `cancel-level` | A cancel removes every order at that price. | `AlwaysCancelExact` |

### Replay of the specification's behaviours

`spec/check.py --export-traces` runs TLC in simulation mode with seeds 1 to 4, one worker and 100
behaviours per seed, each of 12 steps, with ids 1 to 4, owners 1 and 2, prices 0 to 3 and
quantities 0 to 3 (0 is invalid in both). TLC's simulator chooses among the possible actions
uniformly, so the export repeats the cancel action 60 times per id (the constant `CancelWeight`,
1 in the model check) to make cancels common. The 400 behaviours hold 4,800 steps: 1,186
accepted orders, of which 223 traded (7 against two resting orders), with 80 fills that left the
resting order partly filled; 461 cancels; and 3,153 calls rejected with one of the four errors.

The replay test passes. A book that fills the latest order at a price first, a book that trades
at the incoming order's price, and a book that accepts a cancel of an unknown id each make it
fail.

## Commands

TLC needs Java 11 or later and the TLA+ tools (`tla2tools.jar`, TLC 2.19 here), which are not
included in this repository.

```bash
python spec/check.py --tla2tools /path/to/tla2tools.jar                 # every check (hours: it includes the replication checks)
python spec/check.py --tla2tools /path/to/tla2tools.jar lifo            # one check
python spec/check.py --tla2tools /path/to/tla2tools.jar --export-traces spec/traces.jsonl
cd engine && cargo test -p sentinel-core --test spec_conformance       # the replay
```

## Limits

- The model is bounded: three ids, two owners, three valid prices, two valid quantities and four
  calls. A property that fails only beyond these bounds is not seen by TLC.
- TLC does not run in CI, because its jar is not in the repository; CI runs the replay of the
  committed behaviours. A change to the specification needs the checks and the export to be run
  by hand.
- The replay covers the behaviours exported, not every behaviour of the book. The differential and
  property tests cover longer and larger runs.

## The replication protocol

Two further specifications cover the replicated exchange: `spec/Sequencer.tla`, the replicated
sequencer with leader failover ([consensus.md](consensus.md)), and `spec/Divergence.tla`, the
replicas' divergence check ([replication.md](replication.md)). `spec/check.py` runs their checks
with the order book's.

### What is modelled

**The sequencer.** Nodes, terms, votes, logs of (term, request) records, the length of each log
that is durable, commit indices, and the client outputs a node holds and releases, as the node
in `consensus.rs` handles them: the term and the vote survive a crash and a crash keeps only the
durable part of the log; a message of a higher term makes the receiver adopt it and follow; a
vote needs a log at least as up to date; an append carries the previous index and term, records
and the leader's commit index; a follower acknowledges only records it holds durably and has
matched with the leader; the vote that completes a majority makes the candidate lead and write a
no-op of its term in the same step; the leader commits the highest
record of its own term that a majority holds durably; outputs wait for their record's commit and
are dropped when the node leaves leadership. With policy `always` an appended record is durable at
once; with `batched` only after a sync step. The network is a set of messages, delivered in any
order; a loss and a second delivery are fault actions with bounded counts, as are crashes.

Not modelled: snapshots, compaction and snapshot install; the gateway's state (a log prefix
stands for it); client sessions beyond a request's identity (a leader appends a request only if
its log does not hold it, which the gateway's sequence numbers ensure); the append window; the
rejection hint that skips a whole term (the
specification resumes one record back, which reaches the same place more slowly).

The constant `Cut` sets how much one append may carry. With `Cut` true, as in the standard model, a
leader sends any number of the records it has left to send. With `Cut` false it sends none of them
or all of them, which makes the larger models smaller. What that leaves out: a follower that holds
only a part of the records of earlier terms because a message was cut among them.

**The divergence check.** Replicas apply the committed log and report a hash every K records; a
checkpoint is decided when every voting replica has reported; a hash held by a strict majority of
the voters is agreed, and every voter with another hash is flagged and rebuilt from a replica that
reported the agreed hash; without a strict majority nobody is flagged. A replica's state is the
number of records it applied and the fault it carries, so two replicas with the same fault at the
same point report the same hash. Not modelled: crashes and replay, damaged frames, and a state
transfer in several messages.

### Properties and the Rust tests that check them

| Property | Statement | Rust tests |
|---|---|---|
| `ElectionSafety` | At most one leader in a term. | `a_node_grants_one_vote_per_term_and_keeps_it_across_a_restart`; the fault campaign (one leader per term, read after every event) |
| `LogMatching` | Two logs with a record of one term at one index agree up to it. | `a_late_copy_of_an_append_does_not_remove_later_records`; the campaign |
| `CommittedAgree` | No two nodes commit different records at one index. | `a_follower_commits_only_records_it_has_matched_with_the_leader`; the campaign (checked while it runs) |
| `LeaderCompleteness` | A leader holds every record committed in its term or before. | `a_vote_needs_a_log_at_least_as_up_to_date`, `a_leader_does_not_commit_a_record_of_an_earlier_term_by_counting_copies`; the campaign |
| `CommittedOnDurableMajority` | Every committed record is durable on a majority. | `a_record_commits_only_with_a_majority`, `the_timer_syncs_unsynced_records_at_most_once_per_interval`; the campaign's crashes at each phase of a commit |
| `OutputsCommitted` | A client receives an output only for a committed record. | `a_record_commits_only_with_a_majority`, `a_leader_that_loses_its_leadership_rolls_back_and_sends_nothing_uncommitted`; the campaign |
| `NoDuplicateRequest` | A request is logged at most once. | `sequence_numbers_duplicates_and_gaps` (sessions); the campaign (each request applied once) |
| `CommitWithinLog`, `CommittedPrefixMatches` | A node's records up to its commit index are the committed ones. | the campaign's final check (every node's state equals one gateway applying the committed records) |
| `LeaderProgress` (liveness) | A record of a leader's term is committed, or the leader leaves the term. | `clusters_with_faults_keep_every_property`; the campaign (pending requests answered after the faults stop) |
| `OutputsReleased` (liveness) | A held output is released, or its node leaves leadership. | the campaign (each client receives its reports) |

| Property (divergence) | Statement | Rust tests |
|---|---|---|
| `NoFalseFlag` | No replica is flagged for a correct hash. | `a_replica_that_misapplies_a_request_is_flagged_at_the_next_checkpoint`, `five_replicas_catch_two_faulty_ones` |
| `Detection` | A replica that reported a wrong hash at a checkpoint agreed on the correct one is flagged there. | the same two tests |
| `NoMajorityNoFlag` | Without a strict majority nobody is flagged. | `without_a_majority_nothing_is_flagged_or_rebuilt` |
| `RebuiltFromAgreed` | A rebuild copies a replica that reported the agreed hash. | `a_rebuild_sends_the_state_then_the_log_after_it` and the faulty-replica tests (every replica ends with the reference state) |
| `AgreedCorrect` | An agreed hash is the correct one. | `a_replica_that_misapplies_a_request_is_flagged_at_the_next_checkpoint` |

### Results

**The sequencer, standard model.** Three nodes, one client request, terms up to 3, logs of up to
3 records, at most one crash, one lost and one duplicated message, at most 2 messages in flight
(the bound `NetworkBound`), policy `always`, `Cut` true. TLC 2.19 explored every reachable state
with 12 workers on one laptop in 1 h 8 min and found no violation of any invariant:

```
Model checking completed. No error has been found.
661678201 states generated, 82114490 distinct states found, 0 states left on queue.
The depth of the complete state graph search is 52.
```

TLC estimated the probability that a fingerprint collision left a state unchecked at 0.0026
(optimistic) and 0.0009 (from the fingerprints it saw). Larger models were tried on an earlier form
of the specification, did not finish within 60 minutes, and are not claimed: with up to 3 messages
in flight (131 million distinct states explored, no violation), and with two requests and logs of up
to 4 records (96 million, no violation).

**The sequencer with batched syncs.** With policy `batched` a record is durable only after a sync
step, which makes the search larger. One model was checked completely: the standard one with terms
up to 2 instead of 3, so at most one change of leader, and `Cut` false. It has a crash, a lost and a
duplicated message, and no violation: 1,301,364,725 states generated, 153,438,593 distinct, 0 left
on the queue, depth 56, in 1 h 43 min. It was chosen after the largest model below had not finished,
and a first run of it was stopped at 90 minutes.

With terms up to 3 no batched model finished, so two changes of leader with batched syncs are **not
checked exhaustively**. None of these runs found a violation before its time limit:

| Faults allowed | Limit | Distinct states | Left on the queue |
|---|---|---|---|
| A crash, a lost and a duplicated message | 4 h | 388,579,771 | 76,133,943 |
| A crash and a lost message | 90 min | 176,134,111 | 34,308,392 |
| A crash and a duplicated message | 90 min | 108,179,144 | 18,794,185 |
| A lost and a duplicated message | 90 min | 100,912,709 | 14,856,701 |

The bug that acknowledges records before they are synced is found on the largest of them (below).

**Liveness.** Two properties, under weak fairness of the leader's sends, message delivery and syncs
(elections, crashes, losses, duplicates and client requests are not assumed to happen):
`LeaderProgress`, a record of a leader's term is committed or the leader leaves its term, and
`OutputsReleased`, a held output is released or its node leaves leadership. TLC checked all of a
small model with a crash and a lost message (three nodes, one request, terms and logs up to 2, no
duplicated message, at most 2 messages in flight, `Cut` false, policy `always`): 4,946,642 distinct
states, none left, in 44 min 18 s, and both properties hold. With policy `batched` the same check
did not finish within 2 hours (8.4 million distinct states, 2.2 million left, no violation). The
properties are stated for one node: no step, bound or fairness condition names a node, so what holds
for one in every behaviour holds for each. A leader that does not send again after a rejected append
is reported on the same model in under 4 minutes: a lagging follower rejects every append and the
leader's record of its term is never committed while it stays leader, which `LeaderProgress` forbids
(TLC does not name the property). TLC warns that a state constraint such as `NetworkBound` can hide
or invent liveness violations, because a behaviour cut off by the bound looks as if it stopped; the
liveness results hold for the bounded model in that sense only.

**Random simulation.** TLC's simulation mode ran random behaviours of up to 60 steps on a
larger model (5 nodes, 2 requests, terms and logs up to 5, two crashes, two lost and two
duplicated messages, up to 8 messages in flight) for 30 minutes per policy and found no
violation in 702 million states (`always`) and 612 million (`batched`). This samples the larger
model; it does not cover it.

**The divergence check.** Three replicas, a log of 6 records, a checkpoint every 2, at most one
faulty replica: complete, 5,296 distinct states, no violation. Five replicas with at most two
faulty ones and two kinds of fault: complete, 8,486,616 distinct states, no violation (149 s).
With three replicas and two faulty ones that fail the same way, TLC reports a violation of
`NoFalseFlag`, as expected: the two outvote the honest replica, the limit stated in
[replication.md](replication.md).

### Planted bugs

Each check sets `Bug` and must make TLC report a violation; the property it reported is listed.
Each bug was also planted in the Rust code, and the test named in the last column fails on it.

| Check | Bug planted | Reported by TLC | Rust test that fails on the same bug |
|---|---|---|---|
| `seq-vote-twice` | A node grants a second vote in one term. | `ElectionSafety` | `a_node_grants_one_vote_per_term_and_keeps_it_across_a_restart` |
| `seq-stale-vote` | A node votes for a candidate whose log is not up to date. | `LeaderCompleteness` | `a_vote_needs_a_log_at_least_as_up_to_date` |
| `seq-no-majority` | A leader commits a record that it alone holds. | `CommittedOnDurableMajority` | `a_record_commits_only_with_a_majority` |
| `seq-any-term` | A leader commits a record of an earlier term once a majority holds it (terms up to 4). | `LeaderCompleteness` | `a_leader_does_not_commit_a_record_of_an_earlier_term_by_counting_copies` |
| `seq-truncate-late` | A late copy of an append removes the records after it. | `CommittedOnDurableMajority` | `a_late_copy_of_an_append_does_not_remove_later_records` |
| `seq-older-term` | A message of an older term is accepted. | `CommittedOnDurableMajority` | `a_message_of_an_older_term_is_refused` |
| `seq-output-early` | An output leaves before its record commits. | `OutputsCommitted` | `a_record_commits_only_with_a_majority` |
| `seq-no-rollback` | A node that loses its leadership keeps its held outputs. | `OutputsCommitted` | `a_leader_that_loses_its_leadership_rolls_back_and_sends_nothing_uncommitted` |
| `seq-ack-not-durable` | A follower acknowledges records it has not synced (policy `batched`). | `CommittedOnDurableMajority` | `the_timer_syncs_unsynced_records_at_most_once_per_interval` |
| `seq-vote-lost` | A crash loses the vote of the current term. | `ElectionSafety` | `a_node_grants_one_vote_per_term_and_keeps_it_across_a_restart` |
| `seq-commit-beyond` | A follower commits records after the end of the append it matched. | `CommittedAgree` | `a_follower_commits_only_records_it_has_matched_with_the_leader` |
| `seq-commit-beyond-whole` | The same bug, with appends that are never cut short. | `CommittedAgree` | the same test |
| `seq-no-dedup` | A leader logs a request its log already holds. | `NoDuplicateRequest` | `sequence_numbers_duplicates_and_gaps` (sessions) |
| `seq-live-no-retry` | A leader does not send again after a rejected append. | a liveness property (the cycle `LeaderProgress` forbids) | `clusters_with_faults_keep_every_property` |
| `div-plurality` | A hash held by more replicas than any other, but not by a majority, is agreed. | `NoFalseFlag` | `without_a_majority_nothing_is_flagged_or_rebuilt` |
| `div-no-flag` | A replica that reported another hash is not flagged. | `Detection` | `a_replica_that_misapplies_a_request_is_flagged_at_the_next_checkpoint` |
| `div-any-source` | A flagged replica is rebuilt from any replica (five replicas). | `RebuiltFromAgreed` | `a_rebuild_takes_the_state_of_a_replica_that_agreed` |

Three of these bugs were not caught by any Rust test before the specification was written: the
commit of an earlier term's record, a follower committing beyond what it matched (the fault
campaign caught it in 2 of 120 runs), and a rebuild from a replica that did not agree (every
run of the replication tests still ended with the correct state). The
three tests named for them were added for that reason, and each fails on its bug.

### Commands

```bash
python spec/check.py --tla2tools /path/to/tla2tools.jar seq-standard     # one check
```

The replication checks are named `seq-…` and `div-…`. Running every check leaves out those that
did not finish on the laptop (`seq-batched`, the three with two kinds of fault, `seq-live-batched`, and
`bft-first-long` and `bft-backup-long-restart` of the ordering below); they run when named. The liveness checks need 8 GB of memory for Java.

### Limits

- The models are small: three nodes (five for the divergence check), one client request, three
  terms, logs of three records, one fault of each kind and at most two messages in flight. A
  protocol error that needs more than this is not seen by the exhaustive checks. With
  batched syncs they cover two terms, not three. The random simulation explores larger bounds
  without covering them.
- Snapshots, compaction and snapshot install, the append window, the gateway's state and client
  sessions are not in the specification. The Rust tests and the seeded fault campaign of
  [consensus.md](consensus.md) cover them.
- Liveness is established only on a small model (two terms, logs of two records, one crash, one lost
  message, no duplicated message, every record synced at once), and only under weak fairness of the
  steps named above; whether an election ends with a leader depends on timing, which the
  specification does not have, and is measured by the fault campaign instead.
- The divergence check's replica state is a count and a fault label, not the gateway's state, so
  the check covers the voting and rebuilding rules, not the hashing. Before the first checkpoint
  has been decided, the monitor rebuilds a rejoining replica from any live replica (no replica
  has agreed yet); the specification has no rebuild before a decided checkpoint.
- TLC does not run in CI. The whole set of checks takes several hours on one laptop and is run by
  hand when the specifications change.

## The ordering that tolerates lying replicas

`spec/Byzantine.tla` specifies the ordering of [bft.md](bft.md) with four replicas of which one lies.

### What is modelled

Headers, prepares, commits, checkpoints, view changes and new views, as in `replica.rs` and `proof.rs`;
what a replica has on disk; and a restart from it, which may fall back to an older checkpoint.

- **The network** is the set of everything the correct replicas have signed. A replica may act on any
  of it at any time or never, so loss, delay, repetition and every order of delivery are covered
  without steps of their own.
- **The liar** has no state. Whatever it could sign, it may have signed: every rule that counts
  signatures counts its own wherever a correct replica would accept it. So it can tell each replica
  something else, contradict itself, and stay silent. It cannot sign for others.
- **Time** is left out: a correct replica may leave its view at any moment.

Not modelled: clients and the requests inside a batch (a batch is a value, and one more value stands for
a batch with a request no client signed); exclusion, which only makes a replica hear less; fetching a
state, which is taken in one step; the memory of checked signatures; and progress.

### Properties and the Rust tests that check them

| Property | Statement | Rust tests |
|---|---|---|
| `Agreement` | No two correct replicas ever execute different batches at one number, and none does so before and after a restart. | `every_behaviour_keeps_agreement_and_convicts_provable_faults`, `a_liar_is_excluded_while_a_correct_replica_stops_and_starts` |
| `OnlySigned` | No batch with a request that no client signed is executed. | `a_forged_client_request_convicts_the_primary_and_is_not_prepared` |
| `OneVote` | A correct replica never signs two votes of one kind for one view and number. | `a_replica_started_again_never_contradicts_itself` |
| `CommitsTold` | A replica that asks for a view names every commit it signed in an earlier one, by a certificate or a checkpoint. | the same test, `a_view_left_stays_left_after_a_restart` |
| `NoProofAgainstCorrect` | No proof the code accepts can be made against a correct replica. | `every_behaviour_keeps_agreement_and_convicts_provable_faults`, `the_numbers_in_a_new_view_are_not_given_out_again` |
| `StableIsExecuted` | A stable checkpoint is a beginning of what its replica executed. | `state_transfer_checks_the_whole_state` |

### Results

TLC 2.19 on one laptop with 12 workers. Every model has four replicas, two different batches and no bound on
messages. A run that is complete has explored every reachable state.

| Model | The liar leads | Distinct states | Outcome |
|---|---|---|---|
| One number, two views, one restart (`bft-first`, `bft-second`, `bft-backup`) | view 0 / view 1 / neither | 49,580 / 27,088 / 19,122 | complete, no violation |
| The same with three restarts (`…-restarts`) | view 0 / view 1 / neither | 101,572 / 55,386 / 39,186 | complete, no violation |
| One number, three views, one restart (`…-views`) | view 0 / view 1 / neither | 10,073,441 / 6,927,984 / 1,883,721 | complete, no violation |
| Two numbers, a checkpoint after each, two views, no restart (`bft-second-long`) | view 1 | 224,790,429 | complete, no violation, 3 h 7 min |
| The same (`bft-backup-long`) | neither | 75,369,578 | complete, no violation, 24 min |
| **The same (`bft-first-long`)** | view 0 | 345,751,819, with 130,456,448 left on the queue | **not finished** in 10 h 30 min, no violation |
| **The same with one restart (`bft-backup-long-restart`)** | neither | 211,147,889, with 76,485,486 left on the queue | **not finished** in 3 h, no violation |

`bft-second-long` had missed a limit of two hours before (146 million distinct states, 32 million left) and
was run again with five.

Four further checks show that the models reach the situations they are about: each states that one never
happens, and TLC refutes it. A batch decided in one view is decided again in the next
(`bft-reach-carried-over`); the liar has two correct replicas accept different batches
(`bft-reach-divided`); a batch is decided after a restart and a change of view (`bft-reach-after-restart`); a
checkpoint is stable that a correct replica has not reached (`bft-reach-behind`).

### Planted bugs

Each check sets `Bug` and checks only the property named, which TLC must report as violated. Each bug was
also planted in the Rust code, where the tests named fail on it. **Five of the seventeen passed every Rust
test before the specification was written** (marked *); a test was added for each, and the code was
correct.

| Check | Bug planted | Reported | Rust test that fails on the same bug |
|---|---|---|---|
| `bft-few-prepares` | One prepare too few makes a batch prepared. | `Agreement` | `a_batch_executes_only_with_commits_of_distinct_replicas` |
| `bft-few-commits` | One commit too few executes a batch. | `Agreement` | the same test |
| `bft-few-checkpoints` | One signature makes a checkpoint stable. | `Agreement` | `a_certificate_is_checked_as_a_whole` and seven more |
| `bft-accept-forged` | A batch with a forged request is accepted. | `OnlySigned` | `a_forged_client_request_convicts_the_primary_and_is_not_prepared` |
| `bft-small-new-view` | A new view rests on 2f view changes. | `Agreement` | `a_new_view_must_carry_exactly_the_proposals_its_view_changes_determine` |
| `bft-unchecked-new-view` | A new view is followed without checking it. | `Agreement` | `every_behaviour_keeps_agreement_and_convicts_provable_faults` |
| `bft-unchecked-certificates` * | The certificates in a view change are not checked. | `Agreement` | `a_view_change_holds_only_certificates_that_prove_what_they_say` |
| `bft-drop-prepared` | A new view replaces what was prepared by empty batches. | `Agreement` | `a_new_view_must_carry_exactly_the_proposals_its_view_changes_determine` |
| `bft-oldest-view` * | Of two certificates for one number, the older counts. | `Agreement` | `a_new_view_takes_the_batch_prepared_in_the_latest_view` |
| `bft-oldest-checkpoint` * | A new view starts from the oldest checkpoint named. | `Agreement` | `a_new_view_starts_above_the_newest_checkpoint_its_view_changes_show` |
| `bft-vote-after-leaving` | A replica still commits in a view it has left. | `CommitsTold` | `a_replica_started_again_never_contradicts_itself` |
| `bft-forget-accepted` | A restart loses the headers accepted. | `OneVote` | the same test |
| `bft-forget-prepared` | A restart loses the certificates. | `CommitsTold` | the same test |
| `bft-forget-leaving` | A restart loses that the replica had left its view. | `CommitsTold` | `a_view_left_stays_left_after_a_restart` |
| `bft-forget-new-view` | A primary forgets the batches of its new view. | `NoProofAgainstCorrect` | `the_numbers_in_a_new_view_are_not_given_out_again` |
| `bft-keep-part` * | A primary keeps only the part of its new view above its own checkpoint. | `NoProofAgainstCorrect` | `a_new_view_is_kept_whole_even_below_the_primarys_checkpoint` |
| `bft-second-new-view` * | A primary signs a second new view for one view. | `NoProofAgainstCorrect` | `a_primary_signs_one_new_view_for_a_view_also_after_a_restart` |

The bug `bft-keep-part` was first a mistake in the specification: TLC reported it, and the code turned out to
keep the whole new view.

### Limits

- The models are small: four replicas, one or two numbers, two or three views, one to three restarts,
  two different batches. An error that needs more is not seen. The seeded campaign of
  [bft.md](bft.md) goes further without covering everything.
- With two numbers and checkpoints, a second change of view was not checked, and two checks did not
  finish: the one where the liar leads the first view, and the one with a restart. The planted bugs that need two numbers
  and a restart are reported all the same.
- Safety only: that something is ordered in the end is measured by the campaign, not shown here.

## Bounded proofs on the Rust code (Kani)

[`engine/crates/core/src/book/proofs.rs`](../engine/crates/core/src/book/proofs.rs) holds proof
harnesses for the [Kani](https://github.com/model-checking/kani) model checker, compiled only by
`cargo kani`. Kani checks each harness for every value of its symbolic inputs within the stated
bounds, and its unwinding checks fail if a loop could run longer than the bound.

| Harness | What it proves | Bounds |
|---|---|---|
| `slab_queue_stays_well_formed` | Under any sequence of three insertions and removals, a price level's queue is a well-formed doubly linked list holding exactly the orders inserted and not removed, in arrival order, and the slab never holds more than three slots. | 3 operations; prices and quantities 1 to 3 |
| `slab_reuses_the_freed_slot` | A slot freed by a removal is the next one an insertion uses, so the slab does not grow. | 3 insertions, 1 removal |
| `level_fills_in_priority_and_conserves_quantity` | An incoming order of any quantity against a queue of three resting orders of any quantities and owners fills them in arrival order at the level's price, each fill as large as both orders allow, trades exactly the smaller of the incoming and the resting quantity, attributes every trade to both owners, removes exactly the orders it fills completely and reports their ids, and leaves a partly filled order first in the queue with the rest of its quantity. | incoming quantity 1 to 9; 3 resting orders, quantities 1 to 3 |

All three verify with Kani 0.68.0 (CBMC 6.11.0) on Linux (WSL2) on one laptop, in about 1, 32
and 23 seconds (61 s for all three with `cargo kani -p sentinel-core`). Each of four bugs planted
in `book.rs` makes the harness named for it fail:

| Planted bug | Harness | Failed check |
|---|---|---|
| A removal does not update the next order's backward link. | `slab_queue_stays_well_formed` | `slab.nodes[slot].prev == prev` |
| A freed slot is never reused. | `slab_reuses_the_freed_slot` | `c == freed` |
| A level is filled from its latest order. | `level_fills_in_priority_and_conserves_quantity` | `t.maker_order_id == k as u64 + 1` |
| A filled order's id is not reported, so it would stay in the id index. | `level_fills_in_priority_and_conserves_quantity` | `n_filled == k` |

Not proved: the choice of price levels (best price first, stopping at the incoming order's limit)
and the id index. They are a `BTreeMap` and a `HashMap` from the standard library, which Kani
cannot explore at these bounds: a harness that only inserted three ids into the `HashMap` and
removed one ran out of 7 GB of memory. The book as a whole is covered by the differential test and
by the replay of the TLA+ specification's behaviours above.

```bash
cd engine && cargo kani -p sentinel-core        # every harness (Linux or macOS)
```

The proofs run in CI with the same Kani version.

