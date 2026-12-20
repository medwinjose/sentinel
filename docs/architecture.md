# Architecture

What each component of SENTINEL does today. The [README](../README.md#architecture) has an
overview diagram;
the agents' behaviour is described in [threat-model.md](threat-model.md) and the market maker in
[market-maker.md](market-maker.md).

## The simulation

```mermaid
graph TD
    subgraph Offline["analysis/ (Python, offline)"]
        A["Binance public REST: depth and trades"] --> P["Preprocess to Parquet"]
        P --> C["Hawkes maximum likelihood and goodness of fit"]
    end

    subgraph Engine["engine/ (Rust, run by sentinel-sim and the tests)"]
        V["Fundamental value V, latent random walk"] -->|"observed with noise"| I
        H["Hawkes arrivals, hand-set parameters"] --> N["Noise trader"]
        H --> I["Informed trader"]
        H --> S["Spoofer"]
        N --> B["Order book"]
        I --> B
        S --> B
        M["Avellaneda-Stoikov market maker"] --> B
        B -->|"trade prices, best prices and imbalance of the other agents"| M
        B -->|"imbalance"| N
        M -.->|"fills"| X["Execution metrics"]
        N -.->|"orders, cancels, fills"| T["Trust scorer"]
        I -.-> T
        S -.-> T
        T -->|"trust weighted by recent order flow"| M
    end
```

## Components

| Component | Location | What it does today |
|---|---|---|
| Order book | `engine/crates/core` | Price-time priority matching of limit orders on integer tick prices, with partial fills and cancel by id. Each resting order is stored once, in a slab, and linked into a queue for its price level; each side's levels are a `BTreeMap`, and an id index gives an order's slot, so a cancel takes constant time apart from removing an emptied level. It rejects an order whose price is below one tick, whose quantity is zero or above 2^32 − 1 lots, or whose id belongs to a resting order. Each order carries its owner's id, which the book copies onto its trades together with the incoming order's side. Besides the best bid and ask it reports the best prices among all agents' orders but one, the resting quantity within a number of ticks of each best price, and the order imbalance computed from it, and it returns a copy of either side level by level; these queries only read the book. The book is single-threaded: callers hand it one order or cancel at a time. |
| Specification | `spec/` | A TLA+ specification of the order book's calls and their results, checked by TLC on a bounded model; behaviours exported from it are replayed through the book by `engine/crates/core/tests/spec_conformance.rs`. Kani proof harnesses for the book's queues and for matching within a level are in `engine/crates/core/src/book/proofs.rs` ([formal-verification.md](formal-verification.md)). |
| Arrival process | `engine/crates/agents/src/hawkes.rs` | Univariate exponential Hawkes process sampled by Ogata thinning. |
| Fundamental value | `fundamental.rs` | A latent value V in whole ticks, a random walk on a 0.1 s grid with a set variance per second (steps of one tick up to 10 ticks² per second, scaled steps above); its path does not depend on the agents. |
| Noise trader | `noise_trader.rs` | Random size; crosses the spread with a set probability, otherwise places a passive order a random number of ticks behind the best price on its own side, from a truncated power law drawn by a generator of its own. Its crossing orders lean towards the side the order imbalance favours. Each order still resting after an exponential lifetime, drawn from a generator of its own, is cancelled. In the `following` configuration only, its resting orders also move towards the fundamental value and its crossing orders come in runs on one side ([details](stylised-facts.md#the-agent-model-fitted-by-simulated-moments)). |
| Informed trader | `informed_trader.rs` | Observes V with noise and trades towards it when the best price is far enough from its observation, with a limit price it does not pass. |
| Spoofer | `spoofer.rs` | Places a large order 2 ticks behind the best price on one side, then cancels it and trades on the other side. |
| Adaptive spoofer | `adaptive_spoofer.rs` | Tabular Q-learning variant that chooses between placing layers, trading and waiting, rewarded by its mark-to-market P&L; its Q-table can be carried from one run to the next. |
| Trust scorer | `trust_scorer.rs` | Per-agent score from markout, cancel ratio, order lifetime and aggressiveness. |
| Market maker | `market_maker.rs` | Avellaneda-Stoikov quotes of size one, cancelled and replaced together every 0.1 s, around the last trade between two other agents, shifted by the order imbalance; a fixed volatility parameter and a constant risk horizon; post-only quotes; an inventory limit; trust-scaled risk aversion. |
| Execution metrics | `mm_metrics.rs` | Effective spread, realised spread, adverse selection and the P&L attribution of the market maker's fills at a 5 s horizon, and time-weighted inventory, computed by the metrics library below. The runner applies the same horizon markout to every other agent's fills and samples the gap between the mid-price and V. Every 0.1 s the runner also records the book's depth by distance from each best price, the gap to the next price level, the spread, the mid-price and the order-flow imbalance at the best quotes since the previous sample. |
| Book statistics | `stylised.rs` | Mid changes over a sampling step, autocorrelations pooled over runs, excess kurtosis, and least squares of the mid change on order-flow imbalance, used to compare the book with stylised facts ([stylised-facts.md](stylised-facts.md)). |
| Runner | `agents/src/sim.rs`, `agents/src/bin/sentinel-sim.rs` | The one simulation loop: the agent with the earliest next event acts, each fill goes to both owners and to the trust scorer, and rejected orders are counted. `sentinel-sim` runs one seed, the regime sweep or the phase-boundary grid, and writes CSV; `book-shape` prints the book and mid statistics pooled over seeds. |
| Python interface | `engine/crates/ffi`, `analysis/sentinel_analysis/engine.py` | A C interface (shared library) to the order book and the simulation runner, loaded from Python with `ctypes`: book calls, and a run's scalar results, per-agent counts and book-shape series as NumPy arrays and a pandas frame ([python-interface.md](python-interface.md)). |
| Order-entry gateway | `engine/crates/gateway` | Serves the order book over TCP on a loopback address only: a versioned binary protocol of fixed-size messages (new order, cancel, replace; acknowledgement, reject, fill, cancel acknowledgement), logon, per-client sequence numbers in both directions, duplicate and gap detection, heartbeats and timeouts, and replay of missed reports and resend of unconfirmed requests after a reconnect. A single core thread applies every request from one inbound queue, so the book stays single-threaded; the session rules are a state machine without input or output. With a second loopback port it publishes a market-data feed: trades and the total quantity at each changed price level, numbered in sequence, with heartbeats, retransmission from the last 4,096 messages or a snapshot, and one bounded queue and writer thread per subscriber, so a slow subscriber loses messages and recovers instead of holding up the core. With a log directory, the core appends every applied request to a segmented, checksummed write-ahead log and syncs it as its policy says before sending any output of that request, writes snapshots of its state, and at start recovers from the newest valid snapshot and the records after it; file access goes through a storage interface with an in-memory implementation that simulates crashes ([durability.md](durability.md)). A replication library sends the committed log to replicas of the gateway state, each applying it in order on its own thread or behind a loopback TCP port, compares their state hashes at checkpoints, flags a replica that disagrees with a strict majority and rebuilds it from a healthy replica's state and the log after it ([replication.md](replication.md)). A replicated sequencer runs 3 or 5 gateways, each with its own log, elects a leader by a Raft-style protocol, holds every output to a client until a majority has committed the state it shows, and fails over to a new leader when the leader stops ([consensus.md](consensus.md)). Optional pre-trade checks inside the matching core refuse an order that is too large, too far from the reference price, past a client's position or open-notional limit or over its rate, and a kill switch cancels a client's resting orders and refuses its new ones ([risk.md](risk.md)). The gateway binary starts neither yet. Not used by the simulation ([protocol.md](protocol.md)). |
| Byzantine-fault-tolerant ordering | `engine/crates/bft` | Orders batches of client requests among 3f + 1 replicas of the gateway state by a PBFT-style protocol (pre-prepare, prepare and commit; checkpoints every 16 sequence numbers; view change with prepared certificates and a new view every replica recomputes); every message, client request and reply is signed with Ed25519, and checkpoints hash the whole state with SHA-256. A replica that verifies a proof of another's fault (conflicting signed statements, a forged client request, a forged embedded signature, a new view that differs from what its view changes determine, a checkpoint against 2f + 1 others) ignores it from then on and passes the proof on. Clients accept a result from f + 1 matching signed replies. Runs only in a seeded simulation with faulty replicas and a lossy network (`sentinel_bft::sim`, `bft_campaign`, `bft_bench`); no network runner ([bft.md](bft.md)). |
| Execution metrics library | `engine/crates/metrics` | Markout curves at several horizons for maker and taker fills, effective and realised spread, adverse selection, time-weighted inventory, and a P&L attribution (spread capture, adverse selection, revaluation, fees) that sums to the total exactly in integer arithmetic, for linear and inverse contracts. Used by the simulation for every agent's fills and by the backtester for each simulated exchange ([execution-metrics.md](execution-metrics.md)). |
| Backtester | `engine/crates/backtest` | Replays a day of Tardis.dev level-2 and trade files at full depth by the Python pipeline's rules (checked against it row by row), and runs strategies against the replay: one simulated exchange per cancel model and latency fills their orders by a stated queue-position model, with fees for linear or inverse contracts. Their orders do not change the replayed data. `sentinel-backtest` replays a day, runs the example strategy, or measures how trades match book decreases ([backtester.md](backtester.md)). |
| Data pipeline | `analysis/sentinel_analysis/data` | Fetches Binance depth snapshots and trades and writes a Parquet event stream, with one manifest per dataset that records its source endpoint and the SHA-256 of the processed and raw files. |
| Level-2 pipeline | `l2_pipeline.py`, `book.py`, `events.py` in `analysis/sentinel_analysis/data` | Rebuilds the best bid and ask and the aggressive-order events of the licensed Deribit data, with a quality report and a manifest per day ([data-pipeline.md](data-pipeline.md)). |
| Empirical research | `analysis/sentinel_analysis/empirical` | The estimates on the Deribit data ([empirical-microstructure.md](empirical-microstructure.md)) and the parameter estimates and fits of the agent model ([stylised-facts.md](stylised-facts.md)). |
| Calibration | `analysis/sentinel_analysis/hawkes` | Maximum likelihood fit of a univariate exponential Hawkes process with its analytic gradient, in coordinates where the branching ratio stays below one; standard errors from the Hessian; time-rescaling, Kolmogorov-Smirnov and Ljung-Box checks. Timestamps that share a millisecond are spread over it, or kept once. Its output is not read by the Rust engine. |

Every test and the `sentinel-sim` command run the simulation through `sentinel_agents::sim::run`.
