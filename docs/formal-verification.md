# Formal verification of the order book

The order book's behaviour, as its callers see it, is specified in TLA+ and model-checked with
TLC on a bounded model. Behaviours generated from the specification are replayed through the
Rust order book in its tests, so the specification and the implementation are checked against
each other. Separately, the Rust code of the book's queues and of matching within a price level
is checked by bounded proofs with the Kani model checker
([below](#bounded-proofs-on-the-rust-code-kani)).

## Files

| File | What it holds |
|---|---|
| [`spec/OrderBook.tla`](../spec/OrderBook.tla) | The specification: one step per call of `add_limit_order` or `cancel_order`, the invariants and the step properties below, and a constant `Bug` that plants a known error. |
| [`spec/MC.cfg`](../spec/MC.cfg) | The standard bounded model, for running TLC by hand. |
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
fingerprints it saw. The same model with up to 5 calls did not finish within 30 minutes and is
not claimed.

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
python spec/check.py --tla2tools /path/to/tla2tools.jar                 # every check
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

