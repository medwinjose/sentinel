# SENTINEL

> A deterministic limit-order-book simulator for studying how a market maker can defend against spoofing and toxic order flow.

[![CI](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml/badge.svg)](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)

## Status

SENTINEL is a research environment under active development. **It has no validated result yet.**
An audit of the code found defects in the simulation loop and in the metric the earlier sweeps used;
they are being fixed before any experiment is reported (see [Roadmap](#roadmap)). Earlier README
figures (an ablation at N = 500 seeds per regime, a 30-cell phase-boundary map and latency figures)
have been withdrawn for the reasons listed under [Known limitations](#known-limitations).

## Problem

A market maker (MM) quoting both sides of a limit order book earns the spread but loses to
counterparties who trade on information, and its quotes can be distorted by spoofers who place
and cancel large orders they never mean to fill. The question SENTINEL is built to study: if the
MM scores the order flow it sees for signs of manipulation, and widens its quotes when that
score is low, does it lose less to toxic flow than an MM that does not, and what does the
protection cost in calm markets?

## What exists today

**Rust engine (`engine/`)**
- `sentinel-core`: a price-time priority limit order book. Bids and asks are
  `BTreeMap<i64, VecDeque<Order>>` keyed by integer tick price, with a `HashMap` from order id to
  order for cancels. Limit orders only; partial fills; cancel by id. An inbound SPSC ring buffer
  (`rtrb`) can queue messages, but the book holds both ends, so today it is used from one thread.
- `sentinel-agents`: agents driven by a univariate exponential Hawkes arrival process
  (Ogata thinning), each with its own seeded RNG:
  - `NoiseTrader`: random side and size, crosses the spread with a fixed probability.
  - `InformedTrader`: trades in the direction of a pre-drawn random-walk signal. The signal does
    not drive the price, so today this agent is directional flow, not informed flow.
  - `Spoofer`: places large orders a fixed distance from the touch and cancels them after a
    random dwell time.
  - `AdaptiveSpoofer`: a tabular Q-learning variant, trained and evaluated in its own test;
    it is not part of the market-maker comparison.
  - `TrustScorer`: per-agent score in [0, 1] from post-fill markout, cancel ratio, order
    lifetime and aggressiveness (equal weights). It is told each order's true owner, so it
    measures an upper bound on what an MM observing an anonymous book could know.
  - `AvellanedaStoikovMM`: reservation price and spread from the Avellaneda-Stoikov formulas, with
    an EWMA variance estimate. Its risk aversion is scaled as
    `γ_eff = γ · (1 + s · (1 − trust))`, where `trust` is the mean of the three agents' scores
    and `s` is the modifier strength (`s = 0` is the baseline).
- A Prometheus exporter (`metrics` feature, `agents/src/metrics.rs`) exists but is not called by
  any binary yet.

**Python (`analysis/`)**
- `sentinel_analysis.data`: fetches Binance BTCUSDT depth snapshots and trades over the public
  REST API and normalises them into a Parquet event stream with a provenance manifest.
- `sentinel_analysis.hawkes`: Hawkes kernels, log-likelihood, MLE calibration (L-BFGS-B,
  multi-start) and goodness-of-fit checks (time-rescaling, KS, Ljung-Box).
- The calibration output is not used by the Rust engine; agent arrival parameters are set by hand.

**Monitoring (`monitoring/`)**: a docker-compose file for Prometheus and Grafana with one
dashboard. Nothing exports metrics to it yet.

## Adversary model (as implemented today)

This section states what the adversaries do in the code and what the defender can see. It is
a description of the current simulator, not of real markets.

**What every agent observes.** The order book exposes only the best bid and best ask
(`best_bid`, `best_ask`, `spread`); there is no depth or imbalance query. Every agent, the
market maker included, prices off the touch alone.

**Spoofer.** On each Hawkes arrival it places an order of random size `distance_from_touch`
ticks behind the best price on a random side; with probability `p_accidental_fill` it prices at
the opposite touch instead, so some of its orders trade. Each order is cancelled after a
uniform random dwell time. It has no objective of its own: it is a fixed pattern of large,
short-lived, mostly cancelled orders used to exercise the trust scorer.

**Adaptive spoofer.** An ε-greedy tabular Q-learner over 9 states (its own trust score in three
buckets × the spread in three buckets) and 5 actions: layer a bid or an ask behind the touch,
cancel its oldest order, place a 10-lot at a touch price, or hold. Its reward is the quantity
it gets filled in a step plus 100 × the change in its own trust score. It is trained against
the market maker alone, in `engine/crates/agents/tests/ecology_adversarial.rs`.

**Informed trader.** Trades in the direction of a pre-drawn signal (see Known limitations 4).

**Defender.** `TrustScorer` keeps rolling windows of 100 events per agent and is told each
order's true owner. Its four components, equally weighted:
- toxicity: mean markout of the agent's fills 5 simulation steps later, mapped through a sigmoid;
- cancel ratio: cancels over placements, each counted in its own window (an approximation);
- order lifetime: mean time from placement to cancel or fill, mapped as `1 − exp(−t / 1 s)`;
- aggressiveness: the share of orders the caller marks as aggressive.

The market maker receives one number, the mean of the three agents' scores, not a score per
counterparty.

**What this model cannot show today.** Because no agent reads depth, an order resting behind
the touch is invisible to every other agent: the spoofer cannot mislead anyone, so the
simulator has no channel through which spoofing harms the market maker. It can only trade with
the market maker when its order becomes the touch or is priced at it. The adaptive spoofer is
never rewarded for moving the price, so it learns to keep its score high, not to manipulate.
Giving agents a view of depth, and the spoofer a payoff from the reaction it causes, is
planned before any comparison against spoofing is reported.

## Architecture

```mermaid
graph TD
    subgraph Python ["analysis/ (offline)"]
        A[Binance REST: depth + trades] --> B[Preprocess to Parquet]
        B --> C[Hawkes MLE + goodness of fit]
    end

    subgraph Rust ["engine/ (simulation, runs inside tests today)"]
        H[Hawkes arrivals, hand-set parameters] --> N[NoiseTrader]
        H --> I[InformedTrader]
        H --> S[Spoofer]
        N --> B2[Order book]
        I --> B2
        S --> B2
        M[A-S market maker] --> B2
        B2 -->|orders, cancels, fills| T[TrustScorer]
        T -->|mean trust of the three agents| M
    end
```

The simulation loop lives in the integration tests (`engine/crates/agents/tests/`), not in a
binary; `sentinel-agents`'s `main` is a placeholder.

## Known limitations

These are open defects, recorded so that nothing below is mistaken for a result:

1. **The "adverse-selection cost" metric measures spread capture, not adverse selection.** The MM
   scores each fill against the mid-price at the moment of the fill. A wider spread therefore
   lowers this "cost" mechanically, whether or not the MM is protected. Planned: mark out
   against the mid a fixed horizon after the fill, and report P&L alongside it.
2. **The MM infers its fill side from the trade price** instead of taking the opposite of the
   aggressor's side, which misassigns fills when its quote is not at the best price.
3. **The regime parameter named `mm_gamma` is passed as the MM's κ** (order-arrival decay);
   γ is 0.1 in every regime.
4. **The informed trader is not informed** (its signal is unrelated to the price) and stops
   trading after 1,000 actions.
5. **Hawkes calibration:** the saved fit did not move from its starting point, and the
   univariate model fails its goodness-of-fit test on the data tried; the sample is 5,000
   trades spanning about 24 minutes.
6. **Statistics:** the earlier sweeps used Welch's test on seed-paired data, did not correct for
   the 30 comparisons of the phase map, and one test asserts the significance of a result.
7. **Performance:** no latency or allocation claim is made. The engine allocates on fills and on
   new price levels, and the tail-latency harness records values at the Windows timer's 100 ns
   resolution.
8. `cargo test --workspace` runs the 500-seed regime sweep, which rewrites
   `engine/benches/results/sweep_results.csv`. Planned: move it to an explicit command.

`engine/benches/results/` holds the outputs of the earlier sweeps for reference only.

## Quick start

```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --workspace
cargo test --workspace            # includes the 500-seed regime sweep; takes several minutes
cargo test --workspace -- --ignored test_phase_boundary_sweep   # 30-cell sweep, long-running

cd ../analysis
python -m venv .venv && . .venv/bin/activate   # Windows: .venv\Scripts\activate
pip install -e ".[dev]"
pytest
```

The monitoring stack (`monitoring/docker-compose.yml`) starts Prometheus on 9090 and Grafana on
3000. Grafana's credentials in the compose file are the defaults (`admin`/`admin`); change them
before exposing the port anywhere.

## Roadmap

Planned, in order:
1. Fix the simulation defects above and move the simulation loop out of the tests into one
   reusable runner.
2. Replace the metric with a horizon markout and P&L, both with stated units and baseline.
3. Write the hypothesis, test, sample size and pass criterion before re-running any comparison.
4. Decide what the Hawkes calibration can support with the available data, or state plainly that
   arrival parameters are synthetic.

## License

Apache-2.0. See [LICENSE](LICENSE).
