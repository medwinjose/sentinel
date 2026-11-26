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

    subgraph Engine["engine/ (Rust, driven by integration tests)"]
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
        T -->|"mean trust of three agents"| M
    end
```

| Component | Location | What it does today |
|---|---|---|
| Order book | `engine/crates/core` | Price-time priority matching of limit orders on integer tick prices, with partial fills and cancel by id. Price levels are a `BTreeMap` of queues. An inbound single-producer, single-consumer ring buffer (`rtrb`) can queue messages; the book holds both ends, so it is used from one thread. |
| Arrival process | `engine/crates/agents/src/hawkes.rs` | Univariate exponential Hawkes process sampled by Ogata thinning. |
| Noise trader | `noise_trader.rs` | Random side and size; crosses the spread with a set probability, otherwise joins the best price on its own side. |
| Informed trader | `informed_trader.rs` | Trades in the direction of a pre-drawn mean-reverting random signal when the signal is large enough. |
| Spoofer | `spoofer.rs` | Places large orders behind the best price and cancels them after a random delay. |
| Adaptive spoofer | `adaptive_spoofer.rs` | Tabular Q-learning variant, trained and evaluated in its own test. |
| Trust scorer | `trust_scorer.rs` | Per-agent score from markout, cancel ratio, order lifetime and aggressiveness. |
| Market maker | `market_maker.rs` | Avellaneda-Stoikov quotes of size one, exponentially weighted variance estimate, trust-scaled risk aversion. |
| Data pipeline | `analysis/sentinel_analysis/data` | Fetches Binance depth snapshots and trades and writes a Parquet event stream with a manifest. |
| Calibration | `analysis/sentinel_analysis/hawkes` | Univariate exponential Hawkes fit (L-BFGS-B, several starting points), time-rescaling, Kolmogorov-Smirnov and Ljung-Box checks. Its output is not read by the Rust engine. |
| Monitoring | `monitoring/`, `agents/src/metrics.rs` | A Prometheus exporter (`metrics` feature) and a Prometheus and Grafana compose file. No program starts the exporter. |

The simulation loop is in `engine/crates/agents/tests/`; there is no simulation program yet.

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
cancel its oldest order, place a 10-lot order at a best price, or wait. Its reward is the quantity
its order fills on arrival plus 100 times the change in its own trust score. It is trained alone
on a book seeded with two resting orders.

**Informed trader.** Trades in the direction of a signal drawn before the run.

**Defender.** The trust scorer keeps rolling windows of 100 events per agent and is told the true
owner of each order it records, so it has more information than a market maker watching an
anonymous book. Its four components carry equal weight:

- markout: the mean price move in the agent's favour five simulation steps after its fills,
  mapped through a sigmoid, so that favourable moves for the agent lower its trust;
- cancel ratio: cancellations divided by placements, each counted in its own window;
- order lifetime: mean time from placement to cancel or fill, mapped as `1 − exp(−t / 1 s)`;
- aggressiveness: the share of orders that cross the spread.

The market maker receives one number, the mean score of the three agents, not a score for each
counterparty.

## Results

Results: planned.

## Engineering

- **Tests.** 24 Rust tests pass and one long-running sweep is marked ignored: 7 order book unit
  tests, 3 property-based tests (1,000 cases each: quantity conservation, non-negative balances,
  price-time priority), 9 agent unit tests and 5 simulation tests. 19 Python tests cover the data
  pipeline, kernels, likelihood, calibration and goodness-of-fit code. Several simulation tests
  check little about what a run produces, and one contains no assertion.
- **Determinism.** Each agent draws from its own seeded generator. Rerunning the 500-seed sweep
  in debug builds on Windows 11 and on Linux (WSL2), on the same machine, reproduces its committed
  output file exactly. Other hardware has not been compared.
- **Continuous integration.** On each push and pull request to `master`, on Linux: `rustfmt`,
  `clippy` with warnings as errors, Rust tests with and without the `metrics` feature, Python
  tests, and a documentation check.
- **Documentation check.** `scripts/check_docs.py` fails the build if tracked files contain
  performance or result wording that no recorded measurement supports, or leftover working-note
  wording.
- **Benchmarks.** Criterion benchmarks and a latency harness are in `engine/crates/core`. No
  latency or throughput figure is reported.

`engine/benches/results/` holds the output files of the simulation sweeps. They are used to detect
changes in behaviour and are not results (see [Limitations](#limitations)).

## Quick start

Requirements: a stable Rust toolchain (checked with 1.98.1) and Python 3.10 or later (checked with
3.12 and 3.14).

```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --workspace
cargo test --workspace
```

`cargo test` includes the 500-seed sweep, which rewrites
`engine/benches/results/sweep_results.csv`.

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

1. One reusable simulation runner with the loop defects listed below corrected.
2. Engine cleanup: error handling, and a decision on the inbound queue and the metrics exporter.
3. A market maker metric with stated units and baseline: markout a fixed horizon after each fill,
   realised spread, profit and loss, and inventory risk.
4. An informed trader whose signal is related to the future price.
5. A view of book depth for the agents, and a spoofer that profits from the reaction it causes.
6. A calibration that recovers known parameters on synthetic data, and a statement of what the
   market data sample can support.
7. A written hypothesis, test, sample size and pass criterion, then the experiments.

## Limitations

Simulation:

- No agent reads book depth, so an order resting behind the best price changes nobody's
  behaviour. The spoofer affects the market maker only when its order becomes, or is priced at,
  a best price. The simulator therefore cannot yet show harm from spoofing.
- The adaptive spoofer is not rewarded for moving the price.
- The adaptive spoofer's test creates a market maker but never passes it a price, so the market
  maker places no quotes there. The spoofer can trade only with the seeded orders and its own.
- The informed trader's signal is unrelated to the price, and it stops trading after its 1,000
  signal values are used.
- The market maker infers which side of its quote filled from the trade price instead of from the
  incoming order's side, which can assign a fill to the wrong side.
- The sweep setting named `mm_gamma` is passed to the market maker as κ, the order-arrival decay
  parameter; γ is 0.1 in every regime.
- The simulation tests record a fill for the owner of the incoming order only; fills of resting
  orders do not reach the trust scorer.
- Order ids are drawn from per-agent ranges 10,000 apart, which would collide in longer runs, and
  the loop ignores a rejected order.
- The adaptive spoofer stamps orders in whole seconds while the other agents use microseconds.
  Its test passes the step number to the trust scorer as a time and marks every order as passive.

Metric and statistics:

- The quantity recorded as adverse-selection cost compares each fill with the mid-price at the
  moment of the fill. It measures the spread captured, and a wider spread lowers it by
  construction.
- The sweeps apply Welch's test to seed-paired runs, do not correct for the 30 comparisons of the
  parameter grid, and one test asserts a threshold on the test statistic.

Data and calibration:

- The engine's arrival parameters are set by hand.
- The calibration of the largest local sample (5,000 trades over about 24 minutes) stayed at one
  of its starting points and failed the goodness-of-fit test.
- The data manifest is a single file per directory, replaced on each preprocessing run.
- Exchange data is not included in the repository.

Engineering:

- The quantity-conservation property test compares trades with the test's own record of each
  order, not with the quantities resting in the book.
- No claim is made about latency or memory allocation. The book allocates when it fills orders and
  creates price levels, and cancelling takes time proportional to the orders at that price.
- The metrics exporter, once started, listens on all network interfaces without authentication.
  The compose file publishes Prometheus and Grafana on all interfaces with the default Grafana
  password.

## License

Apache-2.0. See [LICENSE](LICENSE).
