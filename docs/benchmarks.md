# Order book benchmarks

Latency and throughput of the order book (`sentinel-core`), measured on one laptop. The figures
describe this machine and these workloads only. They were recorded on 2026-12-04 at commit
`1c3103c`; the commands to repeat them are at the end of this page.

All operations are in-process function calls on a single-threaded book. No network, queue or
other thread is involved.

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
  level. Cancelling scans the orders at the order's price, so its cost grows with the level.

Five runs on each system. Each cell gives the lowest and highest value of that percentile over
the five runs, in nanoseconds.

| Operation | System | p50 | p90 | p99 |
|---|---|---|---|---|
| insert | Linux (WSL2) | 94–99 | 133–177 | 250–344 |
| cross | Linux (WSL2) | 86–92 | 186–221 | 309–380 |
| cancel | Linux (WSL2) | 69–72 | 437–780 | 1,080–1,701 |
| insert | Windows | 100 | 200 | 300 |
| cross | Windows | 200 | 200–300 | 400 |
| cancel | Windows | 100 | 400–800 | 1,000–1,800 |

The Windows values are multiples of the 100 ns timer step.

## Criterion benchmarks: `lob_benchmark`

Criterion reports a point estimate of the time per iteration with a 95 % confidence interval,
from 100 samples (20 for the throughput benchmark). One invocation on each system.

### Single operations on a fresh book

Each iteration builds a new book of 20,000 seeded resting orders (bids from 90,000 to 99,900,
asks from 100,100 to 110,000, 1 to 100 lots), which is not timed, and then times one operation on
it:

- `insert`: a bid of 10 lots at 99,900, the highest price a starting bid can have, which rests.
- `cancel`: the order with id 10,000.
- `cross_partial`: a bid of 1 lot at 100,100, which fills once.
- `cross_full`: a bid of 1,000 lots at 105,000, which fills completely against at least 10
  resting asks (none holds more than 100 lots).

| Benchmark | Windows | Linux (WSL2) |
|---|---|---|
| insert | 302 ns [281, 336] | 757 ns [714, 800] |
| cancel | 942 ns [891, 997] | 841 ns [782, 911] |
| cross_partial | 915 ns [875, 957] | 877 ns [792, 999] |
| cross_full | 8.23 µs [7.88, 8.65] | 5.26 µs [5.04, 5.49] |

These figures are higher than the harness's, and insert differs between the two systems by a
factor of about 2.5. The setups differ: here every timed operation runs on a book that was just
built, while the harness repeats operations on one book. The cause of the difference has not
been measured.

### Throughput on a mixed workload

`LOB throughput/mixed_100k_ops` replays 100,000 operations, generated from a fixed seed, on a book
that starts with 10,000 resting orders priced 1 to 20 ticks from a fixed mid of 100,000:

- 65,323 orders: 9,954 priced 20 ticks through the mid with 1 to 50 lots, and the rest priced 1
  to 20 ticks from the mid on their own side with 1 to 10 lots.
- 34,677 cancels, each of an order that is resting at that moment.
- 39,402 trades in total. The benchmark checks this count on every replay.

Building the starting book is not timed.

| System | Time for 100,000 operations | Operations per second |
|---|---|---|
| Windows | 15.41 ms [15.19, 15.63] | 6.49 million [6.40, 6.58] |
| Linux (WSL2) | 13.28 ms [13.21, 13.34] | 7.53 million [7.49, 7.57] |

## Not measured

- Other machines, operating systems and compiler settings. No figure on this page holds beyond
  this laptop.
- Memory allocation. The book allocates on its matching path, for example for the trades it
  returns and for a new price level.
- Latency through a network, gateway or queue. The book has none today.
- The order book's correctness is checked separately, by a differential test against a reference
  implementation (`engine/crates/core/tests/differential.rs`), not by these benchmarks.

Planned: profiling of the matching path and a comparison of data structures for price levels and
cancellation, each change justified by a measurement on this page.

## Commands

From `engine/`, on Windows or Linux:

```bash
cargo build --release -p sentinel-core --bins
./target/release/instant_granularity
./target/release/tail_latency_harness
cargo bench -p sentinel-core --bench lob_benchmark
```

On Windows the binaries end in `.exe`. The harness writes its CSV to standard output and the size
of its book to standard error. `cargo bench -p sentinel-core --bench lob_benchmark -- --test` runs
each benchmark once without timing; CI runs it this way.
