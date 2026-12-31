# Order book benchmarks

Latency and throughput of the order book (`sentinel-core`), measured on one laptop. The figures
describe this machine and these workloads only. Unless another date is given, they were
recorded on 2026-12-06 at commit `41a0e91`, next to the previous design (commit `5e277ea`) where a
comparison is shown; the commands to repeat them are at the end of this page.

All operations are in-process function calls on a single-threaded book. No network, queue or
other thread is involved.

## Design

Each resting order is stored once, in a slab (a vector of slots whose freed slots are reused),
and linked into a doubly linked queue for its price level. Each side's levels are a `BTreeMap`
from price to the first and last slot of the queue, and a hash map takes an order id to its slot.
A cancel therefore finds and unlinks its order in constant time, apart from removing an emptied
level from the map. The previous design kept a `VecDeque` of orders per level and a second copy of
every order in the id map, and a cancel scanned the orders at its price.

## Host

| | |
|---|---|
| CPU | Intel Core i5-12450HX, 8 cores, 12 logical CPUs |
| Memory | 15.7 GB |
| Windows | Windows 11 Home, build 26300, Balanced power plan, on mains power |
| Linux | WSL2 on the same machine, kernel 6.6.114.1-microsoft-standard-WSL2, clock source `tsc` |
| Toolchain | rustc 1.98.1 on both systems |
| Build | Cargo's default `release` and `bench` profiles: opt-level 3, no LTO, 16 codegen units |

The process was not pinned to a core, and the machine was running a normal desktop session, not
an isolated one. The Linux figures come from a virtual machine.

## Timer

`instant_granularity` reads `std::time::Instant` one million times in a row and reports the
smallest and the median non-zero difference between consecutive readings. Three runs on each
system:

| System | Smallest step | Median step |
|---|---|---|
| Windows | 100 ns | 100 ns |
| Linux (WSL2) | 17 ns | 20 ns |

On Windows every timed interval is a multiple of 100 ns, so single operations faster than that
cannot be resolved there. On Linux a timed interval includes about 20 ns of reading the clock.

## Single operations: `tail_latency_harness`

The harness times each operation separately with `Instant` and prints the 50th, 90th and 99th
percentiles (nearest rank) of one million samples per operation:

- The book starts with 100,000 resting bids of 10 lots on 1,000 price levels.
- Each iteration inserts a bid of 10 lots that rests (`insert`), cancels that bid (`cancel`), puts
  it back, and sends an ask priced through every bid, which fills exactly one resting bid
  (`cross`).
- At the end of every run the book held 100,000 bids on 100 levels, an average of 1,000 orders per
  level.

Five runs on each system. Each cell gives the lowest and highest value of that percentile over
the five runs, in nanoseconds.

| Operation | System | p50 | p90 | p99 | p99, previous design |
|---|---|---|---|---|---|
| insert | Linux (WSL2) | 56–58 | 82–87 | 147–162 | 225–349 |
| cross | Linux (WSL2) | 68–72 | 124–139 | 211–243 | 300–389 |
| cancel | Linux (WSL2) | 56–58 | 65–68 | 94–102 | 953–1,603 |
| insert | Windows | 100 | 100 | 200 | 300 |
| cross | Windows | 100 | 200 | 300 | 400 |
| cancel | Windows | 100 | 100 | 100–200 | 1,000–1,800 |

The Windows values are multiples of the 100 ns timer step. The previous design's Linux figures
are five runs of the same harness on 2026-12-06, its Windows figures five runs on 2026-12-04.

## Allocations: `alloc_count`

`alloc_count` installs a global allocator that counts the calls to the system allocator, and
times nothing. On a book of 10,000 bids and 10,000 asks on 1,000 price levels each, it performs
each operation 10,000 times, undoing it before the next, and reports the mean number of
allocations and allocated bytes per operation. The counts are the same on both systems.

| Operation | Allocations | Bytes | Previous design |
|---|---|---|---|
| insert at a new price level | 0 | 0 | 1 (160 bytes) |
| insert at an existing level | 0 | 0 | 0 |
| cancel, level stays | 0 | 0 | 0 |
| cancel of the last order at a price | 0 | 0 | 0 |
| cross that fills once and leaves the level | 1 | 224 | 1 (224 bytes) |
| cross that fills once and empties the level | 2 | 256 | 2 (256 bytes) |

The allocation on a cross is the vector of trades the book returns; the second, when a level
empties, is the list of emptied prices. The slab and the id map grow when the book holds more
orders than ever before; the slab never shrinks.

## Criterion benchmarks: `lob_benchmark`

Criterion reports a point estimate of the time per iteration with a 95 % confidence interval,
from 100 samples (20 for the throughput benchmark). The interval does not cover the variation
between invocations: with identical code, two invocations one after the other on Linux differed
by 14 to 29 % on the single-operation benchmarks and by about 1 % on the throughput benchmark.
The designs are therefore compared in four invocations, previous, new, new, previous, and each
cell below gives the point estimate and interval of the two invocations of that design.

### Single operations on a fresh book

Each iteration builds a new book of 20,000 seeded resting orders (bids from 90,000 to 99,900,
asks from 100,100 to 110,000, 1 to 100 lots), which is not timed, and then times one operation on
it:

- `insert`: a bid of 10 lots at 99,900, the highest price a starting bid can have, which rests.
- `cancel`: the order with id 10,000.
- `cross_partial`: a bid of 1 lot at 100,100, which fills once.
- `cross_full`: a bid of 1,000 lots at 105,000, which fills completely against at least 10
  resting asks (none holds more than 100 lots).

| Benchmark | System | New design | Previous design |
|---|---|---|---|
| insert | Linux (WSL2) | 282 ns [260, 310]; 265 ns [255, 276] | 293 ns [268, 341]; 301 ns [267, 358] |
| cancel | Linux (WSL2) | 815 ns [791, 847]; 877 ns [829, 939] | 1,382 ns [1,345, 1,426]; 1,224 ns [1,188, 1,268] |
| cross_partial | Linux (WSL2) | 529 ns [516, 545]; 613 ns [485, 845] | 551 ns [530, 585]; 455 ns [449, 461] |
| cross_full | Linux (WSL2) | 4.27 µs [4.19, 4.37]; 3.92 µs [3.77, 4.15] | 5.39 µs [5.09, 5.78]; 4.19 µs [4.11, 4.27] |
| insert | Windows | 316 ns [252, 421]; 249 ns [233, 270] | 235 ns [194, 290]; 285 ns [254, 324] |
| cancel | Windows | 959 ns [922, 1,002]; 980 ns [907, 1,068] | 1,442 ns [1,369, 1,524]; 1,647 ns [1,541, 1,770] |
| cross_partial | Windows | 738 ns [674, 813]; 767 ns [715, 835] | 855 ns [783, 945]; 1,115 ns [982, 1,273] |
| cross_full | Windows | 9.34 µs [9.05, 9.64]; 10.85 µs [10.48, 11.22] | 12.75 µs [12.17, 13.40]; 14.29 µs [13.79, 14.80] |

Measured on 2026-12-28 in the order previous, new, new, previous. A cancel is faster with the new
design in every pair; for an insert no difference is shown on either system. These figures are higher
than the harness's because every timed operation runs on a book that was just built, and they are not
comparable with the harness's or with one another across systems to better than the spread shown.

**A slow insert that was not one.** Until then this page said that on Windows an insert into a fresh
book takes 2.5 times as long with the new design. The cause was the benchmark. It let Criterion choose
how many books to build before timing them, one for every ten iterations, and Criterion fits the
number of iterations to the time they take. The new design builds a book faster, so it got more
iterations and two books at a time where the previous one got one, and of two books the first has left
the processor's caches when it is timed. Changing only the measurement time switches the effect for
both designs:

| Measurement time | Books built at a time | New design | Previous design |
|---|---|---|---|
| 3 s | 1 | 190 and 211 ns | 345 and 327 ns |
| 5 s (as before) | 2 for the new, 1 for the previous | 922 and 1,324 ns | 307 and 315 ns |
| 15 s | 1 to 10 for the new, 2 for the previous | 1,526 and 1,377 ns | 1,574 and 1,517 ns |

The benchmark now builds one book at a time and passes it by reference, because moving the new
design's larger book cost it about 50 ns more on Linux.

### Throughput on a mixed workload

`LOB throughput/mixed_100k_ops` replays 100,000 operations, generated from a fixed seed, on a book
that starts with 10,000 resting orders priced 1 to 20 ticks from a fixed mid of 100,000:

- 65,323 orders: 9,954 priced 20 ticks through the mid with 1 to 50 lots, and the rest priced 1
  to 20 ticks from the mid on their own side with 1 to 10 lots.
- 34,677 cancels, each of an order that is resting at that moment.
- 39,402 trades in total. The benchmark checks this count on every replay.

Building the starting book is not timed.

| System | Design | Time for 100,000 operations | Operations per second |
|---|---|---|---|
| Linux (WSL2) | new | 6.15 ms [6.05, 6.25]; 6.04 ms [6.02, 6.07] | 16.2 million [16.0, 16.5]; 16.5 million [16.5, 16.6] |
| Linux (WSL2) | previous | 12.79 ms [12.73, 12.85]; 12.82 ms [12.78, 12.87] | 7.82 million [7.78, 7.86]; 7.80 million [7.77, 7.82] |
| Windows | new | 7.04 ms [7.00, 7.11] | 14.2 million [14.1, 14.3] |
| Windows | previous | 15.41 ms [15.19, 15.63] | 6.49 million [6.40, 6.58] |

The Windows figures are one invocation each, on 2026-12-06 and 2026-12-04.

## Other designs measured and not kept

Each was measured against the design above with the harness (interleaved runs), the allocation
count and Criterion, and kept only if its target improved and no other figure got worse beyond
the run-to-run variation.

| Change | Effect on its target | Why it was not kept |
|---|---|---|
| Remove emptied levels while matching, without the list of emptied prices | one allocation fewer when a cross empties a level | three single-operation benchmarks slower in back-to-back invocations |
| Keep the list of emptied prices in the book between calls | one allocation fewer when a cross empties a level | median insert 3 to 5 ns slower in the harness |
| A call that appends trades to a vector the caller keeps | no allocation for a cross that leaves its level | `cross_full` and the throughput benchmark slower in back-to-back invocations |
| Price levels in a sorted vector, best price last | throughput 20.3 against 16.3 to 16.5 million operations per second, cross median 49–51 against 69–73 ns | cancel of an order deep in the book 1.2 to 1.4 µs against 0.42 to 0.44 µs (removing a level moves the levels behind it), median insert and cancel slower in the harness |

The first and third were judged by a rule that compared single Criterion invocations, whose
variation between invocations was measured only afterwards; the last was judged with the four
invocations described above.

## Not measured

- Other machines, operating systems and compiler settings. No figure on this page holds beyond
  this laptop.
- Allocation on paths other than the six operations counted above, and the time spent in the
  allocator.
- Latency through the gateway, its queue and a network: [observability.md](observability.md#latency-objectives)
  has it, on the same laptop.
- The order book's correctness is checked separately, by a differential test against a reference
  implementation (`engine/crates/core/tests/differential.rs`), not by these benchmarks.
- A sampling profile of the matching path. No profiler was available on this machine.

## Commands

From `engine/`, on Windows or Linux:

```bash
cargo build --release -p sentinel-core --bins
./target/release/instant_granularity
./target/release/tail_latency_harness
./target/release/alloc_count
cargo bench -p sentinel-core --bench lob_benchmark
```

On Windows the binaries end in `.exe`. The harness writes its CSV to standard output and the size
of its book to standard error. `cargo bench -p sentinel-core --bench lob_benchmark -- --test` runs
each benchmark once without timing; CI runs it this way.
