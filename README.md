# SENTINEL

A limit-order-book simulator for studying how a market maker can defend itself against spoofing and toxic order flow.

[![CI](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml/badge.svg)](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

## Problem

A market maker posts prices at which it will buy and sell, and earns the gap between them. It
loses money when the traders who take those prices know more about where the price is going than
it does, and it can be misled by spoofers, who place large orders they intend to cancel in order
to suggest demand or supply that is not there. The question SENTINEL is built to study is this:
if a market maker scores the order flow it sees for signs of manipulation, and quotes more
cautiously when that score is low, does it lose less to harmful flow than one that does not, and
what does that caution cost when the flow is harmless?

## Approach

SENTINEL is a simulation: a matching engine, a set of trading agents with seeded random number
generators, and a market maker whose quoting depends on a trust score.

- The market maker follows the Avellaneda-Stoikov model, which sets a reservation price and a
  spread from inventory, volatility and a risk-aversion parameter γ.
- A trust scorer turns each agent's recent behaviour into a score in [0, 1].
- Risk aversion is scaled as `γ_eff = γ · (1 + s · (1 − trust))`. With `s = 0` the market maker
  ignores the score, which is the baseline.

The mechanism is implemented. Whether it helps has not been established: the simulator cannot yet
pose the question properly (see [Limitations](#limitations)), and the comparison is planned.

## Architecture

```mermaid
graph TD
    subgraph Offline["analysis/ (Python, offline)"]
        A["Binance public REST: depth and trades"] --> P["Preprocess to Parquet"]
        P --> C["Hawkes maximum likelihood and goodness of fit"]
    end

    subgraph Engine["engine/ (Rust, run by sentinel-sim and the tests)"]
        H["Hawkes arrivals, hand-set parameters"] --> N["Noise trader"]
        H --> I["Informed trader"]
        H --> S["Spoofer"]
        N --> B["Order book"]
        I --> B
        S --> B
        M["Avellaneda-Stoikov market maker"] --> B
        B -->|"touch prices"| M
        N -.->|"orders, cancels, fills"| T["Trust scorer"]
        I -.-> T
        S -.-> T
        T -->|"mean trust of the scored agents"| M
    end
```

| Component | Location | What it does today |
|---|---|---|
| Order book | `engine/crates/core` | Price-time priority matching of limit orders on integer tick prices, with partial fills and cancel by id. Price levels are a `BTreeMap` of queues. Each order carries its owner's id, which the book copies onto its trades together with the incoming order's side. An inbound single-producer, single-consumer ring buffer (`rtrb`) can queue messages; the book holds both ends, so it is used from one thread. |
| Arrival process | `engine/crates/agents/src/hawkes.rs` | Univariate exponential Hawkes process sampled by Ogata thinning. |
| Noise trader | `noise_trader.rs` | Random side and size; crosses the spread with a set probability, otherwise joins the best price on its own side. |
| Informed trader | `informed_trader.rs` | Trades in the direction of a pre-drawn mean-reverting random signal when the signal is large enough; one signal value per arrival, as many as the run has steps. |
| Spoofer | `spoofer.rs` | Places large orders behind the best price and cancels them after a random delay. |
| Adaptive spoofer | `adaptive_spoofer.rs` | Tabular Q-learning variant; its Q-table can be carried from one run to the next. |
| Trust scorer | `trust_scorer.rs` | Per-agent score from markout, cancel ratio, order lifetime and aggressiveness. |
| Market maker | `market_maker.rs` | Avellaneda-Stoikov quotes of size one, cancelled and replaced together every 0.1 s; exponentially weighted variance estimate; trust-scaled risk aversion. |
| Runner | `agents/src/sim.rs`, `agents/src/bin/sentinel-sim.rs` | The one simulation loop: the agent with the earliest next event acts, each fill goes to both owners and to the trust scorer, and rejected orders are counted. `sentinel-sim` runs one seed, the regime sweep or the phase-boundary grid, and writes CSV. |
| Data pipeline | `analysis/sentinel_analysis/data` | Fetches Binance depth snapshots and trades and writes a Parquet event stream with a manifest. |
| Calibration | `analysis/sentinel_analysis/hawkes` | Univariate exponential Hawkes fit (L-BFGS-B, several starting points), time-rescaling, Kolmogorov-Smirnov and Ljung-Box checks. Its output is not read by the Rust engine. |
| Monitoring | `monitoring/`, `agents/src/metrics.rs` | A Prometheus exporter (`metrics` feature) and a Prometheus and Grafana compose file. No program starts the exporter. |

Every test and the `sentinel-sim` command run the simulation through `sentinel_agents::sim::run`.

### Adversary model

This describes what the adversaries do in the code and what the defender can see. It is a
description of the simulator, not of real markets.

**What the agents observe.** The order book exposes the best bid, the best ask and the spread.
There is no query for depth or order imbalance. Every agent, the market maker included, prices
from the best prices alone.

**Spoofer.** On each arrival it places an order of random size a fixed number of ticks behind the
best price on a random side. With a set probability it instead prices at the opposite best price,
so some of its orders trade. Each order is cancelled after a uniformly distributed delay. It has
no objective: it is a fixed pattern of large, short-lived, mostly cancelled orders that exercises
the trust scorer.

**Adaptive spoofer.** An ε-greedy tabular Q-learner over 9 states (its own trust score in three
bands and the spread in three bands) and 5 actions: place a bid or an ask behind the best price,
cancel its oldest order, place a 10-lot order at a best price, or wait. The reward for an action,
credited at its next arrival, is the quantity of its orders filled in between, resting or incoming,
plus 100 times the change in its own trust score. It is run against the market maker alone, on a
book seeded with two resting orders.

**Informed trader.** Trades in the direction of a signal drawn before the run.

**Defender.** The trust scorer keeps rolling windows of 100 events per agent and is told the true
owner of each order it records, so it has more information than a market maker watching an
anonymous book. It receives the fills of resting and of incoming orders, and only cancels that
succeed. Its four components carry equal weight:

- markout: the mean price move in the agent's favour five simulation steps after its fills,
  mapped through a sigmoid, so that favourable moves for the agent lower its trust;
- cancel ratio: cancellations divided by placements, each counted in its own window;
- order lifetime: mean time from placement to cancel or fill, mapped as `1 − exp(−t / 1 s)`;
- aggressiveness: the share of orders that cross the spread.

The market maker receives one number, the mean score of the agents being scored (three in the
standard configuration), not a score for each counterparty.

## Results

Results: planned.

## Engineering

- **Tests.** 48 Rust tests pass: 10 order book unit tests, 3 property-based tests (1,000 cases
  each: quantity conservation checked against the book's own resting orders, non-negative
  balances, price-time priority), 20 agent unit tests, 13 simulation tests and 2 fixed-seed
  fingerprint tests. The simulation tests check mechanics and counts (fill attribution, which
  parameters reach the market maker, rejected orders, the trust score reaching γ) and never
  whether the trust modifier helps. Each regression test was checked by putting the old behaviour
  back into the code and confirming that the test fails. 19 Python tests cover the data
  pipeline, kernels, likelihood, calibration and goodness-of-fit code.
- **Determinism.** Each agent draws from its own generator, derived from the run's seed. The
  500-seed regime sweep (`sentinel-sim sweep`, release build) gives byte-identical output on
  Windows 11 and on Linux (WSL2) on the same machine, and with 1 or 7 threads. Two fixed-seed runs
  are checked against recorded counts, P&L and final prices by a test. Other hardware has not been compared.
- **Continuous integration.** On each push and pull request to `master`, on Linux: `rustfmt`,
  `clippy` with warnings as errors, Rust tests with and without the `metrics` feature, Python
  tests, and a documentation check.
- **Documentation check.** `scripts/check_docs.py` fails the build if tracked files contain
  performance or result wording that no recorded measurement supports, or leftover working-note
  wording.
- **Benchmarks.** Criterion benchmarks and a latency harness are in `engine/crates/core`. No
  latency or throughput figure is reported.

## Quick start

Requirements: a stable Rust toolchain (checked with 1.98.1) and Python 3.10 or later (checked with
3.12 and 3.14).

```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --workspace
cargo test --workspace
```

To run the simulation (output is simulated, in ticks):

```bash
cargo run --release -p sentinel-agents --bin sentinel-sim -- run --seed 42 --steps 5000
cargo run --release -p sentinel-agents --bin sentinel-sim -- sweep --out sweep.csv
```

`sweep` runs three parameter regimes for 500 seeds each, once with the trust modifier off and once
at `s = 10`, and writes one row per seed. It computes no test statistic. `phase-boundary` does the
same over a 30-cell grid of spoofer and noise-trader intensities.

Then the Python package and the documentation check. On Linux or macOS, from `sentinel/engine`
(Debian and Ubuntu need the `python3-venv` package):

```bash
cd ../analysis
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -e ".[dev]"
python -m pytest
cd ..
python scripts/check_docs.py
```

On Windows (PowerShell), from `sentinel\engine`:

```powershell
cd ..\analysis
python -m venv .venv
.venv\Scripts\python.exe -m pip install -e ".[dev]"
.venv\Scripts\python.exe -m pytest
cd ..
python scripts\check_docs.py
```

One Python test requests public market data from Binance and falls back to synthetic data if the
request fails.

## Research status and roadmap

SENTINEL is in development. The research question, evaluation protocol and target venue are not
yet fixed, and there is no paper.

Planned, in order:

1. Engine cleanup: error handling, and a decision on the inbound queue and the metrics exporter.
2. Market maker inputs in consistent units, and a metric with stated units and baseline: markout a
   fixed horizon after each fill, realised spread, profit and loss, and inventory risk.
3. An informed trader whose signal is related to the future price.
4. A view of book depth for the agents, and a spoofer that profits from the reaction it causes.
5. A calibration that recovers known parameters on synthetic data, and a statement of what the
   market data sample can support.
6. A written hypothesis, test, sample size and pass criterion, then the experiments.

## Limitations

Simulation:

- No agent reads book depth, so an order resting behind the best price changes nobody's
  behaviour. The spoofer affects the market maker only when its order becomes, or is priced at,
  a best price. The simulator therefore cannot yet show harm from spoofing.
- The adaptive spoofer is not rewarded for moving the price.
- The informed trader's signal is unrelated to the price.
- The market maker's inputs mix units: its variance estimate is the variance of the mid-price
  change per event, in ticks squared, while the time left in the session is in seconds. Its
  inventory term γσ²(T − t) is at least 50 ticks per lot at the start of a 5,000-event session,
  and its quotes can be thousands of ticks wide. In every run recorded so far it ends with as many
  bid fills as ask fills and zero inventory. In the standard configuration (seed 42, `s = 10`,
  2,000 events) the mid-price moves from 100,000 to about 153,700 ticks. It does not place a quote priced below
  one tick, and the spoofer skips an order that would be priced there.
- The regime parameters are those the earlier sweeps used: γ = 0.1 in every regime and κ = 1.0,
  1.0 and 0.05. They have not been chosen for the research question.

Metric and statistics:

- The quantity recorded as adverse-selection cost compares each fill with the mid-price at the
  moment of the fill. It measures the spread captured, and a wider spread lowers it by
  construction.
- The sweep commands write per-seed outputs only. No hypothesis, test, sample size or correction
  for the 30 comparisons of the grid has been fixed yet.

Data and calibration:

- The engine's arrival parameters are set by hand.
- The calibration of the largest local sample (5,000 trades over about 24 minutes) stayed at one
  of its starting points and failed the goodness-of-fit test.
- The data manifest is a single file per directory, replaced on each preprocessing run.
- Exchange data is not included in the repository.

Engineering:

- No claim is made about latency or memory allocation. The book allocates when it fills orders and
  creates price levels, and cancelling takes time proportional to the orders at that price.
- The metrics exporter, once started, listens on all network interfaces without authentication.
  The compose file publishes Prometheus and Grafana on all interfaces with the default Grafana
  password.

## License

Apache-2.0. See [LICENSE](LICENSE).
