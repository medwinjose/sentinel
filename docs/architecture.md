# Architecture

What each component of SENTINEL does today and how the parts fit together. The
[README](../README.md#architecture) has an overview diagram; each part has a page of its own, linked
below. How to run the programs is in [operations.md](operations.md).

## The parts

```mermaid
graph TD
    core["core: order book"]
    metrics["metrics: markouts, P&L attribution"]
    gateway["gateway: protocol, sessions, log, feed, replicas, replicated sequencer"] --> core
    agents["agents: traders, market maker, trust scores, simulation"] --> core
    agents --> metrics
    netsim["netsim: agents as network clients"] --> agents
    netsim --> gateway
    bft["bft: ordering that tolerates lying replicas"] --> gateway
    jobs["jobs: experiment scheduler"] --> gateway
    cluster["cluster: everything as processes"] --> netsim
    cluster --> bft
    backtest["backtest: replay of level-2 data"] --> agents
    backtest --> metrics
    ffi["ffi: C interface"] --> agents
    python["analysis (Python)"] -.->|"loads"| ffi
    python -.->|"runs"| backtest
    python -.->|"runs"| jobs
    python -.->|"runs"| agents
```

An arrow means "uses"; the boxes are the crates under `engine/crates` and the Python package. The
order book depends on nothing outside the standard library, and neither do the gateway and the
metrics. Outside libraries are used in three places: `rand` for the simulation, `ed25519-dalek`, `sha2`
and `getrandom` for the Byzantine-fault-tolerant ordering, and `sha2` for the scheduler's file names.

**One idea holds the exchange together:** the matching core is a function of the requests applied so
far, without clock, thread or random number. The write-ahead log, the replicas, both ordering
protocols and the check of client histories all rest on it. Code that decides (sessions, consensus,
replication, the feed, the scheduler) is kept apart from code that touches sockets, files and time, so
that the same code runs as a process and inside a seeded simulation.

## An order's way through the replicated exchange

```mermaid
sequenceDiagram
    participant C as Client
    participant L as Leader
    participant F as Followers
    participant O as Observer: feed, replicas
    C->>L: numbered request
    L->>L: apply to the book, hold the reports
    par
        L->>L: write and sync the log
    and
        L->>F: record
        F->>F: write and sync the log
        F->>L: record is on disk
    end
    Note over L: on disk at a majority: committed
    L->>C: numbered reports
    L->>O: committed record, on request
    O->>O: publish market data, compare replicas
```

A single gateway does the same without the followers: it applies the request, logs it, then answers.
In the ordering that tolerates lying replicas the client signs its request, sends it to every replica
and accepts an answer that f + 1 of them signed ([bft.md](bft.md)).

## Components: the exchange

| Component | Location | What it does today |
|---|---|---|
| Order book | `engine/crates/core` | Price-time priority matching of limit orders on integer tick prices, with partial fills and cancel by id. Each resting order is stored once, in a slab, and linked into a queue for its price level; each side's levels are a `BTreeMap`, and an id index gives an order's slot, so a cancel takes constant time apart from removing an emptied level. It rejects an order whose price is below one tick, whose quantity is zero or above 2^32 − 1 lots, or whose id belongs to a resting order. Each order carries its owner's id, which the book copies onto its trades together with the incoming order's side. Besides the best bid and ask it reports the best prices among all agents' orders but one, the resting quantity within a number of ticks of each best price, and the order imbalance computed from it, and it returns a copy of either side level by level; these queries only read the book. The book is single-threaded: callers hand it one order or cancel at a time. |
| Specifications | `spec/` | TLA+ specifications of the order book's calls, of the replicated sequencer, of the ordering that tolerates lying replicas and of the replicas' comparison, checked by TLC on small models; behaviours exported from the first are replayed through the book by `engine/crates/core/tests/spec_conformance.rs`. Kani proof harnesses for the book's queues and for matching within a level are in `engine/crates/core/src/book/proofs.rs` ([formal-verification.md](formal-verification.md)). |
| Gateway | `engine/crates/gateway` | The exchange as a networked service, taken apart below. |
| Byzantine-fault-tolerant ordering | `engine/crates/bft` | Orders batches of client requests among 3f + 1 replicas of the gateway state by a PBFT-style protocol (pre-prepare, prepare and commit; checkpoints every 16 sequence numbers; view change with prepared certificates and a new view every replica recomputes); every message, client request and reply is signed with Ed25519, and checkpoints hash the whole state with SHA-256. A replica that verifies a proof of another's fault (conflicting signed statements, a forged client request, a forged embedded signature, a new view that differs from what its view changes determine, a checkpoint against 2f + 1 others) ignores it from then on and passes the proof on. Clients accept a result from f + 1 matching signed replies. What a replica signs is on its disk first, so one that restarts does not contradict itself. Runs as processes over loopback TCP (`sentinel_bft::net`, `sentinel-cluster byzantine`) and in a seeded simulation with faulty and restarted replicas and a lossy network (`sentinel_bft::sim`, `bft_campaign`, `bft_restarts`) ([bft.md](bft.md)). |
| Whole exchange, one command | `engine/crates/cluster` | Starts three sequencer nodes, three replicas, an observer (feed and divergence checks from the committed log) and the agents as processes on loopback ports, kills two nodes and gives one replica a wrong record, and checks the outcome against a run without a network and against the nodes' logs ([cluster.md](cluster.md)). |
| Experiment scheduler | `engine/crates/jobs`, `analysis/sentinel_analysis/scheduler.py` | Runs experiments from a job table kept by the replicated sequencer: workers hold leases, a lost worker's jobs go to another, and a share of the jobs can be given to two workers to find one that returns wrong results ([scheduler.md](scheduler.md)). |

**The gateway crate:**

| Component | Location in `engine/crates/gateway/src` | What it does today |
|---|---|---|
| Protocol and sessions | `protocol.rs`, `gateway.rs` | A versioned binary protocol of fixed-size messages; logon, sequence numbers in both directions, duplicate and gap detection, heartbeats, replay of missed reports and their confirmation. A state machine without input or output ([protocol.md](protocol.md)). |
| Matching core | `exchange.rs`, `risk.rs` | The order book with each client's order ids and the reports each request causes. Optional checks refuse an order that is too large, too far from the reference price, or past a client's limits, and a kill switch cancels a client's orders and refuses new ones ([risk.md](risk.md)). |
| Server | `server.rs`, `intake.rs`, `outbox.rs` | TCP on loopback addresses only. One core thread applies every request from one queue; each connection has a limited amount waiting for it, and a writer thread per client sends the reports, so a client that floods or does not read holds up only itself ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)). |
| Market-data feed | `feed.rs`, `feed_server.rs` | Trades and the total quantity at each changed price level on a port of their own, numbered in sequence, with heartbeats, retransmission from the last 4,096 messages or a snapshot. A slow subscriber loses messages and recovers instead of holding up the core ([protocol.md](protocol.md#market-data-feed)). |
| Durability | `wal.rs`, `snapshot.rs`, `storage.rs` | With a log directory, every applied request is in a segmented, checksummed log before any of its reports is sent. Snapshots bound the log; at start the state is rebuilt from the newest valid snapshot and the records after it. File access goes through an interface whose in-memory form simulates crashes ([durability.md](durability.md)). |
| Metrics | `telemetry.rs`, `instruments.rs` | Counts and latency histograms in the Prometheus text format on a third port, off by default ([observability.md](observability.md)). |
| Replicas | `replication.rs`, `replica_net.rs` | Copies of the gateway state that apply the committed log and compare state hashes at checkpoints. One that disagrees with a strict majority is flagged and rebuilt ([replication.md](replication.md)). |
| Replicated sequencer | `consensus.rs`, `consensus_net.rs`, `follow.rs` | Three or five gateways, each with its own log, that elect a leader by a Raft-style protocol, hold every output until a majority has the record it rests on, and fail over when the leader stops. Log writes, syncs and snapshots run on threads of their own ([consensus.md](consensus.md)). |
| Any state machine | `machine.rs` | What the sessions, the log and the sequencer need of the machine they run. The exchange is one, the scheduler's job table the other. |
| Following the log | `tail.rs` | A node can serve its committed log to programs outside the cluster, which make the feed and drive the replicas from it ([cluster.md](cluster.md)). |
| Checks | `consensus_sim.rs`, `consensus_observers.rs`, `linearizability.rs` | A seeded simulation of a whole cluster with crashes, partitions and slow disks, and a model of the exchange, written apart from the book, against which every client's history is checked ([consensus.md](consensus.md#how-it-is-checked)). |

The program `sentinel-gateway` starts one gateway, with log, feed and metrics if asked. It starts
neither replicas nor a cluster; `sentinel-cluster` does.

## The simulation

```mermaid
graph TD
    subgraph Engine["engine/crates/agents, run by sentinel-sim and the tests"]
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

The agents' behaviour is described in [threat-model.md](threat-model.md) and the market maker in
[market-maker.md](market-maker.md). The diagram shows the standard configuration; the depth weights,
the market maker that learns from its trades, the second market maker and the informed resting orders
are off in it.

## Components: the simulation

Files are in `engine/crates/agents/src`.

| Component | Location | What it does today |
|---|---|---|
| Arrival process | `hawkes.rs` | Univariate exponential Hawkes process sampled by Ogata thinning. |
| Fundamental value | `fundamental.rs` | A latent value V in whole ticks, a random walk on a 0.1 s grid with a set variance per second (steps of one tick up to 10 ticks² per second, scaled steps above); its path does not depend on the agents. |
| Noise trader | `noise_trader.rs` | Random size; crosses the spread with a set probability, otherwise places a passive order a random number of ticks behind the best price on its own side, from a truncated power law drawn by a generator of its own. Its crossing orders lean towards the side the order imbalance favours. Each order still resting after an exponential lifetime, drawn from a generator of its own, is cancelled. In the `following` configuration only, its resting orders also move towards the fundamental value and its crossing orders come in runs on one side ([details](stylised-facts.md#the-agent-model-fitted-by-simulated-moments)). Off by default: a stream of further resting orders from people who observe the fundamental value with an error, which makes displayed depth informative ([details](informative-depth.md)). |
| Informed trader | `informed_trader.rs` | Observes V with noise and trades towards it when the best price is far enough from its observation, with a limit price it does not pass. |
| Spoofer | `spoofer.rs` | Places a large order 2 ticks behind the best price on one side, then cancels it and trades on the other side. |
| Adaptive spoofer | `adaptive_spoofer.rs` | Tabular Q-learning variant that chooses between placing layers, trading and waiting, rewarded by its mark-to-market P&L, by how far it moves the market maker's quotes, or by what the market maker's fills lose; its Q-table can be carried from one run to the next. |
| Market maker | `market_maker.rs` | Avellaneda-Stoikov quotes of size one, cancelled and replaced together every 0.1 s, around the last trade between two other agents, shifted by the order imbalance; a fixed volatility parameter and a constant risk horizon; post-only quotes; an inventory limit; trust-scaled risk aversion. |
| Learning from trades | `costly_evidence.rs` | Optional: the market maker sets its distance by its own judged losses and by the trades it saw, and leans on depth only as far as depth foretold the price ([learning-from-trades.md](learning-from-trades.md)). |
| Trust scorer | `trust_scorer.rs` | Per-agent score from markout, cancel ratio, order lifetime and aggressiveness. |
| Depth trust | `depth_trust.rs`, `bin/depth-trust.rs` | Optional weight of each resting order from an anonymous order feed, with an owner-id score beside it as an upper bound ([depth-trust.md](depth-trust.md)); the binary runs every way of reading depth on the same seeds. |
| Depth signal | `depth_signal.rs` | Optional record of the order imbalance at every whole second and of the mid-price's next move ([informative-depth.md](informative-depth.md)). |
| Execution metrics | `mm_metrics.rs` | Effective spread, realised spread, adverse selection and the P&L attribution of the market maker's fills at a 5 s horizon, and time-weighted inventory, computed by the metrics library below. The runner applies the same horizon markout to every other agent's fills and samples the gap between the mid-price and V. Every 0.1 s the runner also records the book's depth by distance from each best price, the gap to the next price level, the spread, the mid-price and the order-flow imbalance at the best quotes since the previous sample. |
| Book statistics | `stylised.rs` | Mid changes over a sampling step, autocorrelations pooled over runs, excess kurtosis, and least squares of the mid change on order-flow imbalance, used to compare the book with stylised facts ([stylised-facts.md](stylised-facts.md)). |
| Runner | `sim.rs`, `venue.rs`, `bin/sentinel-sim.rs` | The one simulation loop: the agent with the earliest next event acts on its view of the book, each fill goes to both owners and to the trust scorer, and rejected orders are counted. It reaches the exchange through one interface (`Venue`): the in-process book, or the agents as network clients ([network-clients.md](network-clients.md)). `sentinel-sim` runs one seed, the regime sweep or the phase-boundary grid, and writes CSV; `book-shape` prints the book and mid statistics pooled over seeds. |
| Agents as network clients | `engine/crates/netsim` | Puts one gateway and a feed publisher behind the runner's interface: each agent and the seed book logs on as a client, sends its actions as protocol bytes, decodes its reports, rebuilds the book from its own feed subscription and decides on a book built only from what it received; every message takes a stated per-agent latency on a simulated clock, and with every latency 0 a run equals the in-process run. `netsim_latency` measures what latency changes for the market maker ([network-clients.md](network-clients.md)); `latency_study` adds the replicated exchange's measured delays ([exchange-latency.md](exchange-latency.md)). |
| Real orders | `order_log.rs`, `bin/order-log.rs` | Rebuilds the book of a real exchange from its published orders and applies the depth weights to it ([order-level.md](order-level.md)). |

## Components: research on data

| Component | Location | What it does today |
|---|---|---|
| Data pipeline | `analysis/sentinel_analysis/data` | Checks raw files against their hashes, rebuilds the best quotes and the aggressive orders from level-2 data, and writes them with a quality report per day; reads the quote and trade files of three more venues ([data-pipeline.md](data-pipeline.md)). |
| Backtester | `engine/crates/backtest` | Replays a day of level-2 data at full depth and fills a strategy's orders by a stated model of their place in the queue ([backtester.md](backtester.md)). |
| Execution metrics library | `engine/crates/metrics` | Markout curves at several horizons for maker and taker fills, effective and realised spread, adverse selection, time-weighted inventory, and a P&L attribution (spread capture, adverse selection, revaluation, fees) that sums to the total exactly in integer arithmetic, for linear and inverse contracts. Used by the simulation for every agent's fills and by the backtester for each simulated exchange ([execution-metrics.md](execution-metrics.md)). |
| Estimates and model tests | `analysis/sentinel_analysis/empirical`, `analysis/sentinel_analysis/hawkes` | Order flow, impact, volatility, prediction, price discovery and the fits of the simulator, each with its check on simulated data ([quant.md](quant.md)). The Rust engine reads one of them, the estimated configuration of the simulator; its standard parameters are set by hand. |
| Experiments | `analysis/sentinel_analysis` | The planned experiments on the defence and their statistics; the comparisons of quoting and execution rules ([confirmatory.md](confirmatory.md), [robustness.md](robustness.md), [quoting-strategies.md](quoting-strategies.md)). |
| Python interface | `engine/crates/ffi`, `analysis/sentinel_analysis/engine.py` | A C interface (shared library) to the order book and the simulation runner, loaded from Python with `ctypes`: book calls, and a run's scalar results, per-agent counts and book-shape series as NumPy arrays and a pandas frame ([python-interface.md](python-interface.md)). |
