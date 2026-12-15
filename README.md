# SENTINEL

A limit-order-book simulator for studying how a market maker can defend itself against spoofing and toxic order flow.

[![CI](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml/badge.svg)](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

## Problem

A market maker posts prices at which it will buy and sell, and earns the gap between them. It
loses money to traders who know more than it does, and it can be misled by spoofers: traders who
place large orders they intend to cancel, to suggest demand or supply that is not there. A market
maker that reads the depth of the book is exposed to exactly this. SENTINEL asks whether
discounting each resting order by a trust score, computed from what an anonymous order feed
shows, reduces that harm, and what it costs honest traders.

## Approach

SENTINEL is a deterministic, seeded simulation in Rust: a price-time priority matching engine,
trading agents (noise, informed, spoofer, adaptive spoofer) and an Avellaneda-Stoikov market
maker.

- The market maker and the noise trader read the order imbalance near the best prices, so a
  spoofer's large orders behind the best price change their behaviour. The spoofer is an attacker
  whose objective is to move the market maker's quotes and the price; whether it profits is
  outside the threat model ([adversary model](docs/threat-model.md)).
- A trust scorer turns each agent's recent behaviour into a score in [0, 1]. Today the market
  maker uses one market-wide score to scale its risk aversion, `γ_eff = γ · (1 + s · (1 − trust))`;
  `s = 0` is the baseline. Weighting each resting order by an anonymous trust score is planned.
- Every fill is scored with execution metrics in ticks × lots against that baseline: effective
  spread, realised spread and adverse selection at a 5 s horizon
  ([definitions](docs/market-maker.md#execution-metrics)).

Whether the defence helps has not been established; the comparison is planned.

## Architecture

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

The order book is single-threaded and is called in-process, one order or cancel at a time. Each
order carries its owner's id, which the book copies onto its trades. One runner,
`sentinel_agents::sim::run`, drives every test and the `sentinel-sim` command. A C interface
(`sentinel-ffi`) gives Python research code the same book and runner. An order-entry gateway
(`sentinel-gateway`) serves the book over TCP on a loopback address, with a binary protocol,
sessions, sequence numbers and replay after a reconnect, and can publish a sequenced
market-data feed from which subscribers rebuild the book and recover lost messages. With a log
directory it appends every applied request to a checksummed write-ahead log before sending any
report of it, and rebuilds its state after a restart from a snapshot and the log. A
replication library sends that log to replicas of the gateway state, compares their state
hashes at checkpoints, and flags and rebuilds a replica that disagrees with the majority. A
cluster of 3 or 5 gateways, each with its own log, keeps one order of requests through crashes,
partitions and lost messages, and elects a new leader when the leader fails. A separate crate
(`sentinel-bft`) orders requests among 3f + 1 replicas of the gateway state while up to f of them
behave arbitrarily: every message is signed, and a replica whose fault leaves evidence that
anyone can check is excluded; it runs only in a seeded simulation so far. The gateway binary
starts none of these yet. The simulation does not use the gateway yet. A backtester
(`sentinel-backtest`) replays the licensed level-2 data at full depth and fills a strategy's
orders by a stated queue-position model.

- [docs/architecture.md](docs/architecture.md): what each component does today.
- [docs/threat-model.md](docs/threat-model.md): what each agent observes and does, and what the
  defender can see.
- [docs/market-maker.md](docs/market-maker.md): the quoting model and the execution metrics.
- [docs/benchmarks.md](docs/benchmarks.md): latency and throughput of the order book.
- [docs/data-pipeline.md](docs/data-pipeline.md): rebuilding the book and the aggressive-order
  events from level-2 data, and its checks.
- [docs/formal-verification.md](docs/formal-verification.md): the TLA+ specifications of the order
  book, the replicated sequencer and the divergence check, how they are checked against the code,
  and the Kani proofs on the Rust code.
- [docs/python-interface.md](docs/python-interface.md): calling the order book and the simulation
  runner from Python.
- [docs/protocol.md](docs/protocol.md): the order-entry gateway and the market-data feed, their
  message formats, session rules and recovery.
- [docs/durability.md](docs/durability.md): the write-ahead log, its sync policies and what
  survives a crash, snapshots, recovery, and the log's throughput.
- [docs/replication.md](docs/replication.md): replicas that apply the log, divergence checks,
  rebuilding a faulty or restarted replica, and their throughput and recovery time.
- [docs/consensus.md](docs/consensus.md): the replicated sequencer with leader election, its
  fault campaign, failover time and throughput.
- [docs/bft.md](docs/bft.md): ordering that tolerates replicas that lie, the evidence that
  excludes them, its fault campaign and its cost against the crash-tolerant sequencer.
- [docs/backtester.md](docs/backtester.md): replaying level-2 data, the queue-position fill
  model, its checks, and what a replay cannot show.

## Results

Results: planned.

## Engineering

- **Tests.** 278 Rust tests and 215 Python tests pass. The Rust tests are order book unit,
  property-based and differential tests, agent unit tests with hand-computed quotes and fills,
  simulation tests of mechanics and counts, and two fixed-seed fingerprint tests. No test asserts
  that the defence helps. Each regression test was checked by putting the old behaviour back and
  seeing it fail. Runs started from Python give the same fixed-seed fingerprints as the Rust tests.
- **Matching engine.** A differential test runs the order book beside a reference implementation
  that finds every match by a linear scan, on 1,000 random sequences of up to 200 orders and
  cancels and on a seeded run of 20,000 actions. After each action both must return the same
  trades or error and agree on the whole resting book. Each of 16 bugs planted in the book made
  it fail.
- **Formal specification.** The order book is specified in TLA+ (`spec/OrderBook.tla`) and
  model-checked with TLC on a bounded model: no crossed book, conservation of quantity,
  price-time priority, fills at the resting price attributed to both owners, exact cancels.
  Each of 8 bugs planted in the specification is caught by its property, and 400 behaviours
  generated from it replay through the Rust book with the same results. The replicated
  sequencer and the replicas' divergence check are specified too (`spec/Sequencer.tla`,
  `spec/Divergence.tla`): TLC checks every state of small models for one leader per term,
  agreement on committed records, committed records durable on a majority and outputs only after
  commit, and each of 16 planted protocol bugs is reported by TLC and fails a Rust test. The
  check with batched syncs and the liveness checks did not finish on these models; liveness is
  shown only on a smaller one ([details](docs/formal-verification.md)).
- **Bounded proofs.** The Kani model checker proves, for all inputs within stated bounds, that a
  price level's queue stays a well-formed list in arrival order, that freed slots are reused, and
  that matching within a level fills in time priority, conserves quantity and attributes every
  trade to both owners. Each of 4 bugs planted in the code is caught. Level selection and the id
  index, standard library maps, are covered by the tests above instead.
- **Gateway.** Four clients send 400 seeded random orders, cancels and replaces each,
  concurrently, over 127.0.0.1; every report each receives must equal what the order book,
  fed the requests in the order the server applied them, produces. Every message type
  round-trips through the encoder and decoder on 2,000 random cases, and each of 12 bugs planted
  in the codec, the session rules, the replay and the fill reports made a test fail
  ([details](docs/protocol.md)).
- **Market-data feed.** In a seeded test of 20 runs, eight subscribers each read the feed
  through a channel that drops, duplicates and delays messages; of 75,192 messages published,
  the subscribers together detected and closed 6,632 gaps, and after recovery every subscriber's
  book matched the engine's level by level. Over TCP, subscribers whose queue overflows recover the
  same way, and one that never reads holds up neither the order clients nor the other
  subscribers. Each of 14 bugs planted in the sequence checks, the snapshot assembly, the
  retransmission, the level updates and the server's heartbeats made a test fail.
- **Write-ahead log.** A 300-record log cut at each of its 17,084 byte offsets recovers exactly
  the records before the cut, and every one of 8,508 single-bit flips in a log is reported as an
  error naming the file. In 60 seeded crash images per sync policy, the recovered state equals
  that of a gateway fed the recovered requests; under the policy that syncs every batch, no
  acknowledged request was lost. Each of 9 bugs planted in the checks, the sync, the snapshots
  and the order of logging and sending made a test fail ([details](docs/durability.md)).
- **Replication.** In 20 seeded runs each with 1, 3 and 5 replicas, every checkpoint's state hash
  equals that of a single gateway fed the same requests. A replica that applies one request
  wrongly is flagged at the first checkpoint after it and rebuilt, in 20 runs; damaged frames
  (all 17,960 single-bit flips of one frame, and 1 % or 10 % of frames at random) are never
  applied; a crashed replica rejoins by state transfer or by replay. Each of 12 bugs planted in
  the checks and the rebuild made a test fail ([details](docs/replication.md)).
- **Leader failover.** In 200 seeded simulated runs with 3 nodes and 100 with 5 (2,000 requests
  each; leader crashes at four phases of a commit, follower crashes, partitions, 10 % of messages
  lost, 5 % duplicated, reordering), no two nodes committed different records, no term had two
  leaders, no output left a node before its commit, every acknowledged request was applied once,
  and every node ended in the state of one gateway applying the committed log; the same with the
  log synced every 16 records. Each of 6 bugs planted in the election and the commit rule made
  tests and campaign runs fail. On loopback TCP on one laptop, a new leader committed a median of
  222 ms (3 nodes) and 218 ms (5 nodes) after the leader was stopped, in 50 runs each
  ([details](docs/consensus.md)). In 600 further simulated runs with skewed node clocks and
  clients that resend requests the leader already holds, every client history was linearizable
  against a sequential model of the exchange written separately from the matching engine; two
  matching bugs planted in the engine were caught only by that check
  ([details](docs/consensus.md#how-it-is-checked)).
- **Byzantine faults.** In 180 seeded simulated runs with 4 replicas and 90 with 7 (600 signed
  requests each, lost, duplicated and reordered messages, one replica cut off for a while), up to
  f replicas were silent, equivocated, forged client requests or signatures, corrupted their
  state, sent a bad new view, reordered requests or signed conflicting checkpoints. In every run
  no two correct replicas executed different batches, every correct replica's state equalled a
  reference applying the agreed batches, every client result was correct and every request was
  answered; every replica whose fault left evidence was excluded by every correct replica on a
  proof that checks, and no correct replica was excluded. Each of 11 bugs planted in the protocol
  made a test fail ([details](docs/bft.md)).
- **Backtester.** Its replay of the 12 days of Deribit data gives the same best bid and ask,
  segments and aggressive-order events as the Python pipeline, row by row, and so does every one
  of 24 generated days. Each fill rule has a test with fills computed by hand; on 1,000 random
  cases each, fills respect order quantities and are ordered by the cancel model; each of 23
  bugs planted in the replay and the fill rules made a test fail. Its output is byte-identical
  on Windows and Linux ([details](docs/backtester.md)).
- **Determinism.** The 500-seed regime sweep gives byte-identical output on Windows 11 and on
  Linux (WSL2) on the same machine, and with 1, 7 or 12 threads.
- **Benchmarks.** On one laptop under Linux (WSL2), the median single insert, cross or cancel took
  56 to 72 ns and the 99th percentile 94 to 243 ns; a seeded mix of 100,000 orders and cancels ran
  at 16.2 to 16.5 million operations per second. Inserting and cancelling resting orders made no
  heap allocation in a counted run ([details](docs/benchmarks.md)).
- **CI.** On each push and pull request: `rustfmt`, `clippy` with warnings as errors (denying
  `unwrap`, `expect` and `panic!` outside tests), the Rust and Python tests, one pass of each
  benchmark, and `scripts/check-docs.sh`, which rejects unsupported performance or result wording
  and internal labels.

## Quick start

Requirements: a stable Rust toolchain (checked with 1.98.1) and Python 3.10 or later (checked with
3.12 and 3.14).

```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --workspace
cargo test --workspace
cargo run --release -p sentinel-agents --bin sentinel-sim -- run --seed 42 --steps 5000
```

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
without it. One Python test requests public market data
from Binance and falls back to synthetic data if the request fails.

## Research status and roadmap

SENTINEL is in development. There is no paper, and no venue has been chosen.

The research question: in a simulated limit order book whose market maker reads displayed depth,
does discounting each resting order by a trust score computed from an anonymous order-level feed
(order ids, no owner ids) reduce the adverse selection that layering causes, and what does it
cost honest liquidity providers, compared with ignoring depth, reading depth unweighted, and
widening the spread by a market-wide trust score? A score computed from owner ids will be
reported beside it as an upper bound, not as the result. The hypotheses, tests, sample size and
pass criteria will be written down before the confirmatory runs, and a tie with or a loss to
ignoring depth will be reported in the same way as a win.

Planned:

1. A more credible simulator: a deeper book checked against the regularities of real order
   books.
2. Empirical market microstructure on licensed market data, and calibration of the simulator to
   it. The pipeline that rebuilds the book is in place, and so are the first estimates
   (order-flow imbalance, price impact, fill intensity, intraday pattern, the micro-price
   against other short-horizon forecasts of the mid, volatility under microstructure noise, the
   clustering of order arrivals, the impact of an order and its decay, and an out-of-sample
   benchmark of mid-price predictors):
   [docs/empirical-microstructure.md](docs/empirical-microstructure.md).
3. The exchange as a fault-tolerant service. The order-entry gateway, the market-data feed,
   the write-ahead log and replicas with divergence checks are in place
   ([docs/protocol.md](docs/protocol.md), [docs/durability.md](docs/durability.md),
   [docs/replication.md](docs/replication.md)), and a replicated sequencer with leader failover
   ([docs/consensus.md](docs/consensus.md)), both specified in TLA+
   ([docs/formal-verification.md](docs/formal-verification.md)). Byzantine-fault-tolerant
   ordering runs in a seeded simulation, without a TLA+ specification ([docs/bft.md](docs/bft.md)).
   The sequencer cluster runs in a deterministic simulation whose client histories are checked
   for linearizability; bringing the market-data feed and the replicas into it, and running the
   Byzantine-fault-tolerant ordering over a network, are planned.
4. Market-making and execution research. The backtester it needs is in place: it replays the
   level-2 data and fills orders by a stated queue-position model
   ([docs/backtester.md](docs/backtester.md)); the research itself is planned.
5. The trust defence: a pilot, the pre-registered confirmatory experiment, and robustness against
   an adaptive spoofer.

## Limitations

- The spoofer harms the market maker but does not profit. In four standard runs (seeds 42, 100,
  101 and 102) it raised the market maker's adverse selection at 5 s by 568.5 ticks × lots in
  total, against 351.0 without its layer and 355.5 when the market maker ignores the imbalance;
  in 20 further runs, by 5,046.5 (higher in 19 of the 20), against 1,804.5 and 763.0. Its own
  horizon markout was −0.44 ticks per lot.
- The reactions to the imbalance (θ = 0.5, ψ = 2 ticks) and the regime parameters (γ = 0.1;
  κ = 1.0, 1.0 and 0.05) are stated assumptions, not estimates.
- With only the adaptive spoofer as counterparty, the spoofer's trades run one way and the market
  maker reaches its inventory limit in each of four runs, then quotes one side only. The mid-price
  was on average 5.2 to 10.6 ticks from V in those runs, and in 6 of 20 further runs it was more
  than 10 ticks further from V than V was from its start; with the noise and informed traders
  present, 1.6 to 2.0 ticks. A higher risk aversion (γ = 0.5, 1 or 2) did not keep the market
  maker off its limit in any of 24 runs and moved the mid-price further from V.
- The fundamental value V is a driftless random walk without jumps, and only the informed trader
  sees it.
- The book is thin. The noise trader's passive orders rest up to 20 ticks behind the best price,
  and each is cancelled after a lifetime with a mean of 5 s, a value chosen so that its cancelled
  orders' lifetimes overlap the spoofer's layers, not an estimate. Without the spoofer the mean
  depth is largest at the best price, not a few ticks behind it as in the empirical studies; the
  next price level is 3.1 to 3.3 ticks from the best on average. The mid-price's realised
  variance was 6.2 to 11.3 ticks² per second, against 1 for V, with changes of up to 21.5 ticks
  between samples 0.1 s apart, and order-flow imbalance explains 12 to 15 % of the variance of
  1 s mid changes. Details and sources: [docs/stylised-facts.md](docs/stylised-facts.md).
- On Deribit BTC-PERPETUAL data, the fill-intensity model λ(δ) = A·e^(−κδ) behind the market
  maker's quotes is rejected (most market orders stop at the touch, the rest have a heavy tail),
  and the mid's variance rate is about 131 ticks² per second (realised kernel, 95 % interval 115
  to 150; 49 to 249 by UTC hour) against the market maker's σ² = 1. Its high-frequency returns are
  positively autocorrelated, so the usual model of an efficient price plus independent noise does
  not describe it ([details](docs/empirical-microstructure.md)).
- No hypothesis, test, sample size or multiple-comparison correction has been fixed; the sweep
  commands write per-seed outputs only.
- The engine's arrival parameters are set by hand. On the 12 days of Deribit data, a two-type
  Hawkes model of aggressive orders with a rate per day and hour finds that about 85 % of orders
  follow from earlier orders, almost all of the same side (branching ratio 0.853, 95 % interval
  0.831 to 0.861 on the training days, 0.852 on the test days), on time scales from 10 ms to
  100 s. The ratio depends on how the baseline is modelled (0.888 and 0.895 with coarser ones),
  the per-hour baseline underestimates it in simulation, and its one-day intervals covered the
  truth in only 60 of 100 simulations
  ([details](docs/empirical-microstructure.md#clustering-of-aggressive-orders-a-multivariate-hawkes-model)).
  The univariate calibration recovers known parameters from simulated data, but its fit to 5,000
  Binance trades over 24 minutes was rejected by its goodness-of-fit tests. Exchange data is not
  included in the repository.
- A queue-reactive model of the touch (rates of insertions, cancellations and market orders that
  depend on the sizes of the two best queues), fitted to six days of Deribit data, fails on the
  six held-out days: it gives about a third of the mid's variance (23 against 65 ticks² per
  second at 1 s) and of its response to an aggressive order, and a quarter of the variance that
  order-flow imbalance explains. A second model with joint moves of both quotes and a memory of
  the last move describes the training days but also fails on the held-out days (two of five
  criteria), which have less than half the variance of the training days
  ([details](docs/empirical-microstructure.md#a-queue-reactive-model-of-the-touch)).
- A configuration of the agent model with its arrival rates, order sizes, placement, lifetimes
  and imbalance reactions estimated from six days of Deribit data matches the data's total depth
  and the mid's variance within its tolerance but fails two of eight checks on the six held-out
  days (the distance to the next price level and the response to order-flow imbalance), and the
  spread is wider than one tick in 74 % of samples (2.4 % in the data)
  ([details](docs/stylised-facts.md#a-configuration-with-parameters-estimated-from-data)).
  A joint fit of six of its parameters to ten statistics of the data, by simulated moments, was
  made before a defect that capped the fundamental value's variance was fixed, and is planned to
  be repeated: that model is rejected (J = 5,065 on 4 degrees of freedom), the best fit matches
  the book's depth but gives the mid a twentieth of the data's variance, and order-flow imbalance
  explains none of its changes
  ([details](docs/stylised-facts.md#the-agent-model-fitted-by-simulated-moments)).
- The level-2 replay disagrees with every one of the 147 mid-day snapshots in the 12 days of
  Deribit data: each follows a receive gap of at least 0.39 s in which nothing was received, so the
  book is trusted only between snapshots, and no sequence numbers exist to detect a lost
  message otherwise ([docs/data-pipeline.md](docs/data-pipeline.md)). The Python pipeline stores
  only the best bid and ask; the backtester replays the full depth.
- The backtester estimates where an order would stand in a queue from level-2 data, which has
  no order ids, by one of three stated cancel models; its orders do not move the replayed market,
  and its inventory limit can be passed by orders already in flight
  ([details](docs/backtester.md#what-a-replay-cannot-show)).
- Latency and throughput were measured on one laptop only, in-process. An order that trades
  allocates the vector of trades the book returns. On Windows an insert into a freshly built
  book of 20,000 orders takes 0.46 to 0.50 µs, about 2.5 times as long as with the book's
  previous design, while inserts on a warm book are faster; the cause has not been found.
- The gateway has no authentication, and its sessions, their reports and the used client order
  ids grow without a bound, in memory and in its snapshots. Without a log directory a restart
  loses them; with one, the log grows without bound (a single gateway does not compact it), and
  a commit synced on every batch took a median of 0.9 to 2.4 ms on one laptop. Its latency has
  not been measured.
- The market-data feed has no authentication, sends one level message per level per request
  rather than every change, and does not resend trades lost in a gap that a snapshot closes. A
  subscriber whose queue stays full under sustained load stays in recovery until the load drops.
- The Byzantine-fault-tolerant ordering runs only inside a seeded simulation on one thread, with
  replicas in memory, fixed members and keys derived from the run's seed. Faults that leave no
  evidence (silence, delay, a consistent reordering) are tolerated but not excluded. In the
  simulation it sent about 6 to 10 times as many messages between replicas per request as the
  crash-tolerant sequencer and needed about 190 to 360 times its processor time, mostly
  signature checks ([details](docs/bft.md#measurements)).
- The replication library runs behind a single sequencer, which is a single point of failure;
  the replicated sequencer removes it but tolerates only nodes that stop, not nodes that lie,
  has fixed members, its leader may not compact its log under a steady stream of requests, and
  a disk sync longer than the election timeout can start an election with no fault. Replicas are
  compared only every K records, a strict majority decides (three replicas tolerate one fault,
  and two equal faults outvote a correct replica), the replication port has no authentication,
  and a faulty replica is detected but not proven faulty to a third party. Checkpoints hash the
  whole state, which grows with the log, so throughput falls as they are taken more often
  (16,663 records per second with one replica on its own thread and a checkpoint every 1,000
  records, 438,910 with one every 100,000, on one laptop).

## License

Apache-2.0. See [LICENSE](LICENSE).
