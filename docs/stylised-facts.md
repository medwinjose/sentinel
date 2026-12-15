# Book shape and stylised facts

How the simulated book and mid-price compare with regularities reported for real limit order
books, and how a configuration with parameters estimated from Deribit data, and a joint fit of
six of them by simulated moments, compare with those data. The simulator is not calibrated: the
estimated configuration fails two of its eight held-out checks, and the joint fit is rejected by its
over-identification test. This is a check of the model's shape, not a claim about any market. All figures for the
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
| Depth profile within 20 ticks (total variation distance) | | 0.256 from the test days | 0.172 between the two | Yes (limit 0.343) |
| Mean depth within 20 ticks, both sides | 49,086 lots | 60,536 | 51,332 | Yes (ratio 0.81) |
| Distance to the next level behind the best | 1.27 ticks | 3.17 | 3.88 | No (ratio 0.40) |
| Share of samples with a next level within 20 ticks | 99.97 % | 99.22 % | 97.62 % | Yes |
| Share of samples with a spread above one tick | 74.2 % | 2.4 % | 0.43 % | Yes (ratio 31, limit 32: see below) |
| R² of 1 s mid changes on order-flow imbalance | 0.010 | 0.262 | 0.367 | No (difference 0.253, limit 0.208) |
| Mid variance at 1 s | 100.2 ticks² per second | 64.9 | 148.7 | Yes (ratio 1.54) |
| Mid variance at 60 s | 127.6 ticks² per second | 80.0 | 204.5 | Yes (ratio 1.59) |

Six of eight pass on the held-out days and four of eight on the training days, so the
configuration is not called calibrated. The pass on wide spreads is no agreement: the tolerance
is twice the large change between training and test days, and the model's spread is wide 31 times
as often as the data's. The total depth matches, which Little's law ensures, but
its distribution does not: in the data a third to a half of the depth within 20 ticks sits at the
best price, in the model 16 %. With 69 arrivals per second and lifetimes of 0.59 s, about 41 noise
orders rest at a time over 42 price levels, so the best price is often a single order that
expires within a second, and the spread is wide in four samples of five. In the data the best
prices are refilled as soon as they empty, a dependence on the state of the book that the noise
trader does not have (this explanation was found after the results and is not tested).

These figures replace an earlier validation (four of eight) that ran with a defect: the
fundamental value moved at most one tick per 0.1 s, which capped its variance at 10 ticks² per
second whatever σ² was set, so the mid had a tenth of the data's variance. The parameters,
seeds, days and tolerances are the same. A joint fit by simulated moments follows.

## The agent model fitted by simulated moments

This section's fit, recovery and validation were made before the variance defect described above
was fixed; a fit of the corrected model is planned. Values of the fundamental's variance above
10 reached only the market maker's σ².

Six parameters of the estimated configuration are fitted jointly so that ten statistics of the
simulated book match the same statistics of the six training days: the share of the depth within
20 ticks that sits at the best prices, that depth (log), the distance to the next level (log),
the share of spreads of two ticks or more, the mid's variance at 1 s and 60 s (log), the R² of
1 s mid changes on order-flow imbalance, the rate of aggressive orders (log) and their sign
autocorrelation at lags 1 and 10. The parameters are the share of the noise trader's passive
orders placed at its side's best price (`touch_join`, a new option, 0 in the other
configurations), its orders' mean lifetime, its arrival baseline and crossing probability, the
informed trader's arrival baseline and the fundamental's variance (also the market maker's σ²).
Everything else stays as in the estimated configuration.

Each statistic is a function of sums over 30-minute pieces of data, and one simulated run of
400,000 events is one piece of the model, so the data's covariance comes from a block bootstrap
over pieces (2,000 draws) and the model's statistics from the same function. The weighting
matrix is the inverse of that covariance. The 96 simulated runs keep their seeds for every
parameter value (common random numbers), the minimiser is Levenberg–Marquardt in log or logit
coordinates with a central-difference Jacobian, and the standard errors and the
over-identification statistic J take the simulation noise into account (factor 1 + 1/τ, τ the
simulated over the observed time). A first recovery run with a Nelder–Mead minimiser was stopped
because the minimiser stalled far from the minimum (objective 1,704 after 200 evaluations,
against 4.95 at the true values), and the minimiser was changed before the recovery was run
again.

```bash
cd engine && cargo build --release -p sentinel-backtest -p sentinel-ffi && cd ../analysis
python -m sentinel_analysis.empirical.simulated_moments --recovery --repo .. \
    --data-seconds 518356.6 --out ../docs/evidence/simulated-moments-recovery.json
python -m sentinel_analysis.empirical.simulated_moments --fit --repo .. \
    --processed ../data/processed/tardis/deribit --out ../docs/evidence/simulated-moments.json
python -m sentinel_analysis.empirical.simulated_moments --validate --repo .. \
    --raw ../data/raw/tardis/deribit --processed ../data/processed/tardis/deribit \
    --fit-result ../docs/evidence/simulated-moments.json \
    --out ../docs/evidence/simulated-moments-validation.json
```

**Recovery on simulated data.** Ten pseudo-data sets from known parameters, each with as much
simulated time as the training days have observed time (191 runs), each fitted from a start 0.5
away from the truth in every transformed coordinate. The criteria were written before the runs:
every parameter's mean bias within its mean standard error (passed for all six), each 95 %
interval covering the truth in at least 8 of 10 data sets (passed; four parameters exactly at 8),
and J rejecting at the 5 % level in at most 3 of 10 (0 of 10). The spread of the estimates is
0.7 to 1.2 times the standard errors. One fit takes 11 to 17 minutes on 12 threads.

**Fit to the training days.**

| Parameter | Joint fit | 95 % interval | Estimated configuration |
|---|---|---|---|
| Share of passive orders at the best price | 0.49 | [0.48, 0.51] | 0 |
| Mean lifetime of a resting order | 2.2 s | [1.6, 3.1] | 0.59 s |
| Noise trader's arrival baseline | 9.3 /s | [6.5, 13.2] | 34.5 /s |
| Share of arrivals that cross | 0.0024 | [0.0016, 0.0035] | 0.0101 |
| Informed trader's arrival baseline | 0.14 /s | [0.13, 0.15] | 1.0 /s |
| Variance of the fundamental value | 11 ticks² per second | [5.7, 21.6] | 204 |

The over-identification test rejects the model: J = 5,065 on 4 degrees of freedom (the same
fit with the share at the best price held at 0: J = 47,536 on 5). The intervals above are
therefore those of the best-fitting parameters of a model the data reject, not estimates of
true values. The fit matches the depth (51,000 lots) and comes closer on the touch's share
(0.57 against 0.50), but it buys the book's shape with the price's behaviour: the mid's variance
at 1 s is 7.3 ticks² per second against 149, order-flow imbalance explains none of the mid's
changes (R² 0.0002 against 0.37), the next level is too close (1.5 against 3.9 ticks), aggressive
orders arrive at a third of the data's rate and their signs stay correlated for longer (0.57
against 0.28 at lag 10). A reading found after the results and not tested: in this model a
variance near the data's widens the spread and the gaps, because the noise trader's orders do not
follow the fundamental value, so the fit lowers the variance to keep the book's shape.

**Validation on the six held-out days** (twenty runs, seeds 3200 to 3219, the eight checks and
tolerances above): four of eight pass, as before, but not the same four. The depth profile, the
total depth, the share of samples with a next level, and the share of wide spreads pass (0.09 %
against 2.4 %, inside the tolerance only because that tolerance is twice the large difference
between training and test days); the next-level gap, the order-flow imbalance R² and both
variances fail (variance ratios 0.06 and 0.05). On the training days two of eight pass. The
model with the jointly fitted values is not added as a configuration of the simulator.

## Sources

1. J.-P. Bouchaud, M. Mézard, M. Potters, "Statistical properties of stock order books: empirical
   results and models", Quantitative Finance 2 (2002) 251–256, arXiv:cond-mat/0203511.
2. R. Cont, A. Kukanov, S. Stoikov, "The price impact of order book events", Journal of
   Financial Econometrics 12 (2014) 47–88, arXiv:1011.6402.
3. M. D. Gould, M. A. Porter, S. Williams, M. McDonald, D. J. Fenn, S. D. Howison, "Limit order
   books", arXiv:1012.0349.
4. A. Chakraborti, I. Muni Toke, M. Patriarca, F. Abergel, "Econophysics: empirical facts and
   agent-based models", arXiv:0909.1974.
