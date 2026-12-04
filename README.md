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
- Its fills are scored with execution metrics that carry units and a baseline: the effective
  spread it captures, and how far the price moves against it in the five seconds after each fill
  (see [Market maker metrics](#market-maker-metrics)).
- A trust scorer turns each agent's recent behaviour into a score in [0, 1], and the market maker
  receives one market-wide score, weighted by each agent's share of recent orders.
- The market maker and the noise trader read the order imbalance near the best prices, so a
  spoofer's large orders behind the best price change their behaviour.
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

| Component | Location | What it does today |
|---|---|---|
| Order book | `engine/crates/core` | Price-time priority matching of limit orders on integer tick prices, with partial fills and cancel by id. Price levels are a `BTreeMap` of queues. It rejects an order whose price is below one tick, whose quantity is zero or above 2^32 − 1 lots, or whose id belongs to a resting order. Each order carries its owner's id, which the book copies onto its trades together with the incoming order's side. Besides the best bid and ask it reports the best prices among all agents' orders but one, the resting quantity within a number of ticks of each best price, and the order imbalance computed from it, and it returns a copy of either side level by level; these queries only read the book. The book is single-threaded: callers hand it one order or cancel at a time. |
| Arrival process | `engine/crates/agents/src/hawkes.rs` | Univariate exponential Hawkes process sampled by Ogata thinning. |
| Fundamental value | `fundamental.rs` | A latent value V in whole ticks that moves one tick up or down at random on a 0.1 s grid, with a set variance per second; its path does not depend on the agents. |
| Noise trader | `noise_trader.rs` | Random size; crosses the spread with a set probability, otherwise joins the best price on its own side. Its crossing orders lean towards the side the order imbalance favours. |
| Informed trader | `informed_trader.rs` | Observes V with noise and trades towards it when the best price is far enough from its observation, with a limit price it does not pass. |
| Spoofer | `spoofer.rs` | Places a large order 2 ticks behind the best price on one side, then cancels it and trades on the other side. |
| Adaptive spoofer | `adaptive_spoofer.rs` | Tabular Q-learning variant that chooses between placing layers, trading and waiting, rewarded by its mark-to-market P&L; its Q-table can be carried from one run to the next. |
| Trust scorer | `trust_scorer.rs` | Per-agent score from markout, cancel ratio, order lifetime and aggressiveness. |
| Market maker | `market_maker.rs` | Avellaneda-Stoikov quotes of size one, cancelled and replaced together every 0.1 s, around the last trade price shifted by the order imbalance; a fixed volatility parameter and a constant risk horizon; post-only quotes; an inventory limit; trust-scaled risk aversion. |
| Execution metrics | `mm_metrics.rs` | Effective spread, realised spread and adverse selection of each market-maker fill at a 5 s horizon, and time-weighted inventory. The runner applies the same horizon markout to every other agent's fills and samples the gap between the mid-price and V. |
| Runner | `agents/src/sim.rs`, `agents/src/bin/sentinel-sim.rs` | The one simulation loop: the agent with the earliest next event acts, each fill goes to both owners and to the trust scorer, and rejected orders are counted. `sentinel-sim` runs one seed, the regime sweep or the phase-boundary grid, and writes CSV. |
| Data pipeline | `analysis/sentinel_analysis/data` | Fetches Binance depth snapshots and trades and writes a Parquet event stream, with one manifest per dataset that records its source endpoint and the SHA-256 of the processed and raw files. |
| Calibration | `analysis/sentinel_analysis/hawkes` | Maximum likelihood fit of a univariate exponential Hawkes process with its analytic gradient, in coordinates where the branching ratio stays below one; standard errors from the Hessian; time-rescaling, Kolmogorov-Smirnov and Ljung-Box checks. Timestamps that share a millisecond are spread over it, or kept once. Its output is not read by the Rust engine. |

Every test and the `sentinel-sim` command run the simulation through `sentinel_agents::sim::run`.

### Adversary model

This describes what the adversaries do in the code and what the defender can see. It is a
description of the simulator, not of real markets.

**What the agents observe.** The order book exposes the best bid, the best ask, the spread, the
resting quantity within a number of ticks of each best price and the order imbalance
I = (B − A) / (B + A), where B and A are the bid and ask quantity within 5 ticks of the best bid
and the best ask. Only the informed trader observes the fundamental value V, with noise. Two
agents react to I, in a stated linear way that is not calibrated to data:

- the noise trader's orders that cross the spread buy with probability 0.5 + θ · I / 2, θ = 0.5;
  its orders that join the best price stay evenly split, so that they do not feed the imbalance
  they would react to;
- the market maker's fair value is the last trade price plus ψ · I ticks, ψ = 2, with I computed
  without its own quotes: an imbalance adjustment in the spirit of the micro-price.

A large order resting near the best price therefore moves the market maker's quotes and leans the
noise trader's crossing orders, whether or not it ever trades. When one side of the book is
empty the traders and spoofers price from the side that is present.

**Spoofer.** It works in cycles of two arrivals. At the first it places a layer of 500 to 1,000
lots on a random side, 2 ticks behind the other agents' best price there, close enough to move I.
At the next it cancels the layer and trades on the other side: after a bid layer it sells at the
best bid, after an ask layer it buys at the best ask, 10 to 50 lots but no more than rests at that
one price. A layer still resting 1 s after it was placed is cancelled. A control setting runs the
same cycle without the layer.

**Adaptive spoofer.** An ε-greedy tabular Q-learner over 36 states (its own trust score in three
bands, the sides its layers are on, and the sign of its inventory) and 6 actions: place a 500-lot
layer 2 ticks behind the best bid or the best ask, sell at the best bid or buy at the best ask (up
to 20 lots and no more than rests at that price, after cancelling its own layers on the side it
trades against), cancel its layers, or wait. Its inventory is limited to 200 lots. The reward for
an action, credited at its next arrival, is the change in its mark-to-market P&L (cash plus
inventory at the mid-price), in ticks × lots. It runs in the standard market in place of the
spoofer.

**Informed trader.** At each arrival it cancels what is left of its previous order and observes
V plus an error drawn uniformly from the integers −2 to 2. If another agent's best ask is at least
2 ticks below its observation, it buys with a limit price 2 ticks below the observation, taking
every ask up to that price; if the best bid is at least 2 ticks above, it sells in the same way;
otherwise it does nothing. Its orders are the only channel from V to the price: no other agent
sees V and the mid-price has no drift term. It has no inventory limit and does not model its own
price impact.

**Defender.** The trust scorer keeps rolling windows of 100 events per agent and is told the true
owner of each order it records: the view of an exchange or a regulator, not of a market maker
on an anonymous venue, so it is an upper bound on what such a market maker could know. It
receives the fills of resting and of incoming orders, and only cancels that succeed. Its four components carry equal weight:

- markout: the mean price move in the agent's favour five simulation steps after its fills,
  mapped through a sigmoid, so that favourable moves for the agent lower its trust;
- cancel ratio: cancellations divided by placements, each counted in its own window;
- order lifetime: mean time from placement to cancel or fill, mapped as `1 − exp(−t / 1 s)`;
- aggressiveness: the share of orders that cross the spread.

The market maker receives one number: the agents' scores weighted by the number of orders each
placed in the last 10 seconds of simulated time (1 when none did). A quote on a lit book is shown
to every counterparty, so a score per counterparty could not be applied to it.

### Market maker

Prices are in ticks, quantities in lots and time in simulation seconds.

```text
reservation price  r = m − q · γ · σ² · H
total spread       δ = γ · σ² · H + (2 / γ) · ln(1 + γ / κ)
quotes             bid = r − δ / 2,  ask = r + δ / 2
```

m is the last trade price (the mid-price before the first trade) plus ψ · I, q the inventory, σ² a fixed
variance of the price per second (ticks² / s), H a constant risk horizon in seconds, used in place
of the time left in the session, γ the risk aversion in 1 / (tick × lot) and κ the order-arrival
decay in 1 / tick. The trust
modifier replaces γ by γ_eff. A quote that would trade on arrival with another agent's order is
moved one tick inside that order's price, and the market maker does not quote the side whose fill
would take |q| above the inventory limit Q. In the standard configuration σ² = 1 tick² / s, the
variance per second of the fundamental value, and γ = 0.1, κ = 1, H = 1 s and Q = 50 lots are
working values that keep the quotes near the best prices, not values chosen for a research
question.

### Market maker metrics

For each fill i of the market maker, ε_i is +1 for a purchase and −1 for a sale, p_i the price,
q_i the quantity, m_i the mid-price when the fill happened and m_i(h) the mid-price h = 5 s later.
Each metric is summed over fills, in ticks × lots.

| Metric | Per fill | Sign |
|---|---|---|
| Effective spread | ε_i · (m_i − p_i) · q_i | gain to the market maker |
| Realised spread | ε_i · (m_i(h) − p_i) · q_i | gain to the market maker |
| Adverse selection | ε_i · (m_i − m_i(h)) · q_i, the effective minus the realised spread | loss: the price moved against the position |

Adverse selection does not contain the fill price, so a wider spread does not lower it by
construction. Fills whose horizon ends after the run's last event are counted as censored and
left out of the realised spread and adverse selection. P&L is cash plus inventory at the final mid,
in ticks × lots, and equals the effective spread plus the change in value of the positions marked
at the final mid. Inventory risk is the time-weighted variance of the inventory, in lots², and
its largest absolute value.

The same horizon markout, ε_i · (m_i(h) − p_i) · q_i summed over an agent's fills, is reported
for every other agent, in ticks × lots and per lot traded; over all agents the markouts of one
trade sum to zero. The gap between the mid-price and V is sampled every 0.1 s and reported as its
mean and maximum in ticks.

`sentinel-sim sweep` and `phase-boundary` run each seed with the trust
modifier off (s = 0, the baseline) and on, and write the differences as modified minus baseline.

## Results

Results: planned.

## Engineering

- **Tests.** 92 Rust tests pass: 15 order book unit tests, 3 property-based tests (1,000 cases
  each: quantity conservation checked against the book's own resting orders, non-negative
  balances, price-time priority), 2 differential tests, 49 agent unit tests (among them hand-computed quotes and
  hand-computed fills for each execution metric), 21 simulation tests and 2 fixed-seed
  fingerprint tests. The simulation tests check mechanics and counts (fill attribution, which
  parameters reach the market maker, rejected orders, the trust score reaching γ, the agreement
  of the metrics with the market maker's cash, that its quotes stay within 50 ticks of the mid
  in eight fixed runs, that the informed trader's fills gain at the 5 s horizon and the noise
  trader's lose, that the informed trader keeps the mid-price closer to V, and that the spoofer
  raises the market maker's adverse selection more with its layer than without it and more when
  the market maker reads the imbalance than when it does not) and never whether the trust
  modifier helps. Each regression test was checked by putting the old behaviour
  back into the code and confirming that the test fails.
- **Matching engine check.** The differential tests run the order book beside a reference
  implementation that finds every match by a linear scan, on 1,000 random sequences of up to 200
  orders and cancels (invalid prices and quantities and reused ids included) and on one seeded
  run of 20,000 actions. After each action both must return the same trades or the same error,
  and agree on the whole resting book, the best prices, depth and imbalance. Each of 16 bugs
  planted in the book (wrong priority, trade price, owner, timestamp, depth range, cancel, missing
  checks) made the test fail. 27 Python tests cover the data
  pipeline and its manifests, kernels, likelihood and its gradient, calibration (including
  recovery of known parameters from simulated data) and goodness-of-fit code.
- **Determinism.** Each agent draws from its own generator, derived from the run's seed. The
  500-seed regime sweep (`sentinel-sim sweep`, release build) gives byte-identical output on
  Windows 11 and on Linux (WSL2) on the same machine, and with 1, 7 or 12 threads. Two fixed-seed runs
  are checked against recorded counts, P&L and final prices by a test. Other hardware has not been compared.
- **Continuous integration.** On each push and pull request to `master`, on Linux: `rustfmt`,
  `clippy` with warnings as errors (it also denies `unwrap`, `expect` and `panic!` outside
  tests), Rust tests, one pass through each order book benchmark, Python tests, and a
  documentation check.
- **Documentation check.** `scripts/check-docs.sh` fails the build if tracked files contain
  performance or result wording that no recorded measurement supports, or leftover working-note
  wording.
- **Benchmarks.** Latency and throughput of the order book are measured on one laptop (Intel
  Core i5-12450HX, Windows 11 and Linux under WSL2), with the host, timer, build profile and
  commands in [docs/benchmarks.md](docs/benchmarks.md). On Linux, over five runs, the median of
  a single insert, cross or cancel was 69 to 99 ns and the 99th percentile 250 ns to 1.7 µs; a
  seeded mix of 100,000 orders and cancels ran at 7.5 million operations per second (6.5 million
  on Windows).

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
bash scripts/check-docs.sh
```

On Windows (PowerShell), from `sentinel\engine`:

```powershell
cd ..\analysis
python -m venv .venv
.venv\Scripts\python.exe -m pip install -e ".[dev]"
.venv\Scripts\python.exe -m pytest
cd ..
bash scripts/check-docs.sh
```

One Python test requests public market data from Binance and falls back to synthetic data if the
request fails.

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

1. A more credible simulator: a fair value that the market maker's own fills cannot move, honest
   orders that cancel, and a deeper book checked against the regularities of real order books.
2. The matching engine: data structures chosen by profiling, a TLA+ specification and bounded
   machine-checked proofs of the book's invariants.
3. Empirical market microstructure on market data whose licence allows it: order-flow imbalance,
   price impact and its decay, the micro-price, high-frequency volatility and multivariate Hawkes
   order flow, then calibration of the simulator to these estimates.
4. The exchange as a fault-tolerant service: an order gateway and market-data feed, a
   write-ahead log, replicated matching with leader failover, Byzantine-fault-tolerant ordering,
   and deterministic simulation testing.
5. Market-making and execution research on a backtester with queue position.
6. The trust defence: a pilot, the pre-registered confirmatory experiment, and robustness against
   an adaptive spoofer.

## Limitations

Simulation:

- The spoofer harms the market maker but does not profit itself. In four standard runs of 5,000
  events (seeds 42, 100, 101 and 102) the market maker's adverse selection at 5 s was higher with
  the spoofer than without it in every run, by 572.5 ticks × lots in total, against 299.5 when
  the same trades are made without the layer and 249.0 when the market maker ignores the
  imbalance. The spoofer's own horizon markout was −0.68 ticks per lot: its trades, 11 to 13
  lots on average, pay the spread, while its layer moves only the market maker's one-lot quote. A variant
  that traded only after the price had moved its way gained per lot but traded about 20 times per
  run and did no measurable harm.
- The reactions to the order imbalance (θ = 0.5 for the noise trader, ψ = 2 ticks for the market
  maker) are stated assumptions, not estimates.
- The market maker's fair value is the last trade price. In a market of only the market maker and
  the adaptive spoofer, nothing else sets that price: in four runs of 5,000 events the mid-price
  was on average 316 to 469 ticks from V (at most 590 to 853) and the market maker reached its
  inventory limit; with ψ = 0 the distances were smaller but the limit was still reached. With the
  noise and informed traders present the mean distance was 2.1 to 3.1 ticks.
- The fundamental value is a driftless random walk without jumps, and the informed trader is the
  only agent that sees it.
- The book is thin. The noise traders only join or take the best price and never cancel, so one
  crossing order can empty a side. In eight standard runs of 5,000 events the mid-price, sampled
  every 0.1 s, changed by at most 9 ticks in one interval and its realised variance was 1.25 to
  2.98 ticks² per second, against 1 for V; in 40 further runs the variance was 0.96 to 3.82 and
  the largest change 16 ticks.
- In one of the four standard runs (seed 100) the noise trader's horizon markout was positive,
  +0.02 ticks per lot, from trades with the spoofer, which loses; without the spoofer it was −0.10.
- The regime parameters are those the earlier sweeps used: γ = 0.1 in every regime and κ = 1.0,
  1.0 and 0.05. They have not been chosen for the research question.

Metric and statistics:

- The sweep commands write per-seed outputs only. No hypothesis, test, sample size or correction
  for the 30 comparisons of the grid has been fixed yet.

Data and calibration:

- The engine's arrival parameters are set by hand.
- The calibration recovers known parameters from simulated data: in 20 simulations of about
  2,000 events the 95 % intervals of the baseline rate, the excitation and the decay rate
  contained the true values in 16, 19 and 19 cases, and in 500 simulations in 94.4 %, 96.0 % and
  95.8 %; with 5 ms decay and timestamps cut to whole milliseconds, in 18, 19 and 19 of 20.
- On the largest local sample, 5,000 Binance aggregate trades of BTCUSDT over 24 minutes, the
  fit is rejected by its goodness-of-fit tests. Of the consecutive trades that share a
  millisecond, nearly all are one aggressive order trading through several prices, and the trade
  rate varies between 803 and 1,200 per five minutes. Counting one event per millisecond, the
  branching ratio is 0.23 (95 % interval 0.21 to 0.25) with a decay time of about 20 ms; the
  Kolmogorov-Smirnov test rejects the fit (p = 7 × 10⁻⁴). The sample cannot identify excitation
  faster than its 1 ms resolution, and a constant baseline rate does not describe it.
- Exchange data is not included in the repository.

Engineering:

- Latency and throughput have been measured on one laptop only, in-process, without a network
  or queue. No claim is made about memory allocation: the book allocates when it fills orders and
  creates price levels. Cancelling takes time proportional to the orders at that price: with about
  1,000 orders per level, the 99th percentile of a cancel was 1.1 to 1.7 µs on Linux.

## License

Apache-2.0. See [LICENSE](LICENSE).
