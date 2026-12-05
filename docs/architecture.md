# Architecture

What each component of SENTINEL does today. The diagram is in the [README](../README.md#architecture);
the agents' behaviour is described in [threat-model.md](threat-model.md) and the market maker in
[market-maker.md](market-maker.md).

| Component | Location | What it does today |
|---|---|---|
| Order book | `engine/crates/core` | Price-time priority matching of limit orders on integer tick prices, with partial fills and cancel by id. Price levels are a `BTreeMap` of queues. It rejects an order whose price is below one tick, whose quantity is zero or above 2^32 − 1 lots, or whose id belongs to a resting order. Each order carries its owner's id, which the book copies onto its trades together with the incoming order's side. Besides the best bid and ask it reports the best prices among all agents' orders but one, the resting quantity within a number of ticks of each best price, and the order imbalance computed from it, and it returns a copy of either side level by level; these queries only read the book. The book is single-threaded: callers hand it one order or cancel at a time. |
| Arrival process | `engine/crates/agents/src/hawkes.rs` | Univariate exponential Hawkes process sampled by Ogata thinning. |
| Fundamental value | `fundamental.rs` | A latent value V in whole ticks that moves one tick up or down at random on a 0.1 s grid, with a set variance per second; its path does not depend on the agents. |
| Noise trader | `noise_trader.rs` | Random size; crosses the spread with a set probability, otherwise places a passive order a random number of ticks behind the best price on its own side, from a truncated power law drawn by a generator of its own. Its crossing orders lean towards the side the order imbalance favours. Each order still resting after an exponential lifetime, drawn from a generator of its own, is cancelled. |
| Informed trader | `informed_trader.rs` | Observes V with noise and trades towards it when the best price is far enough from its observation, with a limit price it does not pass. |
| Spoofer | `spoofer.rs` | Places a large order 2 ticks behind the best price on one side, then cancels it and trades on the other side. |
| Adaptive spoofer | `adaptive_spoofer.rs` | Tabular Q-learning variant that chooses between placing layers, trading and waiting, rewarded by its mark-to-market P&L; its Q-table can be carried from one run to the next. |
| Trust scorer | `trust_scorer.rs` | Per-agent score from markout, cancel ratio, order lifetime and aggressiveness. |
| Market maker | `market_maker.rs` | Avellaneda-Stoikov quotes of size one, cancelled and replaced together every 0.1 s, around the last trade between two other agents, shifted by the order imbalance; a fixed volatility parameter and a constant risk horizon; post-only quotes; an inventory limit; trust-scaled risk aversion. |
| Execution metrics | `mm_metrics.rs` | Effective spread, realised spread and adverse selection of each market-maker fill at a 5 s horizon, and time-weighted inventory. The runner applies the same horizon markout to every other agent's fills and samples the gap between the mid-price and V. Every 0.1 s the runner also records the book's depth by distance from each best price, the gap to the next price level, the spread, the mid-price and the order-flow imbalance at the best quotes since the previous sample. |
| Book statistics | `stylised.rs` | Mid changes over a sampling step, autocorrelations pooled over runs, excess kurtosis, and least squares of the mid change on order-flow imbalance, used to compare the book with stylised facts ([stylised-facts.md](stylised-facts.md)). |
| Runner | `agents/src/sim.rs`, `agents/src/bin/sentinel-sim.rs` | The one simulation loop: the agent with the earliest next event acts, each fill goes to both owners and to the trust scorer, and rejected orders are counted. `sentinel-sim` runs one seed, the regime sweep or the phase-boundary grid, and writes CSV; `book-shape` prints the book and mid statistics pooled over seeds. |
| Data pipeline | `analysis/sentinel_analysis/data` | Fetches Binance depth snapshots and trades and writes a Parquet event stream, with one manifest per dataset that records its source endpoint and the SHA-256 of the processed and raw files. |
| Calibration | `analysis/sentinel_analysis/hawkes` | Maximum likelihood fit of a univariate exponential Hawkes process with its analytic gradient, in coordinates where the branching ratio stays below one; standard errors from the Hessian; time-rescaling, Kolmogorov-Smirnov and Ljung-Box checks. Timestamps that share a millisecond are spread over it, or kept once. Its output is not read by the Rust engine. |

Every test and the `sentinel-sim` command run the simulation through `sentinel_agents::sim::run`.
