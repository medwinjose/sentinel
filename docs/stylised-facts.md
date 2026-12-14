# Book shape and stylised facts

How the simulated book and mid-price compare with regularities reported for real limit order
books, and how a configuration with parameters estimated from Deribit data compares with those
data. The simulator is not calibrated: the estimated configuration fails most of its held-out
checks. This is a check of the model's shape, not a claim about any market. All figures for the
model are simulation output.

## Setup

Standard configuration (`SimConfig::standard`), trust modifier off, 5,000 events per run, about
320 simulated seconds. Two seed sets: 42, 100, 101 and 102, and 200 to 219. The book is sampled
every 0.1 s, on the fundamental value's grid, with every agent's orders included. Returns are
changes of the mid-price over 1 s; autocorrelations are pooled over the runs of a set (each run's
series demeaned). Order-flow imbalance (OFI) is the measure of Cont, Kukanov and Stoikov (2014),
computed from the best prices and quantities after every event.

```bash
cd engine
cargo run --release -p sentinel-agents --bin sentinel-sim -- book-shape --seed-list 42,100,101,102 --strength 0
cargo run --release -p sentinel-agents --bin sentinel-sim -- book-shape --first-seed 200 --seeds 20 --strength 0
```

The noise trader places each passive order d ticks behind the best price on its side, d = 0 to
20, with probability proportional to (d + 1)^−1.6. The exponent 0.6 is the one Bouchaud, Mézard
and Potters (2002) report for three Paris Bourse stocks; it is used as a working value, not
estimated for this market. Order sizes are 10 to 50 lots, and each resting order is cancelled after
an exponential lifetime with a mean of 5 s.

## Results

Each criterion was written before the runs. "4 runs" is seeds 42, 100, 101 and 102; "20 runs" is
seeds 200 to 219.

| Regularity | Source | Criterion | 4 runs | 20 runs | Holds |
|---|---|---|---|---|---|
| Mean depth largest away from the best price | [1] Fig. 2; [3] IV.4; [4] III.3 | largest at ≥ 1 tick | at 2 ticks; without the spoofer at 0 | at 2 ticks; without the spoofer at 0 | Only through the spoofer's orders 2 ticks behind the best price; the other agents' depth is largest at the best price |
| Small gaps between price levels | [4] III.3 (1 to 2.5 ticks) | mean gap ≤ 2.5 ticks, a next level within 20 ticks in ≥ 95 % of samples | 3.30 ticks, 93.4 % | 3.10 ticks, 93.8 % | No |
| Heavy tails of returns | [3] IV.7.1 | excess kurtosis > 0 | 18.2 | 60.1 | Yes |
| No autocorrelation of returns beyond very short lags | [3] IV.7.4; [4] II.1.2 | −0.3 ≤ ρ₁ ≤ 0.1, \|ρₖ\| ≤ 0.1 for lags 2 to 10 s | ρ₁ = −0.22, \|ρₖ\| ≤ 0.06 | ρ₁ = −0.23, \|ρₖ\| ≤ 0.09 | Yes |
| Volatility clustering | [3] IV.7.2; [4] II.1.3 | autocorrelation of \|return\| > 0 at lags 1 to 5 s, mean over lags 1 to 10 s ≥ 0.05 | positive at lags 1 to 5, mean 0.046 | positive at lags 1 to 5, mean 0.061 | Over 20 runs only |
| Mid change linear in OFI | [2] Table 2 (R² 35 % to 79 %, mean 65 %) | slope > 0 in every run, mean R² ≥ 0.35, squared OFI adds ≤ 0.05 | 4 of 4, R² 0.146, +0.019 | 20 of 20, R² 0.118, +0.033 | No: positive and nearly linear, but OFI explains far less of the mid's change |

Mean realised variance of the mid on the 0.1 s grid: 8.3 ticks² per second over the 4 runs and
9.0 over the 20 runs, against 1 for the fundamental value; the largest change between two
samples 0.1 s apart was 21.5 and 37 ticks. The criterion written for this, at most 1.25 times the
variance of the same runs without order cancellation (1.8 and 2.1 ticks² per second), failed. In
runs on separate seeds, passive orders 2, 4 and 8 times as large lowered the variance (to 3.1 at 8
times) without meeting it.

What this means: the simulated book is thinner and shallower near the best price than the books
in these studies, and its mid-price moves more, and less in step with order flow, than theirs.
Passive orders placed behind the best price give the book depth beyond the touch but do not
change how much liquidity the noise trader supplies; that is set by its arrival rates, sizes and
lifetimes, which are not estimated from data in the standard configuration. The next section
estimates them.

## A configuration with parameters estimated from data

`SimConfig::estimated` (preset `estimated` in the C and Python interfaces) is the standard
configuration with the values that the data identify taken from the first six of the twelve
Deribit BTC-PERPETUAL days (2025-12-01 to 2026-05-01). One tick is one Deribit tick (0.5 USD), one
lot one contract (10 USD), time is in seconds. The book is replayed at full depth by the
backtester (`sentinel-backtest depth`), sampled every 0.1 s, and every change of a level is
classified by its distance from the best price on its side.

```bash
cd engine && cargo build --release -p sentinel-backtest -p sentinel-ffi && cd ../analysis
python -m sentinel_analysis.empirical.agent_calibration --raw ../data/raw/tardis/deribit \
    --processed ../data/processed/tardis/deribit --out ../docs/evidence/agent-calibration.json \
    --rust ../engine/crates/agents/src/estimated.rs
python -m sentinel_analysis.empirical.agent_calibration --validate --raw ../data/raw/tardis/deribit \
    --processed ../data/processed/tardis/deribit --out ../docs/evidence/agent-calibration-validation.json
```

| Value | How | Estimate | Standard |
|---|---|---|---|
| Arrival rate of the noise trader | quantity increases 0 to 20 ticks behind the best, and aggressive orders, per second | 69.1 /s | about 1.5 /s |
| Share of arrivals that cross | aggressive orders over all arrivals | 0.0101 | 0.2 |
| Arrival kernel | univariate exponential Hawkes fit of aggressive orders per day, median over the six days | branching 0.50, decay 28.3 /s | 0.33, 1.5 /s |
| Placement exponent μ in P(d) ∝ (d + 1)^−(1+μ) | maximum likelihood on the increases by distance | −0.36 | 0.6 |
| Order sizes | 101-point quantile tables of increases and of aggressive orders, drawn as a step (the top percentile is never drawn) | median 747 and 82 lots | 10 to 50 lots |
| Mean lifetime of a resting order | Little's law: mean depth within 20 ticks over the quantity cancelled per second | 0.59 s | 5 s |
| Imbalance reaction θ of crossing orders | twice the slope of the buy indicator on the imbalance before each aggressive order | 0.79 | 0.5 |
| Market maker's imbalance weight ψ | slope of the 1 s mid change on the imbalance | 4.0 ticks (10.2 at 5 s) | 2 ticks |
| σ² of the fundamental value and the market maker | the mid's realised variance at 60 s on the same days | 204 ticks² per second | 1 |
| κ of the market maker | exponential fill-intensity fit (that model is rejected by the data) | 1.05 per tick | 1 |

Everything else stays as in the standard configuration and is set by hand: the informed trader
(apart from its sizes, taken from the aggressive-order table), the market maker's risk aversion,
horizon, inventory limit and one-lot quotes, the spoofer (absent in the validation), the
largest placement distance (20 ticks) and the even split between bids and asks. The data place
67 % of their quantity increases more than 20 ticks from the best price and 0.3 % inside the
spread; the noise trader places neither. The kernel's decay picks the fastest of the time scales
that the multivariate fit in
[empirical-microstructure.md](empirical-microstructure.md#clustering-of-aggressive-orders-a-multivariate-hawkes-model)
finds; its branching ratio (0.50) is lower than that fit's 0.85.

**Validation.** Twenty runs of 400,000 events (seeds 3100 to 3119, about 15 simulated hours,
spoofer absent) against the six held-out days (2026-06-01 to 2026-11-01). The tolerances were
written before the runs: a ratio passes if its logarithm is within log 2, or within twice the
logarithm of the ratio between training and test days when that is larger; a share passes within
0.10, or twice the difference between training and test days.

| Statistic | Model | Test days | Training days | Passes on test days |
|---|---|---|---|---|
| Depth profile within 20 ticks (total variation distance) | | 0.254 from the test days | 0.172 between the two | Yes (limit 0.343) |
| Mean depth within 20 ticks, both sides | 49,401 lots | 60,536 | 51,332 | Yes (ratio 0.82) |
| Distance to the next level behind the best | 1.26 ticks | 3.17 | 3.88 | No (ratio 0.40) |
| Share of samples with a next level within 20 ticks | 99.99 % | 99.22 % | 97.62 % | Yes |
| Share of samples with a spread above one tick | 79.5 % | 2.4 % | 0.43 % | No (ratio 33) |
| R² of 1 s mid changes on order-flow imbalance | 0.066 | 0.262 | 0.367 | Yes (limit 0.208, from the gap between training and test days) |
| Mid variance at 1 s | 5.7 ticks² per second | 64.9 | 148.7 | No (ratio 0.087) |
| Mid variance at 60 s | 8.3 ticks² per second | 80.0 | 204.5 | No (ratio 0.10) |

Four of eight pass on the held-out days and two of eight on the training days, so the
configuration is not called calibrated. The total depth matches, which Little's law ensures, but
its distribution does not: in the data a third to a half of the depth within 20 ticks sits at the
best price, in the model 16 %. With 69 arrivals per second and lifetimes of 0.59 s, about 41 noise
orders rest at a time over 42 price levels, so the best price is often a single order that
expires within a second, and the spread is wide in four samples of five. In the data the best
prices are refilled as soon as they empty, a dependence on the state of the book that the noise
trader does not have (this explanation was found after the results and is not tested). The mid's
variance is a tenth of the data's. Fitting the agent model's parameters jointly, by simulated
moments, is planned.

## Sources

1. J.-P. Bouchaud, M. Mézard, M. Potters, "Statistical properties of stock order books: empirical
   results and models", Quantitative Finance 2 (2002) 251–256, arXiv:cond-mat/0203511.
2. R. Cont, A. Kukanov, S. Stoikov, "The price impact of order book events", Journal of
   Financial Econometrics 12 (2014) 47–88, arXiv:1011.6402.
3. M. D. Gould, M. A. Porter, S. Williams, M. McDonald, D. J. Fenn, S. D. Howison, "Limit order
   books", arXiv:1012.0349.
4. A. Chakraborti, I. Muni Toke, M. Patriarca, F. Abergel, "Econophysics: empirical facts and
   agent-based models", arXiv:0909.1974.
