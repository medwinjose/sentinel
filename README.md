# SENTINEL

[![CI](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml/badge.svg)](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

**A limit-order-book exchange and market simulator in Rust, built to stay correct when its own
replicas fail or lie, and to study what happens when its traders do.**

SENTINEL has three parts: a matching engine with the replication, consensus and
Byzantine-fault-tolerant ordering an exchange needs to survive faults; a study of real
order-book data; and a simulated market with a spoofer, in which a trust-based defence is
tested. All three have results, below, including the models that failed. **The main one: in
simulation the defence cuts a spoofed market maker's adverse selection by about a third. Ignoring
the depth of the book does better still where honest depth says little about the price, and worse
where it says as much as in exchange data. A spoofer that knows the defence and adapts to it takes
the gain away. A market maker that learns from what its trades cost it holds up better, but no better
than one that simply quotes wider.**

## Problem

An exchange has to give every participant the same history of orders and trades, even when a
machine crashes, a message is lost, or a replica reports something false.

Its market can be lied to as well. A market maker posts prices at which it will buy and sell, and
earns the gap between them. Spoofers place large orders they intend to cancel, to suggest demand
or supply that is not there, and a market maker that reads the depth of the book acts on it.

Both are the same kind of problem: participants whose statements cannot be trusted. SENTINEL
builds the first defence and asks whether one for the market works: does discounting each resting
order by a trust score, computed from what an anonymous order feed shows, reduce the harm of
spoofing, and what does it cost honest traders?

## Approach

- **One deterministic core.** The matching engine is single-threaded and gives the same output
  for the same input, so a copy fed the same log of requests reaches the same state. Durability,
  replication, failover and Byzantine fault tolerance are built around that core.
- **Faults are injected, not assumed.** The distributed parts run in seeded simulations that
  crash nodes, cut the network, lose and reorder messages and make replicas lie; a failing run
  replays from its seed. Bugs planted on purpose check that the tests can fail.
- **Criteria come before results.** Specifications, train and test days and pass limits are
  written down first, and a model that misses its limits is reported as failed.
- **The market is simulated with a stated threat model.** Noise and informed traders, a spoofer
  and an Avellaneda-Stoikov market maker trade through the same book. The spoofer aims to move
  the market maker's quotes and the price ([adversary model](docs/threat-model.md)). The
  market maker can count each resting order at a trust weight computed from an anonymous feed
  ([depth trust](docs/depth-trust.md)), or widen its spread by a market-wide score.

## Architecture

```mermaid
graph LR
    subgraph X["Exchange (Rust)"]
        G["Gateway: sessions, sequence numbers"] --> B["Order book, single-threaded"]
        G --> W["Write-ahead log and snapshots"]
        W --> R["Replicas with state-hash checks"]
        W --> C["Replicated sequencer, leader failover"]
        B --> F["Market-data feed with gap recovery"]
        Z["Byzantine-fault-tolerant ordering"]
    end
    subgraph M["Market simulation (Rust)"]
        A["Noise, informed, spoofing agents"] --> B2["Order book"]
        MM["Market maker and trust score"] --> B2
    end
    subgraph D["Research on real data (Rust and Python)"]
        L["Deribit level-2 data"] --> P["Book reconstruction"] --> E["Estimates and model tests"]
        L --> T["Backtester with queue position"]
    end
    E -->|"parameters"| A
```

The gateway, simulation and backtester are separate programs today: the simulation calls the
book directly, or runs its agents as clients of one gateway and its feed on a simulated network
([docs/network-clients.md](docs/network-clients.md)). One command starts the replicated exchange,
its replicas, its feed and the agents as processes on one machine and checks a run with failures
([docs/cluster.md](docs/cluster.md)); the gateway binary itself starts neither replicas nor a
cluster.

| Topic | Page |
|---|---|
| Every component and how they fit together; starting, stopping and watching the programs | [architecture](docs/architecture.md) · [operations](docs/operations.md) |
| Network protocol, risk checks, log, replicas | [protocol](docs/protocol.md) · [risk](docs/risk.md) · [durability](docs/durability.md) · [replication](docs/replication.md) |
| Metrics, traces and latency | [observability](docs/observability.md) |
| Experiments that survive lost workers and wrong results | [scheduler](docs/scheduler.md) |
| Fuzzing, and clients that flood or do not read | [fuzzing](docs/fuzzing.md) |
| Agreement under crashes and under lying replicas; everything started at once | [consensus](docs/consensus.md) · [bft](docs/bft.md) · [cluster](docs/cluster.md) |
| TLA+ specifications and Kani proofs | [formal-verification](docs/formal-verification.md) |
| Agents, market maker, trust weights and their test, metrics | [threat-model](docs/threat-model.md) · [depth-trust](docs/depth-trust.md) · [confirmatory](docs/confirmatory.md) · [informative-depth](docs/informative-depth.md) · [robustness](docs/robustness.md) · [learning-from-trades](docs/learning-from-trades.md) · [market-maker](docs/market-maker.md) · [execution-metrics](docs/execution-metrics.md) |
| Data, estimates, simulator against data | [data-pipeline](docs/data-pipeline.md) · [empirical-microstructure](docs/empirical-microstructure.md) · [price-discovery](docs/price-discovery.md) · [signal-research](docs/signal-research.md) · [quoting-strategies](docs/quoting-strategies.md) · [execution-schedules](docs/execution-schedules.md) · [fi2010-benchmark](docs/fi2010-benchmark.md) · [stylised-facts](docs/stylised-facts.md) |
| Backtester, Python interface, agents as clients | [backtester](docs/backtester.md) · [python-interface](docs/python-interface.md) · [network-clients](docs/network-clients.md) · [exchange-latency](docs/exchange-latency.md) |

## Results

### The defence against spoofing

Simulation, not calibrated to data. Hypotheses, tests and limits were
[published first](docs/preregistration.md); 1,000 seeds, every arm on the same ones. Adverse
selection at 5 s in ticks × lots per run; paired t-tests with Holm's correction; brackets are 95 %
bootstrap intervals.

| Question | Result |
|---|---|
| Is weighting depth by trust better than ignoring depth? | **Not in the standard market.** Ignoring depth is better: the weights leave 46.5 [41.1, 51.8] more adverse selection (300.8 against 254.3) |
| And where honest depth foretells the price as well as in the Deribit data? | **Yes, there.** The weights leave 39.8 [37.6, 42.1] less than ignoring depth and 35.6 [33.7, 37.5] less than reading it in full (65.5 against 105.3 and 101.1), and still less than both when the layer is split. A second market with a [plan of its own](docs/informative-depth.md), 1,000 other seeds; amounts per run do not compare between the two |
| Is it better than reading depth in full, in the standard market? | Yes: 141.0 [135.2, 147.0] less (300.8 against 441.8), lower in 939 of 1,000 seeds |
| Does it cost the market maker anything without a spoofer? | Not measurably against reading depth in full: +1.3 [−0.9, 3.5], within the margin of 23 set beforehand |
| What does it cost honest traders? | 15.9 % of the quantity they display is discounted, and 15.6 % without a spoofer |
| **Does it hold against a spoofer that adapts to it?** | **No.** Against the best of 384 scripted attacks made for each, the weights do no better than reading depth in full, in either market (−5.4 [−20.2, 9.2] and +2.4 [−4.0, 8.7]); against the strongest attack found, a learning spoofer, they do worse (+184 and +718 per run of 300 s). None of those attacks makes money. [Plan published first](docs/robustness.md), 1,000 other seeds |
| Can a market maker learn its way out of it? | **Not better than by quoting wider.** One that sets its distance and its use of depth by what its trades cost it ends 53 to 247 ticks × lots per run above those that read, weight or ignore depth, each facing the strongest attack of limited cost made for it; against one that always quotes 6 ticks wider, −4.3 [−9.7, 1.0] and −17.4 [−21.9, −13.0]. Another measure: its result at the true value, beside a second market maker. [Plan published first](docs/learning-from-trades.md), 1,000 other seeds |
| Does it hold in other settings, against the standard spoofer? | Yes, in 110 of 112 comparisons over 56 settings; not where honest orders follow the value ten times a second |
| What if the spoofer splits its layer into 25 orders? | Most of the gain goes: 31.3 [26.8, 36.1] less than reading depth in full |
| Would it help to know who owns each order, or to widen the spread instead? | Owner ids give no advantage (+5.8 [1.2, 10.4] against the anonymous weights). Widening the spread by a market-wide trust score is worse than no defence (+114.6 [108.9, 120.4]) |

![What the depth weights do for the market maker, in simulation](docs/figures/confirmatory.svg)

Data: [confirmatory-runs.csv](docs/evidence/confirmatory-runs.csv). Every comparison, and the
commands: [docs/confirmatory.md](docs/confirmatory.md); for the market with informative depth
[docs/informative-depth.md](docs/informative-depth.md). The rows on the comparison with full depth, the
cost, the split layer and owner ids are for the standard market.

### The exchange under faults

Seeded simulation unless marked otherwise; timings are from one laptop.

| Question | Result |
|---|---|
| Do nodes agree when leaders crash, links partition and messages are lost? | Yes in all 300 runs with a sync on every batch (200 with 3 nodes, 100 with 5) and in the same 300 with a sync every 16 records: no two nodes committed different records, and every acknowledged request was applied once ([consensus](docs/consensus.md)) |
| Do clients see a consistent exchange? | In 600 further runs with skewed clocks and resent requests, every client history was linearizable against a model written apart from the engine |
| How long does failover take? | Median 203 ms with 3 nodes and 200 ms with 5, over loopback TCP, 50 runs each |
| How long does an order take through the replicated exchange? | Median 2.2 ms with 3 nodes and 2.9 ms with 5 at 200 requests per second, every record on disk at a majority before the answer; 99th percentile about 3 to 4 ms in runs without a disk stall and 87 to 174 ms in runs with one. Pooled, within the objectives set beforehand. One gateway without a log: 0.04 and 0.15 ms at 5,000 per second ([observability](docs/observability.md)) |
| What if replicas lie? | In 270 runs with up to f of 3f + 1 replicas faulty, no two correct replicas disagreed, every faulty replica that left evidence was excluded, and no correct one was. In 19,395 further runs replicas were stopped at every single write to disk and started again, and none contradicted itself. As processes over TCP, four replicas order about 3,700 requests per second, against 14,800 for three crash-tolerant nodes ([bft](docs/bft.md)) |
| What survives a crash? | A log cut at each of 17,084 byte offsets recovered exactly the records before the cut, and each of 8,508 single-bit flips was reported ([durability](docs/durability.md)) |
| Does it hold together as real processes? | One command starts three nodes, three replicas, the feed and the agents, kills two nodes and corrupts a replica on the way: in 20 of 20 runs on Windows and 10 of 10 on Linux the agents' results equalled a run without a network, the nodes' logs were equal, and the wrong replica was found and rebuilt ([cluster](docs/cluster.md)) |
| Can an experiment outlive the processes that run it? | In 600 runs of the experiment scheduler with crashes, partitions and stalled workers, every job ended with its right result. In half of them one of five workers returned wrong results; it was found out each time, with one job in five given to two workers. As real processes: a network training whose worker was killed twice ended with the same predictions as an uninterrupted one ([scheduler](docs/scheduler.md)) |
| How fast is the matching engine? | Median 56 to 72 ns per operation, 99th percentile 94 to 243 ns, 16.2 to 16.5 million operations per second on a mixed load, in-process under Linux (WSL2) ([benchmarks](docs/benchmarks.md)) |

### Real order-book data

Deribit BTC-PERPETUAL, twelve days (the first of each month, 2025-12 to 2026-11), from the free
sample files of [Tardis.dev](https://tardis.dev). Models are
fitted on the first six days and tested on the last six. Brackets are 95 % block-bootstrap
intervals. **Every finding on one page, with method and command: [docs/quant.md](docs/quant.md).**

| Question | Result |
|---|---|
| Does order-flow imbalance explain price changes? | 1 s changes: R² 0.37 on the training days, 0.20 [0.13, 0.25] on the test days |
| How much of the order flow follows from earlier orders? | About 85 % (branching ratio 0.853 [0.831, 0.861]; test days 0.852), nearly all on the same side |
| Does the impact of an order last? | It decays: 4.7 ticks after one order, 2.7 [2.4, 2.9] after 100; it hardly grows with size (exponent 0.08 [0.07, 0.09]) |
| How volatile is the mid? | About 131 ticks² per second [115, 150], 43 % a year, and likely somewhat more, since the estimate rises with its bandwidth; its returns are positively autocorrelated, so the usual independent-noise model does not fit |
| Can the next half hour's variance be forecast? | Better than by repeating the last value: a regression on the last 0.5, 2 and 4 hours lowers the QLIKE loss by 0.096 ([0.055, 0.138], a t interval over the six test days), on every one of them. No advantage over GARCH, and none from jumps or semivariances, is shown on six days |
| Can the next move be predicted? | Its direction, in part: boosted trees reach an AUC of 0.788 at 1 s, 0.030 [0.026, 0.034] above the micro-price. Its size, hardly: the best forecast lowers the squared error by about 2 %, at 10 s. No trading cost is included |
| Do the signals survive the size of the search? | Yes for the book-state signals: of 39 signal-horizon trials tested with purged folds, Holm keeps 29 and Benjamini–Hochberg 32; the best trading rule has a deflated Sharpe ratio above 0.9999 and a probability of backtest overfitting of 0. Trading it breaks even at a fee of 0.3–0.7 bp, with no latency modelled ([details](docs/signal-research.md)) |
| How should a 30-minute order be spread? | Trading early (Almgren–Chriss, κT = 3) lowers the cost's standard deviation from 15.7 to 11.9 bp, on every test day, at no measurable extra cost. Posting at the touch costs 1.5 bp on average against 0.6 for crossing at the start of each minute, but the replay's prices do not react to the order, and a rough model of the missing impact reverses that ranking ([details](docs/execution-schedules.md)) |
| What does latency cost a market maker? | On the replayed days, 10 ms between a decision and its effect raises the daily loss of the better quoting rule to 2.4 times that without latency, on every day: not through more adverse selection per unit traded, which falls, but because more of its stale quotes are hit. In the simulation, the 2–6 ms that the replicated exchange typically adds show no measurable cost ([details](docs/exchange-latency.md)) |
| Which of three exchanges moves first? | For bitcoin perpetuals on Binance, Bybit and OKX, trades on OKX move about 25 ms [25, 40] before those on Bybit (99.29 % interval). Between Binance and either of the others no leader is shown, and no venue dominates the long-run price. Shares computed from quotes are left out: on simulated feeds they measured how often each venue sends quotes ([details](docs/price-discovery.md)) |

The depth weights were also applied to every order of a real exchange (bitcoin perpetual on
Hyperliquid, 30 days of December 2025; [Albers et al.](https://doi.org/10.5281/zenodo.18184441),
CC BY 4.0). They foretell well which orders will be cancelled within 5 s (AUC 0.84), but half of all
orders near the best price are gone after 0.4 s, so they remove 76 % of the depth, and what is left
says less about the next price change on each of the 30 days ([details](docs/order-level.md)).

On the public FI-2010 dataset (five Nasdaq Nordic stocks, ten days of June 2010; Ntakaris et
al., CC BY 4.0), with the dataset paper's nine anchored folds, boosted trees and a network that
reads the last 100 order-book samples beat the paper's ridge regression in all nine folds at
every horizon (macro F1 0.48–0.64 and 0.72–0.77 against 0.30–0.44). The published labels,
however, mostly record a move the current and earlier samples already show, so these scores do
not show that the next moves can be forecast. On targets that start after everything the
features show, which includes the move into the next sample, every model ranks the direction of
the next moves better than the last move does (AUC 0.62–0.70, best for the trees), but the best
macro F1 is 0.47, and at the shortest horizon all of them classify worse than carrying the last
move on ([details](docs/fi2010-benchmark.md)).

![Predictors of the mid-price compared out of sample](docs/figures/prediction-skill.svg)

### What failed

| Model or check | Outcome |
|---|---|
| Simulator with parameters estimated from the data | Fails 2 of 8 checks on the test days, and its spread is wide 74 % of the time against 2.4 % in the data. It is **not calibrated** ([details](docs/stylised-facts.md#a-configuration-with-parameters-estimated-from-data)) |
| Joint fit of eight agent parameters, with orders that follow the price | Passes 7 of 8 checks on the test days and on six further days kept aside; all 8 were required. Its price varies more than twice as much as the data's, and its own test rejects it (J = 178 on 2 degrees of freedom) ([details](docs/stylised-facts.md#the-agent-model-fitted-by-simulated-moments)) |
| Queue-reactive models of the best quotes | The first fails all 5 criteria on the test days, the second 3 of 5. On six further days kept aside, the second fails 4 of 5, and 2 of 5 when re-estimated on the three days before ([details](docs/empirical-microstructure.md#a-queue-reactive-model-of-the-touch)) |
| Exponential fill intensity, the market maker's own assumption | Rejected by the data ([details](docs/empirical-microstructure.md#fill-intensity-against-distance)) |
| Quoting strategies on the backtester (join the touch, Avellaneda–Stoikov, Guéant–Lehalle–Fernandez-Tapia, the latter with a weighted-mid fair value) | All four lose on every one of the twelve days, at 10 ms latency and no fee: adverse selection exceeds spread capture. The inventory-aware rules lose a third to a half as much as joining the touch, mainly by trading less ([details](docs/quoting-strategies.md)) |
| Model checking of the replicated sequencer | With batched syncs, safety is checked completely only for at most one change of leader; four larger models and the liveness check did not finish, without an error found. With every record synced both are complete on small models ([details](docs/formal-verification.md)) |
| A planted consensus bug in the 3-node history check | Not caught: with 3 nodes it changes nothing a client can see. Caught in 14 of 20 runs with 5 nodes ([details](docs/consensus.md#how-it-is-checked)) |

## Engineering

- **Tests:** 598 Rust tests (one of them for Windows only, and two longer checks run by name) and
  558 Python tests: unit, property-based, differential (the book against a separate reference
  implementation), crash and network fault injection, and fixed-seed fingerprints.
- **Fuzzing:** eight coverage-guided targets for everything that reads bytes from a client, a peer
  or a file; what they found is fixed and has a test each ([details](docs/fuzzing.md)).
- **Formal methods:** TLA+ specifications of the order book, the replicated sequencer, the ordering
  that tolerates lying replicas and the divergence check, with behaviours of the book's specification
  replayed through the Rust code; Kani proofs of the book's queues and of matching within a price
  level.
- **Determinism:** a 500-seed sweep is byte-identical on Windows and Linux and with 1, 7 or 12
  threads.
- **CI:** formatting, Clippy with warnings denied (no `unwrap`, `expect` or `panic!` outside
  tests), all tests, the Kani proofs, one pass of each benchmark, the whole exchange run with
  killed nodes, and a documentation check that rejects unsupported wording.

What each check covers, and the bugs planted to test it: [docs/testing.md](docs/testing.md).

## Quick start

Requirements: a stable Rust toolchain (checked with 1.98.1) and Python 3.10 or later (checked with
3.12 and 3.14).

```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --workspace
cargo test --workspace
cargo run --release -p sentinel-agents --bin sentinel-sim -- run --seed 42 --steps 5000
cargo run --release -p sentinel-cluster
```

The last command runs the whole exchange with failures for up to a minute and prints its checks.

`sentinel-sim sweep --out sweep.csv` runs three parameter regimes for 500 seeds each, with the
trust modifier off and at `s = 10`, and writes one row per seed; `phase-boundary` does the same
over a 30-cell grid. Neither computes a test statistic. Output is simulated, in ticks.

The Python package and the documentation check, from `sentinel/engine` on Linux or macOS
(Debian and Ubuntu need the `python3-venv` package):

```bash
cd ../analysis
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -e ".[dev,ml]"
python -m pytest
cd ..
bash scripts/check-docs.sh
```

On Windows (PowerShell), create the environment with `python -m venv .venv` and run
`.venv\Scripts\python.exe` in place of `python`. The Python tests of the engine interface load
the library that `cargo build --workspace` builds, and are skipped if it is missing; the tests of
the gradient-boosted trees and the network need the extra `ml` (scikit-learn) and are skipped
without it, and those of the FI-2010 sequence network need the extra `deep` (PyTorch). No
test uses the network beyond the loopback address.

Most results on real data need the sample files of Deribit, Binance, Bybit and OKX, which are not in
the repository: the licence of Tardis.dev does not allow redistribution, so fetch the free
first-of-month files from there
([which files](docs/data-pipeline.md)). The derived statistics behind each table are in
[docs/evidence](docs/evidence), and each page names the command that makes them.

## Research status and roadmap

SENTINEL is in active development. Its research question: in a simulated limit order book whose
market maker reads displayed depth, does discounting each resting order by a trust score computed
from an anonymous order-level feed (order ids, no owner ids) reduce the adverse selection that
layering causes, and what does it cost honest liquidity providers? The
experiments answer it for a spoofer that does not adapt: yes against reading depth in full; against
ignoring it, [no](docs/confirmatory.md) where honest depth says little about the price and
[yes](docs/informative-depth.md) where it says as much as in the Deribit data. Against a spoofer that
knows the defence and adapts, [no](docs/robustness.md); a market maker that learns from its trades
does better there, but [not better](docs/learning-from-trades.md) than one that quotes wider.

## Limitations

- **The simulated market is not a real one.** It is not calibrated, its book is thin, and its
  spoofer harms the market maker without making a profit itself.
- **The defence pays only where honest depth is informative, and a spoofer that knows it beats it.**
  In the standard market a layer split into orders of honest size mostly escapes the weights, and they
  fail where honest orders are cancelled as fast as spoofing ones. On the
  one real exchange whose orders were studied, most live for less than a second.
- **Most results on real data rest on twelve separate days of one instrument on one
  venue.** The market changed between the training and the test days.
- **The exchange runs on one machine.** The consensus cluster and the Byzantine-fault-tolerant
  ordering have run over loopback TCP only. Every port accepts loopback addresses
  only, and only the latter's ports check who connects.
- **The replicated sequencer tolerates nodes that stop, not nodes that lie.** While a majority's
  disks stall, no order is answered.
- **Formal checks cover small models and bounded inputs,** not the whole system.
- **The backtester estimates queue position** from data without order ids, and its orders do not
  move the market.
- **FI-2010's labels mostly record past moves, and some of its features look one sample ahead,**
  so scores on the published labels measure how well a model reads them, not forecasting.

The full list, with figures: [docs/limitations.md](docs/limitations.md).

## Repository layout

| Path | Contents |
|---|---|
| `engine/crates/core` | Order book and its proofs |
| `engine/crates/agents` | Trading agents, trust score, market maker, `sentinel-sim` |
| `engine/crates/gateway` | Gateway, feed, log, replication, consensus |
| `engine/crates/bft` | Byzantine-fault-tolerant ordering |
| `engine/crates/cluster` | The whole exchange as processes, with one command |
| `engine/crates/jobs` | Experiment scheduler on the replicated log |
| `engine/crates/backtest` | Level-2 replay and fill model |
| `engine/crates/metrics` | Markouts and exact P&L attribution |
| `engine/crates/netsim` | The agents as clients of the gateway and feed |
| `engine/crates/ffi` | C interface used from Python |
| `engine/fuzz` | Fuzz targets (Linux, nightly) |
| `analysis` | Data pipeline, estimators, model fits |
| `spec` | TLA+ specifications and exported traces |
| `docs` | One page per topic, figures, result files |

## License

Apache-2.0. See [LICENSE](LICENSE).
