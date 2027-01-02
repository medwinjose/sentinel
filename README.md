# SENTINEL — A Fault-Tolerant Exchange and the Traders Who Try to Fool It

[![CI](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml/badge.svg)](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org/)

**A limit-order-book exchange in Rust that stays correct when its own machines crash or lie, and a
research programme on what happens when its traders do: real order-book data, market making, and a
defence against spoofing tested up to the attacker who beats it.**

| | Main results |
|---|---|
| **Exchange** | **No disagreement** between correct nodes in 600 simulated runs with crashes, partitions and lost messages, nor in 270 with lying replicas; every faulty replica that left evidence was excluded, and no correct one was |
| **Speed** | Matching at a median of **56–72 ns** per operation; failover in about **200 ms**; an order through three replicated nodes in **2.2 ms** (one laptop) |
| **Real data** | Order-flow imbalance explains **20 %** of 1 s price changes out of sample; about **85 %** of orders follow from earlier ones |
| **Defence** | Trust weights cut a spoofed market maker's adverse selection by **a third**, and **a spoofer that adapts to them takes the gain away** |

The last row is simulation. Models that failed their own criteria are listed [below](#what-failed).

---

## The problem

An exchange has to give every participant the same history of orders and trades, even when a machine
crashes, a message is lost, or a replica reports something false.

Its market can be lied to as well. A market maker posts prices at which it will buy and sell, and
earns the gap between them. Spoofers place large orders they intend to cancel, to suggest demand or
supply that is not there, and a market maker that reads the depth of the book acts on it.

Both are the same kind of problem: **participants whose statements cannot be trusted.** SENTINEL
builds the first defence and tests one for the second.

## The approach

- **One deterministic core.** The matching engine is single-threaded and gives the same output for the
  same input, so a copy fed the same log reaches the same state. Durability, replication, failover and
  Byzantine fault tolerance are built around it.
- **Faults are injected, not assumed.** Seeded simulations crash nodes, cut the network, lose and
  reorder messages and make replicas lie; a failing run replays from its seed.
- **The checks are checked.** Bugs are planted on purpose in the code and in the specifications, and a
  check that misses one is improved.
- **Criteria come before results.** Specifications, train and test days and pass limits are written down
  first; the experiments on the defence were published before their seeds were run.
- **A stated threat model.** Noise and informed traders, a spoofer and an Avellaneda–Stoikov market maker
  trade through the same book. The spoofer aims to move the market maker's quotes and the price
  ([threat model](docs/threat-model.md)).

## Architecture

```mermaid
graph LR
    subgraph X["Exchange (Rust)"]
        G["Gateway: sessions, risk checks"] --> B["Order book, single-threaded"]
        G --> W["Write-ahead log and snapshots"]
        W --> R["Replicas with state-hash checks"]
        W --> C["Replicated sequencer, leader failover"]
        B --> F["Market-data feed with gap recovery"]
        Z["Byzantine-fault-tolerant ordering"]
    end
    subgraph M["Market simulation (Rust)"]
        A["Noise, informed, spoofing agents"] --> B2["Order book"]
        MM["Market maker and trust weights"] --> B2
    end
    subgraph D["Research on real data (Rust and Python)"]
        L["Level-2 data"] --> P["Book reconstruction"] --> E["Estimates and model tests"]
        L --> T["Backtester with queue position"]
    end
    E -->|"parameters"| A
```

The exchange, the simulation and the backtester are separate programs that share the book, the metrics
or the protocol. One command starts the replicated exchange, its feed and the agents as processes on one
machine and checks a run with failures. Every component: [docs/architecture.md](docs/architecture.md).
**All pages by topic: [docs/README.md](docs/README.md).**

## Results

### The exchange under faults

Seeded simulation unless marked otherwise; timings are from one laptop.

| Question | Result |
|---|---|
| Do nodes agree when leaders crash, links partition and messages are lost? | **Yes, in all 600 runs** with 3 and 5 nodes: no two nodes committed different records, and every acknowledged request was applied once ([consensus](docs/consensus.md)) |
| Do clients see a consistent exchange? | **Yes:** in 600 further runs every client history was linearizable against a model written apart from the engine |
| What if replicas lie? | In 270 runs with up to f of 3f + 1 replicas faulty, **no two correct replicas disagreed** and no correct one was excluded. Stopped at every write to disk and started again in 19,395 runs, none contradicted itself ([bft](docs/bft.md)) |
| What does that cost? | As processes over TCP, about **3,700** requests per second with four replicas that tolerate a liar, against **14,800** with three nodes that tolerate a crash |
| How long does failover take? | Median **203 ms** with 3 nodes, 200 ms with 5, over loopback TCP |
| How long does an order take? | Median **2.2 ms** through 3 nodes at 200 requests per second, on disk at a majority before the answer; one gateway without a log, 0.04 ms ([observability](docs/observability.md)) |
| What survives a crash? | A log cut at each of 17,084 byte offsets recovered **exactly** the records before the cut; each of 8,508 single-bit flips was reported ([durability](docs/durability.md)) |
| Does it hold as real processes? | Two nodes killed and one replica corrupted on the way: **30 of 30 runs** ended as a run without a network does ([cluster](docs/cluster.md)) |
| How fast is the matching engine? | Median **56–72 ns** per operation, 99th percentile 94–243 ns, **16 million** operations per second in-process under Linux (WSL2) ([benchmarks](docs/benchmarks.md)) |

### Real order-book data

Deribit BTC-PERPETUAL, twelve days (the first of each month, 2025-12 to 2026-11), from the free sample
files of [Tardis.dev](https://tardis.dev). Fitted on the first six days, tested on the last six; brackets
are 95 % block-bootstrap intervals. **Every finding with its method and command:
[docs/quant.md](docs/quant.md).**

| Question | Result |
|---|---|
| Does order-flow imbalance explain price changes? | At 1 s, R² **0.20** [0.13, 0.25] on the test days (0.37 on the training days) |
| How much of the order flow follows from earlier orders? | About **85 %** (branching ratio 0.853 [0.831, 0.861]; test days 0.852) |
| Does the impact of an order last? | It decays: 4.7 ticks after one order, **2.7** [2.4, 2.9] after 100, and hardly grows with size |
| Can the next move be predicted? | Its direction, in part: boosted trees reach an AUC of **0.788** at 1 s, 0.030 [0.026, 0.034] above the micro-price. Its size, hardly |
| Do the signals survive the size of the search? | 29 of 39 trials pass Holm's correction; the best trading rule breaks even at a fee of only 0.3–0.7 bp ([details](docs/signal-research.md)) |
| How should a 30-minute order be spread? | Trading early lowers the cost's standard deviation from 15.7 to **11.9 bp** at no measurable extra cost ([details](docs/execution-schedules.md)) |
| What does latency cost a market maker? | 10 ms raises its daily loss to **2.4 times** that without latency, because more stale quotes are hit ([details](docs/exchange-latency.md)) |
| Which of three exchanges moves first? | Trades on OKX move about **25 ms** [25, 40] before those on Bybit; no other leader is shown ([details](docs/price-discovery.md)) |

![Predictors of the mid-price compared out of sample](docs/figures/prediction-skill.svg)

Two public datasets were studied as well. On every order of a real exchange over 30 days, the trust
weights foretell cancellations well (AUC 0.84) but **make depth less informative on every day**
([details](docs/order-level.md)). On FI-2010, the published labels **mostly record moves that have already
happened**; on targets that lie ahead, direction can be ranked (AUC 0.62–0.70) but hardly classified
([details](docs/fi2010-benchmark.md)).

### The defence against spoofing

Simulation, not calibrated to data. Each resting order is counted at a trust weight computed from an
anonymous feed. Each experiment's plan was published first and run once on 1,000 fresh seeds. Differences
are adverse selection at 5 s in ticks × lots per run; negative is better for the weights; brackets are
95 % bootstrap intervals.

| Trust weights against | Honest depth says little (standard market) | Honest depth foretells the price, as in the data |
|---|---|---|
| Reading depth in full | **−141.0** [−147.0, −135.2] | **−35.6** [−37.5, −33.7] |
| Ignoring depth | **+46.5** [41.1, 51.8]: ignoring is better | **−39.8** [−42.1, −37.6] |
| Reading in full, facing the best scripted attack made for each | −5.4 [−20.2, 9.2]: no difference shown | +2.4 [−4.0, 8.7]: no difference shown |
| Reading in full, facing the strongest attack found | **+184: worse** | **+718: worse** |

- **Cost to honest traders:** 15.9 % of the quantity they display is discounted; without a spoofer the
  market maker loses nothing measurable.
- **Evasion:** a spoofer that splits its layer into 25 orders escapes most of the weights in the standard market.
- **Owner ids** give no advantage over the anonymous feed, and widening the spread by a market-wide score
  is worse than no defence.
- **Learning instead:** a market maker that sets its quotes by what its trades cost it beats all of the
  above under attack, but **not one that simply quotes 6 ticks wider**.

Pages: [standard market](docs/confirmatory.md) · [informative depth](docs/informative-depth.md) ·
[adapting spoofer](docs/robustness.md) · [learning from trades](docs/learning-from-trades.md)

![What the depth weights do for the market maker, in simulation](docs/figures/confirmatory.svg)

### What failed

| Model or check | Outcome |
|---|---|
| Simulator with parameters estimated from the data | Fails **2 of 8** checks on the test days; it is **not calibrated** ([details](docs/stylised-facts.md#a-configuration-with-parameters-estimated-from-data)) |
| Joint fit of eight agent parameters | Passes 7 of 8 checks, all 8 were required; its own test rejects it ([details](docs/stylised-facts.md#the-agent-model-fitted-by-simulated-moments)) |
| Queue-reactive models of the best quotes | The first fails all 5 criteria on the test days, the second 3 of 5 ([details](docs/empirical-microstructure.md#a-queue-reactive-model-of-the-touch)) |
| Exponential fill intensity, the market maker's own assumption | Rejected by the data ([details](docs/empirical-microstructure.md#fill-intensity-against-distance)) |
| Four quoting strategies on the backtester | **All lose on every one of the twelve days**: adverse selection exceeds spread capture ([details](docs/quoting-strategies.md)) |
| Model checking of the larger models | Several did not finish, without an error found; the small ones are complete ([details](docs/formal-verification.md)) |

## Engineering

- **Tests:** **625** Rust and **558** Python tests: unit, property-based, differential against a separate
  reference book, crash and network fault injection, and fixed-seed fingerprints.
- **Formal methods:** TLA+ specifications of the order book, the replicated sequencer, the ordering that
  tolerates lying replicas and the divergence check; Kani proofs of the book's queues.
- **Fuzzing:** eight coverage-guided targets for everything that reads bytes from a client, a peer or a file.
- **Determinism:** a 500-seed sweep is byte-identical on Windows and Linux and with 1, 7 or 12 threads.
- **CI:** formatting, Clippy with warnings denied (no `unwrap`, `expect` or `panic!` outside tests), all
  tests, the Kani proofs, the whole exchange run with killed nodes, and a documentation check.

- **Planted bugs:** one set of 214 run against every check; **180 were caught**, and 26 of the 27 gaps
  have a test now ([details](docs/planted-bugs.md)).

What each check covers: [docs/testing.md](docs/testing.md).

## Quick start

Requires a stable Rust toolchain (checked with 1.98.1).

```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --workspace
cargo test --workspace
```

Run the whole exchange with failures (up to a minute; prints its checks), then one market simulation:

```bash
cargo run --release -p sentinel-cluster
cargo run --release -p sentinel-agents --bin sentinel-sim -- run --seed 42 --steps 5000
```

The Python package, from `sentinel/analysis` with Python 3.10 or later (Linux or macOS):

```bash
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -e ".[dev,ml]"
python -m pytest
```

On Windows create the environment with `python -m venv .venv` and run `.venv\Scripts\python.exe` in place
of `python`. Tests whose optional part is missing are skipped: the engine's library (built by
`cargo build --workspace`), scikit-learn (extra `ml`) and PyTorch (extra `deep`).

**Data.** The exchange files are not in the repository, because their licence does not allow
redistribution; [docs/data-pipeline.md](docs/data-pipeline.md) says which free files to fetch. The derived
statistics behind each table are in [docs/evidence](docs/evidence), and each page names the command that
makes them.

## Research status

SENTINEL is an active research project. Its question: does discounting each resting order by a trust
score, computed from an anonymous order-level feed, reduce the adverse selection that spoofing causes, and
what does it cost honest liquidity providers? **The answer so far:** yes against reading depth in full;
against ignoring depth, only where honest depth foretells the price; and not against a spoofer that knows
the defence and adapts.

## Limitations

- **The simulated market is not a real one:** it is not calibrated, its book is thin, and its spoofer harms
  the market maker without making a profit itself.
- **Most results on real data rest on twelve separate days** of one instrument on one venue, and the market
  changed between the training and the test days.
- **The exchange runs on one machine,** over loopback addresses only; only the ports of the
  Byzantine-fault-tolerant ordering check who connects.
- **The replicated sequencer tolerates nodes that stop, not nodes that lie;** the ordering that tolerates
  liars is a separate, slower one.
- **Formal checks cover small models and bounded inputs,** not the whole system.
- **The backtester estimates queue position** from data without order ids, and its orders do not move the
  market.

The full list, with figures: [docs/limitations.md](docs/limitations.md).

## Repository layout

| Path | Contents |
|---|---|
| `engine/crates/core` | Order book and its proofs |
| `engine/crates/gateway` | Gateway, risk checks, feed, log, replication, consensus |
| `engine/crates/bft` | Byzantine-fault-tolerant ordering |
| `engine/crates/cluster` | The whole exchange as processes, with one command |
| `engine/crates/agents` | Trading agents, trust weights, market maker, `sentinel-sim` |
| `engine/crates/backtest`, `metrics` | Level-2 replay with a fill model; markouts and exact P&L attribution |
| `engine/crates/netsim`, `jobs`, `ffi` | Agents as network clients; experiment scheduler; C interface for Python |
| `engine/fuzz` | Fuzz targets (Linux, nightly) |
| `analysis` | Python: data pipeline, estimators, experiments |
| `spec` | TLA+ specifications and exported behaviours |
| `docs` | One page per topic ([index](docs/README.md)), figures, result files |
| `scripts` | Documentation check; planted bugs ([index](scripts/README.md)) |

## License

Apache License 2.0. See [LICENSE](LICENSE).
