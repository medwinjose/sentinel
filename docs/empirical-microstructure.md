# Empirical microstructure: order flow, price impact, the micro-price, volatility and the clustering and impact of orders

Estimates on twelve days of Deribit BTC-PERPETUAL level-2 data (the first day of each month,
2025-12-01 to 2026-11-01), rebuilt by the [market-data pipeline](data-pipeline.md). Two parts use
other days, and say so: the forecast of the next day's variance and the last check of the touch
model. Real market data, not simulation. Every estimate, model and split below was written down before the
estimation, except where a paragraph is marked exploratory, and each is reported whatever it
showed. Only derived statistics are published; the
raw data stay local under the provider's licence.

```
python -m sentinel_analysis.empirical.microstructure \
    --processed data/processed/tardis/deribit --out docs/evidence/microstructure.json
```

The output, [`docs/evidence/microstructure.json`](evidence/microstructure.json), holds the
numbers of the first four sections, and each later section names its own command and file; two
runs give byte-identical files (22 s on one laptop). The estimators
are tested on hand-made and synthetic data with known answers (`analysis/tests/test_microstructure.py`).

## Conventions

- Prices in ticks (0.5 USD), sizes in USD notional (Deribit's unit for this contract), time in
  receive order.
- A clock interval counts only if it lies inside one segment of the rebuilt book (a segment
  starts at each snapshot, that is after each outage of the collector): 1,026,254 one-second
  and 102,469 ten-second intervals.
- **Train** = the first six days (2025-12 to 2026-05), **test** = the last six (2026-06 to
  2026-11). Models are fitted on train and evaluated on test, never the other way.
- 95 % confidence intervals by moving-block bootstrap with 30-minute blocks (1,000 resamples).

## Order-flow imbalance and price impact

Order-flow imbalance (OFI) at the best quotes, as defined by Cont, Kukanov and Stoikov (2014),
summed over each interval, against the mid-price change over the same interval (OLS):

| Model | Δ | Slope (train) | R² train | R² test (out of sample) |
|---|---|---|---|---|
| ΔP = α + β·OFI | 1 s | 38.3 ticks per million USD [35.5, 41.4] | 0.367 | 0.196 [0.131, 0.251] |
| ΔP = α + β·OFI | 10 s | 40.2 ticks per million USD [37.0, 43.4] | 0.486 | 0.142 [−0.029, 0.281] |
| ΔP = α + c·OFI / D, D = touch depth at the interval's start | 1 s | 0.0059 ticks [0.0037, 0.0136] | 0.002 | 0.005 [0.002, 0.008] |
| ΔP = α + c·OFI / D, D = touch depth at the interval's start | 10 s | 0.00028 ticks [0.00009, 0.47] | 0.000 | 0.000 [0.000, 0.001] |

- OFI explains about a third of one-second mid changes in sample (0.12 to 0.45 by day) and a
  fifth out of sample. At 10 s the in-sample fit is higher (0.27 to 0.60 by day) but the
  out-of-sample interval includes zero. Part of the loss out of sample is the intercept, a drift
  of −0.015 ticks per second fitted on the train days.
- Scaling OFI by the touch depth at the start of the interval, as specified, fails: the touch is
  sometimes a few hundred USD (0.1 % quantile 105 USD against a median of 91,870 USD), so the
  ratio has extreme values (largest 37,932) that dominate the fit. Exploratory and not
  pre-specified: scaling by the mean touch depth over each 30-minute block, closer to Cont,
  Kukanov and Stoikov's window average, gives R² 0.43 in sample and 0.11 [0.05, 0.18] out of
  sample, below the unscaled model.

## Book imbalance and the next mid move

At each valid second, the imbalance I = (qb − qa)/(qb + qa) of the touch, against the direction
of the next mid change within 60 s (about 10 % of seconds have none and are dropped). Logistic
regression on train: P(up) = σ(0.064 + 1.206·I), standard error of the slope 0.005.

| On the test days | Value |
|---|---|
| AUC | 0.673 [0.665, 0.681] |
| Accuracy | 0.630 [0.623, 0.637] |
| Log loss, model / constant up-rate | 0.648 / 0.693; improvement 0.045 [0.039, 0.050] nats |
| P(up) by train-set decile of I, lowest to highest | 0.28, 0.31, 0.35, 0.41, 0.47, 0.54, 0.61, 0.67, 0.72, 0.76 |

The imbalance of the touch predicts the direction of the next mid move out of sample, and the
relation is monotone across deciles.

## Fill intensity against distance

The Avellaneda-Stoikov model assumes that a quote at distance δ from the mid is reached by
market orders at rate λ(δ) = A·e^(−κδ). Estimated from the depth each aggressive order reaches
beyond the touch (k ticks; events with a one-tick spread before them, 84.6 % of all), with K
geometric so that P(K ≥ k) = e^(−κk):

| | Train fit | Test |
|---|---|---|
| κ (per tick) | 1.05 [0.94, 1.16] | 0.44 (own fit) |
| λ(½ tick), per side | 0.279 per second [0.257, 0.301] | |
| A | 0.471 per second [0.434, 0.517] | |
| χ² goodness of fit, k = 0 … 4, ≥ 5 | 157,244 (4 df), p < 10⁻¹⁰⁰ | 928,551 with the train fit |

**The exponential model is rejected.** 94.6 % of these orders stop at the touch (273,630 of
289,261 on train), against 65 % under the fit, and the rest have a heavy tail (8,478 reach five
ticks or more, against 1,530 expected). κ fitted on the test days alone is less than half the
train value. A single κ does not describe how far market orders reach on this market: the
touch is deep (median 91,870 USD) relative to most orders. The simulator's κ = 1 per tick
should not be read as calibrated by the train estimate. Counting events whose recorded touch
was already gone (2.6 % on train, 5.5 % on test) as k = 0 changes κ to 1.07.

## Intraday pattern and arrivals

Per UTC hour, means over the 12 days with bootstrap intervals over days (full table in the JSON):

- Realised variance of one-second mid changes ranges from 41 ticks²/s (09:00) to 206 ticks²/s
  (15:00), highest from 13:00 to 16:00 UTC, when US markets open. The simulator's σ² is
  1 tick²/s.
- Aggressive orders per second range from 0.41 to 1.18, in the same pattern.
- The spread is about one tick at every hour except where a few days dominate: at 09:00 its mean
  is 18.7 ticks [1.0, 54.2] because of one day (below).

**Constant-rate arrivals are rejected on every day.** In 5-minute bins fully inside the
rebuilt book, the variance of the aggressive-order count is 46 to 378 times its mean (231 to
285 bins per day); the index-of-dispersion test against a homogeneous Poisson process rejects
on all 12 days after Holm's correction at 5 %. The test does not separate clustering (Hawkes
excitation) from a baseline that varies over the day; both are present in the hourly profile.

## Micro-price and short-horizon prediction

```bash
python -m sentinel_analysis.empirical.microprice \
    --processed data/processed/tardis/deribit --out docs/evidence/microprice.json
python -m sentinel_analysis.empirical.plot_microprice \
    --json docs/evidence/microprice.json --out docs/figures/microprice.svg
```

**Method.** The micro-price follows Stoikov's method as given in his public notebook
(`sstoikov/microprice`): the state is the imbalance I = bid size / (bid size + ask size) in ten
buckets and the spread (1 or 2 ticks); each touch row is one step of a Markov chain; the
expected mid change over the next six mid moves, G*, is computed from the transitions without a
move, the moves of −1, −½, +½ and +1 tick, and the states the moves lead to, with the data
mirrored (bid and ask swapped). Moves larger than one tick are dropped, as in the method. The
bucket edges are deciles of the pooled values I and 1 − I, so the mirror of a bucket is exact.
Estimated on the six training days; a spread above two ticks gets no adjustment.

Four point forecasts of the mid change over h seconds are compared on the six test days, on a
1 s grid of start times whose window [s − h, s + h] lies inside one segment: the mid (no
change), the weighted mid ((I − ½) × spread), the micro-price (G* of the state) and a linear
forecast from the order-flow imbalance of the preceding h seconds (fitted on the training
days). Score: mean squared error; skill = 1 − MSE / MSE of the mid. Intervals: block bootstrap
with 30-minute blocks, 1,000 resamples. The comparison of the micro-price with each other
forecast at each horizon (9 tests) was fixed before the estimation, with Holm's correction at
5 %.

**The micro-price is smaller than the weighted mid.** At a one-tick spread its adjustment runs
from −0.20 to +0.20 ticks across the buckets, where the weighted mid's runs from −0.50 to +0.49;
at two ticks, −0.50 to +0.50 against −0.99 to +0.99 ([figure](figures/microprice.svg)). Of the
mid moves from states inside the state space on the training days, 71 % (168,072 of 236,332)
were larger than one tick and were dropped by the method: on this instrument the touch moves
mostly by several ticks at once.

| h | test intervals | variance of the change (ticks²) | skill, micro-price | skill, weighted mid | skill, OFI |
|---|---|---|---|---|---|
| 1 s | 507,844 | 64.7 | 0.47 % [0.43, 0.52] | −41 % [−120, 0.8] | 0.34 % [−0.29, 0.91] |
| 10 s | 505,846 | 767 | 0.13 % [0.12, 0.15] | −3.2 % [−9.8, 0.4] | 0.19 % [−0.34, 0.67] |
| 60 s | 495,033 | 4,787 | 0.03 % [0.03, 0.04] | −0.43 % [−1.5, 0.14] | −0.36 % [−0.80, 0.05] |

- **Micro-price against the mid: better at every horizon** (MSE lower by 0.31 ticks² [0.27,
  0.34] at 1 s, 1.03 [0.94, 1.13] at 10 s, 1.54 [1.34, 1.75] at 60 s; Holm rejects at each).
  The gain is a small share of the variance of the change, which large jumps dominate. The
  forecast's sign was right for 71 % of the 1 s intervals in which both it and the mid change
  were non-zero.
- **Micro-price against the weighted mid: no supported difference.** The weighted mid's mean
  error is larger (by 22 to 27 ticks² across horizons), but its errors come from the 2.2 % of
  intervals that start with a wide spread, where (I − ½) × spread is large; the intervals
  include zero (p = 0.20, 0.23, 0.29).
- **Micro-price against the OFI forecast: no supported difference** at any horizon (p = 0.67,
  0.85, 0.06).

**Exploratory, chosen after the comparison above was seen:** on the intervals that start with
a spread of one or two ticks (97.8 % of them), the weighted mid beats the micro-price at every
horizon: skill 1.26 % [1.15, 1.37] against 0.53 % at 1 s, 0.37 % against 0.14 % at 10 s,
0.09 % against 0.03 % at 60 s (differences in MSE 0.44 [0.39, 0.49], 1.64 [1.48, 1.79] and
2.47 [2.13, 2.81] ticks²). The micro-price as estimated here is too small an adjustment for this
book; the dropped multi-tick moves are a likely reason, not tested.

On simulated data in the tests, the micro-price overshoots at horizons shorter than the time the
next few moves take, since it forecasts the mid after six moves; on these data about half a mid
move occurs per second.

## Volatility under microstructure noise

```bash
python -m sentinel_analysis.empirical.volatility \
    --processed data/processed/tardis/deribit --out docs/evidence/volatility.json
python -m sentinel_analysis.empirical.plot_volatility \
    --json docs/evidence/volatility.json --out docs/figures/volatility-signature.svg
python -m sentinel_analysis.empirical.volatility --recovery docs/evidence/volatility-recovery.json
```

Both JSON files are byte-identical across runs (6 s and 18 s on one laptop).

**Method.** Each 30-minute clock block is cut at the segment boundaries of the rebuilt book;
the 664 pieces that are at least 300 s long with at least 20 mid changes cover 11.7 of the 12
days. Observations are the mid at each change (1,089,012 changes); calendar returns use the last
mid before each whole second. Every estimate below is a quadratic variation (jumps included),
pooled over pieces as a rate in ticks² per second, with block-bootstrap intervals (30-minute
blocks, 1,000 resamples). Estimators:

- realised variance at sampling intervals of 1 s to 600 s, averaged over all start offsets
  (the signature plot);
- the two-scales estimator with its small-sample adjustment (Zhang, Mykland and Aït-Sahalia,
  2005);
- a flat-top realised kernel with the Tukey-Hanning₂ kernel and the bandwidth rule
  H = 5.74 ζ √n, as implemented by Hautsch and Podolskij (2010) after Barndorff-Nielsen, Hansen,
  Lunde and Shephard; this is the primary estimate, fixed before the estimation;
- pre-averaging with g(x) = min(x, 1 − x) in its finite-sample form (Hautsch and Podolskij,
  2010), θ = 0.6;
- the noise variance from the first-order autocovariance of tick returns, which is −ω² under
  independent noise.

**Checks on simulated prices with a known integrated variance** (1,600 pieces of 30 minutes per
case, criteria written before the runs; results in
[`docs/evidence/volatility-recovery.json`](evidence/volatility-recovery.json), and
`analysis/tests/test_volatility.py` repeats the checks on fewer pieces). Mean relative error of
each estimator:

| Simulated case | Realised kernel | Pre-averaging | Two-scales | All changes | 1 s |
|---|---|---|---|---|---|
| No noise, 0.5 observations per second | −0.4 % | −0.4 % | −0.5 % | −0.1 % | −0.2 % |
| Independent noise (ω² = 4 ticks²), half-tick rounding | +0.3 % | +0.3 % | −0.1 % | +20.3 % | +8.8 % |
| Stale quotes (each quote moves 30 % of the way to the price), rounding | −2.1 % | −5.1 % | −57.6 % | −82.2 % | −61.9 % |
| Variance rising from 20 to 200 ticks²/s, independent noise | +0.4 % | +0.4 % | −0.1 % | +14.8 % | +6.4 % |

Pre-averaging missed its pre-set ±5 % criterion with stale quotes by 0.08 points; the two-scales
estimator assumes independent noise and is not valid with stale quotes. The autocovariance
estimate of the noise variance was within 5 % with independent noise and negative with stale
quotes.

**Results** ([figure](figures/volatility-signature.svg)):

| Estimate | ticks² per second |
|---|---|
| Realised kernel (primary) | 131.4 [115.2, 150.4] |
| Realised kernel, bandwidth × 2 and × 4 | 142.8 [125.5, 163.2], 149.9 [131.6, 171.9] |
| Pre-averaging, θ = 0.6 (0.4, 0.8) | 119.5 [104.1, 138.2] (109.2, 126.4) |
| Two-scales | 63.1 [55.1, 73.0] |
| Realised variance at 1 s, 60 s, 300 s | 108.3 [94.5, 125.8], 145.6 [127.2, 168.0], 157.0 [131.7, 189.9] |
| Realised variance over every mid change | 50.4 [43.1, 59.1] |

- **The signature plot rises:** realised variance at 1 s is 0.69 [0.64, 0.74] of that at 300 s.
  Mid returns are positively autocorrelated (first-order autocorrelation of tick returns
  +0.125 [0.091, 0.158]), the opposite of what independent noise produces, and the
  autocovariance estimate of the noise variance is negative (−5.9 ticks²). The mid behaves like
  the stale-quote case, not like an efficient price plus independent noise, so no noise
  variance is reported.
- **The primary estimate is 131 ticks² per second**, an annualised volatility of 43 %
  [40, 46] at the mean mid of 74,922 USD (the market trades every day:
  √(rate × 86,400 × 365) × 0.5 USD / mid). It rises with the kernel's bandwidth toward the
  sparse-sampling level (146 to 157 ticks²/s at 60 to 300 s): the dependence in the mid lasts
  longer than the bandwidth rule allows (median 39 changes, about 36 s). Read 131 as a lower value;
  these data put the rate between about 130 and 157 ticks² per second. The two-scales estimate
  is far lower, as with stale quotes in simulation.
- **By day** the rate ranges from 11.7 (2026-08-01) to 364 ticks² per second (2025-12-01), 15 % to
  66 % annualised. On the first eight days the ratio of 1 s to 300 s realised variance is 0.42 to
  0.73; on the last four it is 0.84 to 1.06. Exploratory and not explained.
- **By UTC hour** (mean over days; descriptive, as the pattern was already seen above): lowest at
  11:00 (48.7 [30.6, 67.6]), highest from 13:00 to 16:00 (196 to 249), when US markets open.
- The market maker's σ² of 1 tick² per second is 0.8 % of the primary estimate. The simulator's
  tick is not this market's tick, so this says only that the simulated fundamental is far calmer
  per tick than this market.
- Removing the one piece whose median spread exceeds ten ticks (the sparse hour of 2026-10-01)
  leaves the estimates unchanged (131.6).

## Forecasting the next half hour's variance

```bash
python -m sentinel_analysis.empirical.volatility_forecast --recovery docs/evidence/volatility-forecast-recovery.json
python -m sentinel_analysis.empirical.volatility_forecast \
    --processed data/processed/tardis/deribit --out docs/evidence/volatility-forecast.json
```

**Method.** The target is the realised variance of the mid over the next 30-minute clock block,
from overlapping 60 s returns. The days are a month apart, so there is no daily or weekly lag:
the heterogeneous autoregression (HAR; Corsi 2009) is used within the day, a regression of the
log variance on the logs of the last block and of the means of the last 4 and 8 blocks (2 and
4 hours). Variants add a jump term (realised over bipower variation), replace the last block's
variance by its upward and downward semivariances (Patton and Sheppard 2015), or add a daily
pattern. Benchmarks: the last block's value, the training mean, and a GARCH(1,1) on 60 s
returns. Every model is fitted once on the six training days (205 forecasts) and judged on the
six test days (129).

The primary loss is QLIKE, RV/h − log(RV/h) − 1, which like the squared error keeps the ranking
of forecasts under an unbiased noisy measure of variance (Patton 2011). Six comparisons were
fixed before the estimation, with Holm's correction at 5 %. Their test takes the day as the
unit, a t test on six daily means, because forecast errors share a level within a day: on
simulated losses with such a level the Diebold-Mariano test rejected a true null in 24 % of
1,000 sets at a nominal 5 %, and the day test in 6 %. The other checks on simulated data also
passed (coefficients of a known HAR, bipower variation with and without a jump, GARCH
persistence, and a model confidence set that kept both best models in 94 % of 300 sets).

**Results** on the test days:

| Forecast | QLIKE | Squared error (10³ ticks⁴/s²) | In the 90 % confidence set (QLIKE / squared error) |
|---|---|---|---|
| HAR | 0.332 | 5.11 | yes / yes |
| HAR with semivariances | 0.335 | 4.95 | yes / yes |
| HAR with jumps | 0.353 | 4.95 | yes / yes |
| HAR with a daily pattern | 0.379 | 5.42 | yes / yes |
| Last value | 0.432 | 6.96 | yes / no |
| GARCH(1,1) | 0.448 | 6.93 | yes / no |
| Training mean | 1.283 | 28.26 | no / no |

| Comparison (QLIKE, mean of six daily differences) | Difference | Days lower | p | Rejected |
|---|---|---|---|---|
| HAR − last value | −0.096 [−0.138, −0.055] | 6 of 6 | 0.002 | yes |
| HAR − training mean | −0.779 [−1.685, 0.128] | 6 of 6 | 0.078 | no |
| HAR − GARCH | −0.106 [−0.285, 0.073] | 4 of 6 | 0.188 | no |
| With jumps − HAR | 0.018 [−0.024, 0.060] | 1 of 6 | 0.323 | no |
| With semivariances − HAR | 0.003 [−0.008, 0.015] | 2 of 6 | 0.494 | no |
| With a daily pattern − HAR | 0.044 [−0.011, 0.099] | 1 of 6 | 0.094 | no |

- **One of the six comparisons is supported:** averaging over the last hours forecasts better
  than repeating the last half hour. An advantage over GARCH is not shown, and jumps,
  semivariances and the daily pattern do not help.
- The training mean is far worse on average (the training days had three times the variance of
  the test days, 211 against 64 ticks² per second) and worse on every day, but by such different
  amounts that six days do not reject equality.
- **A constant σ² is a poor input for a market maker here.** The simulator's standard value,
  1 tick² per second, has a QLIKE of 59.5, and the value estimated from the training days, 204,
  has 1.26, against 0.33 for the HAR.
- Six test days give little power, so "not shown" is not "equal". Of the 240 half hours after
  the first four hours of the test days, 129 could be forecast; the rest lack an unbroken book
  for at least 25 minutes or enough history, and two days contribute only 9 and 11.

## Forecasting the next day's variance

```bash
python -m sentinel_analysis.empirical.volatility_daily check --out docs/evidence/volatility-daily-recovery.json
python -m sentinel_analysis.empirical.volatility_daily extract --archives ARCHIVES --work SECONDS
python -m sentinel_analysis.empirical.volatility_daily analyse \
    --work SECONDS --out docs/evidence/volatility-daily.json
```

**Data.** The Deribit days are a month apart, so this part uses the trades of the bitcoin perpetual on
Hyperliquid from October 2025 to January 2026, from the data set of
[order-level.md](order-level.md#data) (Albers, Cucuringu, Howison and Shestopaloff,
[doi 10.5281/zenodo.18184441](https://doi.org/10.5281/zenodo.18184441), CC BY 4.0). Only time, price
and size are read. **The archive has no trades from 3 January 09:00 to 19 January 20:00 UTC**, and
shorter holes on other days: 96 of the 123 days have at least 90 % of their 5-minute returns and
count.

**Method.** The models, the loss and the five comparisons of the half-hour study, fixed before a
price was read: the realised variance of a day from overlapping 5-minute returns is forecast from the
last day and the means of the last 5 and 22 days (Corsi 2009), with jumps or semivariances as variants,
against the last value, the mean of the past and a GARCH(1,1) on daily returns. Every model is fitted
again each day on all earlier days. The test is that of Diebold and Mariano over days with the
small-sample correction of Harvey, Leybourne and Newbold, Holm at 5 %, and a finding also needs an
interval from blocks of five days. On simulated days with a known model the coefficients come back, the
test rejects a true null in 5.3 % of 1,000 sets (6.9 % with errors that depend on each other), and the
confidence set holds the best models in 94 % of 300.

**Results: too few days to show anything.** The first forecast needs 52 days of history, and after the
January hole no window of 22 days is full enough, so 29 forecasts are left (5 December to 2 January)
instead of the 70 the plan expected.

| Forecast | QLIKE | HAR less this one | p |
|---|---|---|---|
| GARCH(1,1) | 0.335 | +0.031 [−0.058, 0.094] | 0.42 |
| HAR | 0.366 | | |
| HAR with jumps | 0.379 | −0.013 [−0.024, −0.001] | 0.047 |
| HAR with semivariances | 0.393 | −0.027 [−0.045, 0.005] | 0.068 |
| Mean of the past | 0.435 | −0.069 [−0.142, −0.022] | 0.034 |
| Last value | 0.727 | −0.361 [−0.585, −0.083] | 0.015 |

- **None of the five comparisons passes Holm's correction**; the smallest p, against the last value, is
  0.015 and would need 0.010. The direction is that of the half-hour study: averages forecast better
  than the last value, and jumps and semivariances add nothing.
- The 90 % confidence set under QLIKE keeps GARCH, HAR and HAR with jumps. It leaves out the last value
  and, narrowly, the two others (0.092 where 0.1 is needed).
- The variance corresponds to a volatility of 50 % a year on average, from 12 % on the calmest day to
  159 % on the wildest.

## Clustering of aggressive orders: a multivariate Hawkes model

```bash
python -m sentinel_analysis.empirical.order_flow_hawkes \
    --processed data/processed/tardis/deribit --out docs/evidence/hawkes.json
python -m sentinel_analysis.empirical.plot_hawkes \
    --json docs/evidence/hawkes.json --out docs/figures/hawkes-branching.svg
python -m sentinel_analysis.empirical.order_flow_hawkes --recovery docs/evidence/hawkes-recovery.json
```

One run on one laptop (Intel i5-12450HX); the six-type fit alone took 75 minutes of one core. The commands need the licensed raw data locally; the JSON files hold the derived statistics.

**Model.** Events are aggressive orders (one event per order, as in the other sections), of two
types, buy and sell, timed by the exchange's clock; orders in the same millisecond are spread
evenly inside it with a fixed seed. The intensity of type i is

  λᵢ(t) = μᵢ(t) + Σⱼ Σₖ aᵢⱼₖ βₖ Σ_{tⱼ < t} e^(−βₖ (t − tⱼ)),

a baseline μ plus a sum of exponential kernels with time scales 1/βₖ fixed in advance at 10 ms,
100 ms, 1 s, 10 s and 100 s (nothing shorter than 10 ms is fitted: the clock's resolution is
1 ms). Nᵢⱼ = Σₖ aᵢⱼₖ is the expected number of type-i orders that one type-j order triggers, and
the branching ratio ρ, the spectral radius of N, is the share of orders that are triggered by
earlier orders rather than by the baseline (ρ < 1 for a stationary process). With fixed time
scales the log-likelihood is concave, and it is maximised with its analytic gradient. History
starts afresh at each segment of the rebuilt book, the first 300 s of a segment only feed the
history, and the likelihood is summed over 30-minute pieces inside segments, which are also the
units of the block bootstrap (1,000 resamples for the main model, 200 elsewhere).

Three baselines, each piecewise constant: a rate per day (B0), a day level times one hourly
shape shared by all days (B1), and a rate per day and UTC hour (B2). The main model is the one
with the lowest BIC on the training days. Models: Poisson (no kernel), self-excitation only, and
self- and cross-excitation.

**Checks on simulated data** (criteria written before any run;
[`docs/evidence/hawkes-recovery.json`](evidence/hawkes-recovery.json)). The simulated process has
the same five time scales, ρ = 0.548, an hourly pattern and day levels like the data, and is
rounded to the millisecond and spread exactly as the data are.

- On six simulated days (20 replications) with the shared hourly shape B1, the estimates are
  unbiased: ρ 0.544 (standard error 0.002) against 0.548, and each Nᵢⱼ within its criterion.
- On a simulated day with no excitation at all (20 replications), the per-day-and-hour baseline
  B2 finds ρ = 0.018 on average; a constant rate per day finds 0.93, reading the hourly pattern
  as excitation.
- **The bootstrap intervals of B2 on one day failed their criterion:** over 100 simulated days
  the 95 % interval covered the true ρ 60 times (88 required) and the self-excitation 42 and 45
  times; the cross-excitation was covered 96 and 95 times. Traced: a free rate for every hour
  absorbs most of the slowest (100 s) self-excitation, so B2 underestimates ρ by about 0.02 on
  one day (0.528 against 0.548, while a fit with the true baseline gives 0.545), and the
  bootstrap spread is about 15 % narrower than the spread over replications. The per-day figures
  below are this setting: read them as biased low by about 0.02, with intervals that are too
  narrow. Coverage on six days was not simulated.

**Results.** Training days (2025-12 to 2026-05): 351,158 orders in the likelihood over 140 hours;
test days (2026-06 to 2026-11): 331,937 over 132 hours.

| | ρ, training days | ρ, test days |
|---|---|---|
| Baseline per day and hour (B2, lowest BIC; main) | 0.853 [0.831, 0.861] | 0.852 [0.829, 0.865] |
| Day level × hourly shape (B1) | 0.888 [0.873, 0.899] | |
| Rate per day (B0) | 0.895 [0.885, 0.910] | |

- **About 85 % of aggressive orders follow from earlier orders.** The estimate is the same on
  the test days, with the exchange's receive time as the clock (0.853) and with a second seed for
  spreading orders within a millisecond (0.853). As predicted before the fit, a coarser baseline
  gives a higher ratio, because it reads changes of the rate as excitation; the size of that
  effect here is 0.04. Note the simulated bias above: the true value under this model is more
  likely above 0.853 than below it, and the interval is asymmetric for the same reason.
- **Self-excitation dominates.** Buy orders trigger buy orders (N = 0.848 [0.818, 0.856]) and
  sell orders sell orders (0.852 [0.826, 0.860]); on the training days each side triggers about
  0.003 orders of the other side (intervals 0.002 to 0.005). On the test days the cross terms are
  0.052 [0.042, 0.064] and 0.054 [0.044, 0.066] and the self terms 0.80; see the change across the year below.
- **The excitation spans every time scale.** Of the buy-to-buy mass of 0.848: 0.281 at 10 ms,
  0.148 at 100 ms, 0.047 at 1 s, 0.266 at 10 s and 0.106 at 100 s (sell side alike). The
  cross-excitation sits only at 10 and 100 ms. A model with two free time scales instead of the
  five fixed ones settles at 18 ms and 5.0 s and is worse by 15,447 in log-likelihood.
- **Out of sample** (kernels fitted on the training days, baseline re-fitted on the test days),
  the log-likelihood per order is −1.729 for the Poisson model, −0.329 with self-excitation and
  −0.321 with cross-excitation. Self-excitation adds 1.400 [1.314, 1.492] per order and
  cross-excitation 0.0072 [0.0063, 0.0082]; both differ from 0 after Holm's correction at 5 %.
- **Goodness of fit, descriptive.** Under a correct model the time-rescaled gaps between orders
  are independent and exponential with mean 1. Their mean is 0.998 to 1.007, the
  Kolmogorov-Smirnov distance from the exponential falls from 0.39 to 0.42 for the Poisson model
  to 0.04 to 0.06 in sample and 0.03 out of sample, and their lag-1 autocorrelation from 0.19 to
  0.09 in sample (0.02 to 0.04 out of sample). With 160,000 to 180,000 gaps per side any such distance
  is significant: the model is much closer to the data than a Poisson process, and not exact.
- **The change across the year (exploratory, labelled).** Fitted day by day (B2), ρ ranges from
  0.80 to 0.92 with no trend ([figure](figures/hawkes-branching.svg)). The cross terms do change:
  on 2026-09-01, 10-01 and 11-01 they are 0.09 to 0.23, against 0.00 to 0.03 on seven of the
  first eight days (0.05 and 0.09 on 2026-03-01). The same three days are where the book feed changed
  (7.8 to 10.8 rows of touch updates per aggressive order, against 32 to 81 before, and a 99th
  percentile of receive delay of 48 to 405 ms, against 11 to 34 ms), so the shift is not read as
  a change in the market.

**Limit orders at the touch (six types, one fit, no intervals).** With the book rebuilt from the
L2 feed, changes of the best bid and ask quantity give four more event types: additions at the
bid and at the ask, and decreases there not matched to an aggressive order within 20 ms
(cancellations). Decreases that could not be classified were 1.92 % on the training days, under
the 10 % limit set before the fit, so the extension was fitted (B2, five time scales, 660
parameters, every fourth 30-minute piece of the training days, 4.8 million events in the
likelihood). One fit takes most of an hour on this machine, so no bootstrap intervals were
computed for N and ρ; the figures below are point estimates.

- ρ = 0.945: with orders at the touch included, about 95 % of events follow from earlier events.
- An aggressive buy order is followed by about 1.50 additions at the bid and 0.47 at the ask; a
  sell order by 1.48 additions at the ask and 0.34 at the bid. Cancellations trigger additions on
  their own side (0.53 at the bid, 0.52 at the ask), additions trigger cancellations (0.28, 0.24),
  and each type excites itself (additions 0.44 and 0.45, cancellations 0.60 and 0.64, aggressive
  orders 0.75 and 0.78). Aggressive orders trigger few cancellations (0.06 at the bid after a
  buy, 0.07 at the ask after a sell), and orders at the touch trigger almost no aggressive
  orders (at most 0.005).
- Out of sample, the six-type model with excitation gains 0.675 [0.636, 0.720] in
  log-likelihood per event over the Poisson model with the same baseline.

What this model is not: a model of price moves (it describes when orders arrive, not where the
price goes), and not a fit of the simulator, whose standard arrival parameters are set by hand; a
configuration estimated from these data has a simpler kernel
([stylised-facts.md](stylised-facts.md#a-configuration-with-parameters-estimated-from-data)).

## Trade impact and its decay

```bash
python -m sentinel_analysis.empirical.impact \
    --processed data/processed/tardis/deribit --out docs/evidence/impact.json
python -m sentinel_analysis.empirical.impact --recovery --out docs/evidence/impact-recovery.json
python -m sentinel_analysis.empirical.plot_impact \
    --json docs/evidence/impact.json --out docs/figures/impact-response.svg
```

The estimate takes under a minute and two runs give byte-identical files; the checks on simulated
data take about three minutes.

**Definitions.** Time is counted in aggressive orders (event time), within one segment of the
rebuilt book; an order whose touch is stale is left out and starts a new run. The sign ε of an
order is +1 for a buy and −1 for a sell, taken from the taker side, and m is the mid before the
order, in ticks. Following Bouchaud, Gefen, Potters and Wyart (2004), Lillo and Farmer (2004) and
Taranto et al. (2016):

- sign autocorrelation C(ℓ) = ⟨ε_n ε_{n+ℓ}⟩ − ⟨ε⟩², and its exponent γ from a straight-line fit
  of log C on log ℓ for ℓ from 10 to 1,000;
- response R(ℓ) = ⟨(m_{n+ℓ} − m_n) ε_n⟩, the average signed mid change ℓ orders after an order;
- the propagator model m_{n+1} − m_n = G(1) ε_n + Σ_{k≥1} [G(k+1) − G(k)] ε_{n−k} + noise, in which
  each order moves the mid by G(ℓ) after ℓ orders. G is fitted by least squares with its
  increments constant on 15 bins of lags, which grow geometrically up to 999, and its decay
  exponent β is fitted on G as γ is on C.

Training days are the first six, test days the last six; intervals are block-bootstrap
percentiles over 30-minute pieces (1,000 resamples).

**Checks on simulated data** (criteria written before any run on real data;
[`docs/evidence/impact-recovery.json`](evidence/impact-recovery.json)). Signs from a model of
split orders (interleaved runs of one sign with Pareto lengths, exponent 1.5), mid changes from a
known decaying kernel plus noise; 100 samples of 300,000 orders.

- The binned kernel is unbiased in every bin, the fitted γ is within 0.05 of a fit on 10 million
  orders, and the 95 % intervals of G(1) and G(100) contained the true value 94 and 96 times.
- With a decaying kernel, the propagator predicted ten-order mid changes better than the no-decay
  model in all 100 samples.
- **The control without decay failed its criterion**: the interval of the out-of-sample
  difference contained 0 in 73 samples, 88 were required. Traced: when impact does not decay, the
  propagator's 14 extra coefficients cost precision out of sample, so the difference is negative
  in 89 of 100 samples (mean −0.00009 in R²) and the interval lies below 0 in 27. It lay above 0
  in none, also with the training sample resampled as well (24 below, none above): the test never
  wrongly favoured the propagator.

**Results.** 360,930 orders on the training days and 361,767 on the test days.

- **Order signs are persistent.** C(1) is 0.64 on the training days and 0.44 on the test days,
  and C decays slowly: γ = 0.50 [0.43, 0.58] on the training days and 0.47 [0.38, 0.72] on the
  test days, with C(100) = 0.042 [0.031, 0.054] on the test days. Buy orders tend to follow buy
  orders hundreds of orders apart, as reported for equity markets.
- **Impact grows very little with size.** By quintile of order size (training days), the mid moves
  3.2 to 5.7 ticks in the direction of the order, and R(1) grows as size^0.08 [0.07, 0.09]: a
  hundredfold larger order moves the mid about 1.4 times as far.
- **The impact of an order decays.** G is 4.7 ticks after one order, peaks at 5.4 after three, and
  falls to 2.7 [2.4, 2.9] after 100 and 1.2 after 1,000 orders; β = 0.28 [0.25, 0.32]. With
  γ = 0.50, 2β + γ = 1.06: close to the value 1 at which, in the model of Bouchaud et al., decay
  offsets the persistence of signs and the price neither trends nor reverts. The rise over the
  first two orders is not part of that model; the book's updates can arrive after the trades that
  caused them (see the data properties below), which would delay part of the response by an order
  or two.
- **Out of sample, decay matters only at long horizons.** Given the signs that actually occurred,
  the two models predict the mid change over the next order with R² 0.104 and 0.105 and over ten
  orders with 0.174 and 0.162; the differences, −0.0006 [−0.0057, 0.0042] and 0.011 [−0.015,
  0.039], are not significant. Over 100 orders the propagator is better by 0.73 [0.52, 0.98], but
  both R² are negative there (−0.14 for the propagator, −0.86 without decay): neither predicts the
  100-order mid change better than a forecast of no change, because the kernel fitted on the
  training days is larger than the response on the test days. The test passes after Holm's
  correction at that horizon only.
- **The response follows from the kernel and the signs** (figure, no criterion). The response on
  the test days is smaller than on the training days (R(100) 13.0 against 23.4 ticks), and so is
  the persistence of signs. Combining the training kernel with the test days' sign correlation
  predicts the test response within its interval from 20 orders on; at shorter lags it is too
  high by 1.1 to 2.1 ticks (4.6 against 3.0 at one order).

![Sign autocorrelation, response and propagator](figures/impact-response.svg)

What this model is not: a forecast. It describes how the mid responds to the orders that
occurred, given their signs, and its prediction over 100 orders is worse than predicting no
change. It is linear in the signs, with size entering only through the separate fit above.

## A benchmark of mid-price predictors

```bash
python -m sentinel_analysis.empirical.prediction \
    --processed data/processed/tardis/deribit --out docs/evidence/prediction.json
python -m sentinel_analysis.empirical.prediction --recovery --out docs/evidence/prediction-recovery.json
python -m sentinel_analysis.empirical.prediction_ml \
    --processed data/processed/tardis/deribit --out docs/evidence/prediction-nonlinear.json
python -m sentinel_analysis.empirical.prediction_ml \
    --recovery --out docs/evidence/prediction-nonlinear-recovery.json
python -m sentinel_analysis.empirical.plot_prediction \
    --json docs/evidence/prediction.json \
    --nonlinear docs/evidence/prediction-nonlinear.json --out docs/figures/prediction-skill.svg
```

The linear benchmark takes about two and a half minutes, the trees and the network about 25
minutes (they need the optional extra `ml`, `pip install -e ".[ml]"`, which installs
scikit-learn); two runs of each give byte-identical files.

**Design, fixed before any fit.** At whole-second start times s whose window [s − 60 s, s + h]
lies inside one segment, the target is the mid change over the next h seconds (h = 1, 10,
60), in ticks, and its direction where it is not zero. Every feature is computed from touch
rows received strictly before s (a test changes every later row and checks that no feature
moves): the imbalance, the spread, the weighted-mid adjustment, the micro-price adjustment of
the section above, the same micro-price without its one-tick drop rule (every mid change kept,
the mean change per state in place of the one-tick moves), the order-flow imbalance over the
last 1, 10 and 60 s, the logarithms of the touch sizes, the sum of squared mid changes over the
last 60 s, the last mid change and the logarithm of the time since it. The sets are ordered in
time: the first four days fit the models and both micro-prices, the next two choose the
penalty, and the last six (the test days of the other sections) are scored once, after the
chosen model is refitted on the first six days.

Models: the mid (no change), the weighted mid, both micro-prices, the linear order-flow
forecast of the section above, a ridge regression of the mid change on the standardised
features, and a ridge-penalised logistic regression of its direction; each penalty is chosen
from eight values by validation error. Gradient-boosted trees and a network with one hidden
layer are fitted in the same way; they are described in their own part below. Scores: skill in
mean squared error against no change, and the area under the ROC curve (AUC) for the
direction, each model's forecast taken as its score. Intervals: block bootstrap over 30-minute
blocks of the test days, 1,000 resamples. Two comparisons per horizon were fixed in advance,
with Holm's correction over all six: the ridge regression's MSE against the micro-price's, and
the logistic regression's AUC against the micro-price's.

**Checks on simulated data** (`prediction-recovery.json`): over 50 replications the mean
coefficients of the regression and of the logistic regression lie within three standard errors
of the truth; with a target of pure noise, the chosen model's skill interval lies above zero in
1 of 50 replications (contains zero in 41, lies below in 8: the fitted coefficients cost a
little out of sample).

**Skill in mean squared error** (test days):

| h | test starts | micro-price | micro-price, all moves | weighted mid | OFI | ridge |
|---|---|---|---|---|---|---|
| 1 s | 501,389 | 0.38 % [0.35, 0.42] | 0.98 % [0.13, 1.70] | −41.9 % [−122.7, 0.87] | 0.34 % [−0.26, 0.90] | 1.04 % [−3.58, 3.41] |
| 10 s | 500,417 | 0.11 % [0.10, 0.13] | 2.11 % [1.79, 2.46] | −3.21 % [−9.95, 0.41] | 0.17 % [−0.37, 0.65] | 0.55 % [−3.09, 2.76] |
| 60 s | 495,033 | 0.03 % [0.02, 0.03] | 0.56 % [0.46, 0.67] | −0.43 % [−1.52, 0.15] | −0.36 % [−0.77, −0.02] | −0.06 % [−1.50, 0.84] |

**Direction of the change, AUC** (test starts with a non-zero change):

| h | starts | micro-price | all moves | weighted mid | OFI | ridge | logistic |
|---|---|---|---|---|---|---|---|
| 1 s | 97,981 | 0.758 [0.739, 0.781] | 0.760 [0.740, 0.782] | 0.740 [0.718, 0.765] | 0.674 [0.658, 0.691] | 0.758 [0.737, 0.782] | 0.765 [0.744, 0.788] |
| 10 s | 305,048 | 0.655 [0.644, 0.669] | 0.656 [0.644, 0.669] | 0.652 [0.641, 0.667] | 0.590 [0.581, 0.600] | 0.657 [0.645, 0.671] | 0.657 [0.645, 0.671] |
| 60 s | 439,530 | 0.575 [0.567, 0.584] | 0.575 [0.567, 0.584] | 0.575 [0.566, 0.584] | 0.519 [0.510, 0.528] | 0.574 [0.565, 0.583] | 0.575 [0.567, 0.584] |

![Skill and AUC of the predictors](figures/prediction-skill.svg)

- **Ridge regression against the micro-price, in MSE: no supported difference** at any horizon
  (differences −0.42 ticks² [−2.05, 2.34] at 1 s, −3.4 [−20.2, 23.7] at 10 s, +4.0 [−37.7,
  75.1] at 60 s; p = 0.73, 0.78, 0.89). The regression's error is far more variable than the
  micro-price's: at 1 s, shuffling the spread or the weighted-mid adjustment raises its test
  MSE by 9.2 % and 8.8 %, so it leans on two features that are large in the 2.2 % of starts
  with a wide spread, where the weighted mid also fails.
- **Logistic regression against the micro-price, in AUC: higher at 1 s and 10 s** (by 0.0063
  [0.0051, 0.0076] and 0.0019 [0.0012, 0.0026]; Holm rejects both), **no difference at 60 s**
  (−0.00001 [−0.0015, 0.0014]). The gains are small: every predictor built on the imbalance
  ranks the direction about equally well, and the order-flow imbalance alone ranks it worse.
  The logistic regression's log-loss is 0.598, 0.658 and 0.685 at 1, 10 and 60 s, against
  0.693 for the share of up moves.
- **Descriptive, not among the pre-registered comparisons:** the micro-price without the drop
  rule has a skill interval above zero at every horizon and a higher skill than the original
  (2.11 % against 0.11 % at 10 s). Its adjustment is much larger: from −4.46 to +4.46 ticks at
  a one-tick spread, against −0.16 to +0.16. This supports the reason suggested in the section
  above (the dropped multi-tick moves make the original adjustment too small), without a test
  of it.

The micro-price here is fitted on four days, not six, and its start times need a 60 s
look-back, so its skill differs slightly from the section above (0.38 % against 0.47 % at 1 s).

### Gradient-boosted trees and a network

**Design, fixed before any fit** (after the linear results above were known, before any tree or
network was fitted). Same features, sets and scoring. Trees: scikit-learn's histogram gradient
boosting, a regressor for the mid change and a classifier for its direction, with the learning
rate (0.05, 0.1), the number of leaves (15, 63) and the number of trees (100, 300) chosen on the
validation days; at least 100 rows per leaf; no early stopping, because scikit-learn's would draw
its stopping set at random from the fitting rows. Network: one hidden layer of ReLU units, Adam,
50 epochs, with the width (16, 64) and the L2 penalty (10⁻⁴, 10⁻²) chosen on validation; features
standardised on the fitting rows. Twelve comparisons were fixed in advance, a family of their own
with Holm's correction over the twelve (the six linear comparisons above are not re-opened): at
each horizon, each regressor's MSE and each classifier's AUC against the micro-price's.

**Checks on simulated data** (`prediction-nonlinear-recovery.json`): with a target
sin(2x₁) + x₂x₃ plus noise, both regressors beat the ridge regression out of sample in 20 of 20
replications, and both classifiers beat the logistic regression in 20 of 20; with a target of pure
noise, no skill interval of either model lies above zero in 50 replications (they lie below zero
in 46 and 50).

| h | tree, MSE skill | network, MSE skill | tree classifier, AUC | network classifier, AUC | logistic, AUC |
|---|---|---|---|---|---|
| 1 s | −0.01 % [−2.54, 2.33] | −110.8 % [−298.8, 2.88] | 0.788 [0.769, 0.810] | 0.786 [0.767, 0.808] | 0.765 |
| 10 s | 2.34 % [1.67, 3.06] | −15.6 % [−48.2, 2.12] | 0.678 [0.665, 0.691] | 0.676 [0.663, 0.690] | 0.657 |
| 60 s | −0.40 % [−1.10, 0.28] | −1.15 % [−2.49, −0.19] | 0.583 [0.574, 0.592] | 0.583 [0.574, 0.593] | 0.575 |

The figure above shows them too; in its AUC panel each family is shown by its classifier.

- **Direction: both classifiers rank it better than the micro-price at every horizon** (Holm
  rejects all six): the trees by 0.030 [0.026, 0.034], 0.022 [0.020, 0.025] and 0.0075 [0.0038,
  0.0112] in AUC at 1, 10 and 60 s, the network by 0.028 [0.025, 0.032], 0.021 [0.018, 0.023]
  and 0.0083 [0.0051, 0.0115]. Both also rank it better than the logistic regression
  (descriptive: by 0.024 and 0.022 at 1 s). Their log-loss is 0.558 (trees) and 0.554 (network)
  at 1 s, against 0.598 for the logistic regression and 0.693 for the share of up moves. These
  are the largest gains in the benchmark, and they show that the direction depends on the
  features in a way no linear score captures.
- **Size: only the trees at 10 s beat the micro-price in MSE** (by 17.1 ticks² [12.3, 22.3]; Holm
  rejects), with a skill of 2.3 %, about the all-moves micro-price's (2.1 %). Elsewhere no
  regressor has a supported advantage. The network's regression is worse than predicting no
  change at every horizon. At 60 s its difference from the micro-price has a percentile interval
  above zero ([10.4, 120.3] ticks²) while the normal test gives p = 0.052, so Holm does not reject
  it; the interval is the better description here.
- **Why the network's regression fails at 1 s** (traced after the results, not part of the
  design): refitted with its chosen setting, it predicts moves larger than 10 ticks on 1.5 % of
  the test starts, mostly with a spread above two ticks. Those rows carry 58 % of its squared
  error but only 9 % of the squared mid change. On the 97.8 % of starts with a spread of one or
  two ticks its mean squared error is 57.3 ticks², against 59.3 for no change. It is the failure
  of the ridge regression and the weighted mid above, larger.
- The chosen trees are mostly the smallest in the grid (learning rate 0.05, 15 leaves, 100
  trees). For the networks, 20 of the 30 fits reached the 50-epoch limit before their training
  loss had settled. Shuffling one feature raises the trees' test MSE by at most 1.4 % (the squared
  mid changes over the last 60 s at 1 s; the imbalance, by 1.0 %, at 10 s).

What this benchmark is not: a trading signal. The skills are fractions of a percent of the
variance of the mid change, measured on one instrument over six days; no cost, latency or queue
position enters, and a predictor that ranks the direction well can still lose money once the
spread is paid.

## A queue-reactive model of the touch

```bash
python -m sentinel_analysis.empirical.queue_reactive --recovery --out docs/evidence/queue-reactive-recovery.json
python -m sentinel_analysis.empirical.queue_reactive \
    --processed data/processed/tardis/deribit --out docs/evidence/queue-reactive.json
python -m sentinel_analysis.empirical.plot_queue_reactive \
    --json docs/evidence/queue-reactive.json --out docs/figures/queue-reactive.svg
```

The real-data run takes about three minutes on four workers and the recovery check about two;
the simulations are seeded per segment, so results do not depend on the number of workers.

The queue-reactive model of Huang, Lehalle and Rosenbaum (arXiv:1312.0563) treats the order
book as a Markov jump process in which the arrival rates of limit orders, cancellations and
market orders at a queue depend on the queue's own size and the size of the queue opposite. It
is fitted here to the touch only, because the pipeline stores no deeper levels; that is a
deviation from the paper, which models three queues a side.

**Method, fixed before the estimation.** Sizes are counted in units of the average event size
(AES: the mean size of insertions, cancellations and market orders at the touch on the training
days, 7,272 USD). Each change of a touch between consecutive book updates is an insertion (size
up), a market order (size down, with an aggressive order of the hitting side in the same
exchange millisecond and of at least that size), or a cancellation (size down otherwise); a
touch that empties moves the price, and the new touch's distance and size are drawn from those
observed after emptying; an insertion inside a spread of two ticks or more opens a new touch
at an observed distance and size. Rates are the maximum-likelihood estimates, events divided by
time spent, in cells of (touch size 1 to 50 units, opposite touch small, usual or large, spread
one tick or wider), bid and ask pooled. The model is simulated over the same segments as the
data and its output read by the same statistics code. Two versions were compared: jumps of one
unit, as in the paper, and jumps drawn from the observed size changes; the version passing more
criteria on the training days is the main one (one-unit jumps).

**The estimator recovers known rates.** On data simulated from rates fitted to the training
days, 99.3 % of the 410 cells with at least 1,000 events are recovered within 5 %, the 95 %
Poisson intervals cover the true rate in 95.5 % of 600 cells, and 99.99 % of simulated events
are classified correctly. One rule was changed after a first recovery run, before any
real-data validation: a size decrease within 20 ms of a market order but not in its millisecond
was first counted as a market order, which inflated market-order rates by up to 70 %; it now
counts as a cancellation (the other rule is reported as a sensitivity).

**Held out, the model fails.** Statistics of the model simulated over the test days' segments
against the test days (95 % block-bootstrap intervals for the data; criteria fixed beforehand):

| Statistic | Data, test days | One-unit model | Criterion | Holds |
|---|---|---|---|---|
| Touch-size distribution, distance to the data (training to test days: 0.069) | — | 0.157 | ≤ 0.137 | No |
| Time with a spread of two ticks or more | 2.4 % [1.3, 4.2] | 0.28 % | ratio 0.5 to 2 | No |
| OFI R² at 1 s | 0.262 [0.237, 0.288] | 0.077 | within 0.10 | No |
| Mid variance at 1 s, ticks²/s | 64.9 [55.3, 74.6] | 23.0 | ratio 0.5 to 2 | No |
| Mid variance at 60 s, ticks²/s | 80.0 [69.8, 90.7] | 22.9 | ratio 0.5 to 2 | No |
| Response to an aggressive order R(1), ticks | 3.02 [2.88, 3.17] | 0.87 | ratio 0.67 to 1.5 | No |
| Sign autocorrelation at lag 10 | 0.137 [0.117, 0.158] | 0.038 | reported only | — |

The model with observed jump sizes matches the touch-size distribution (distance 0.136) and
fails the rest by more; its touch grows without bound. At every touch size from one to twelve
units, insertions arrive faster than cancellations and market orders together (at one unit,
5.3 against 4.3 and 0.6 per second): the fitted touch tends to grow, so it empties, and the price
moves, too rarely. A Markov model of the touch alone, driven by its own events, gives about a
third of the mid's variance and of its response to an aggressive order. The paper also needs a
source of price moves from outside the queues; here the deeper queues are not modelled either.
The model has no memory of order signs, so the persistence of aggressive-order signs is absent,
as expected. A version for the simulator is not written: the method required the model to pass
on the test days first.

For comparison, the simulator's agent model in its standard configuration (20 runs, 71 simulated
hours, its own ticks; seeds 3000 to 3019) has a spread of two ticks or more 45 % of the time,
an OFI R² of 0.089 at 1 s, and a mid variance that falls from 4.3 ticks²/s at 1 s to 1.2 at
60 s: its mid reverts within a minute, while the data's variance rises with the interval.

![Touch intensities and held-out validation](figures/queue-reactive.svg)

### A second model: joint moves and memory

The model above treats the two sides separately, moves a queue one unit at a time and remembers
nothing. On three training days, rows in which both quotes change price carry 10 to 35 % of the
squared mid changes, and successive mid moves have the same sign in 77 to 83 % of cases. In the
second model one event is one change of the best quotes, both sides together. Its rate depends on
both touch sizes (6 classes each), the spread (5 classes), the sign of the last mid move and
whether that move is less than a second old, and its outcome (price changes, sizes, the
aggressive order behind it) is drawn from the changes observed in the same state.

```bash
python -m sentinel_analysis.empirical.touch_transitions --recovery \
    --processed data/processed/tardis/deribit --out docs/evidence/touch-transitions-recovery.json
python -m sentinel_analysis.empirical.touch_transitions \
    --processed data/processed/tardis/deribit --out docs/evidence/touch-transitions.json
```

On simulated data its rates come back within 5 % in 96.6 % of the 178 states with at least 1,000
events, the 95 % intervals cover the truth in 91.7 % of 252 states, and 99.7 % of aggressive
orders are matched to their row (a first run failed this last check, which led to a correction of
the orders' sizes). The criteria and their limits on the held-out days are those of the first
model. The held-out days had already judged the first model, so this is a second look at them.

| Statistic | Limit | First model | Second model, training days | Second model, test days |
|---|---|---|---|---|
| Touch-size distribution (total variation) | 0.137 (0.10 on training days) | 0.157 | 0.095 | 0.106 |
| Wide-spread share, model / data | 0.5 to 2 | 0.12 | 0.99 | **0.17** |
| OFI R² at 1 s, difference | ± 0.10 | −0.186 | **−0.116** | −0.010 |
| Mid variance at 1 s, ratio | 0.5 to 2 | 0.35 | 0.90 | **2.001** |
| Mid variance at 60 s, ratio | 0.5 to 2 | 0.29 | 0.87 | **2.18** |
| Response to an aggressive order, ratio | 0.67 to 1.5 | 0.29 | 1.03 | **1.507** |

**The second model fails on the test days:** it meets two of the five criteria (bold: outside the
limit; the two variances count as one). It describes the training days it was estimated on, apart from the variance that order-flow
imbalance explains, but the market changed: the test days have 2.3 to 2.6 times less variance
and 5.6 times more time at a wide spread. The training data themselves, taken as the model, fail
three of the five criteria. Neither model reproduces the persistence of order signs
(autocorrelation at lag 10 of 0.01, 0.14 in the data).

As a secondary result, the same model estimated on the three days before each test day (a window
chosen on the training days) meets all five criteria: 0.062, 0.57, −0.039, 0.97 and 1.04, 1.20.
This is not a validation: the choice to re-estimate was made after the test days' statistics were
known, and its windows hold earlier test days. It needed a check on days not used before.

**On six days that no model or choice had used** (the first of 2025-07 to 2025-11 and of
2026-12), both versions fail. The days, the two versions and the limits were fixed before the
files were downloaded, and each version was judged once:

```bash
python -m sentinel_analysis.empirical.touch_transitions \
    --processed data/processed/tardis/deribit --unseen data/processed/tardis/deribit-unseen \
    --out docs/evidence/touch-transitions-unseen.json
```

| Statistic | Limit | Estimated on the training days, six unseen days | Estimated on the three days before, 2025-10, 2025-11 and 2026-12 |
|---|---|---|---|
| Touch-size distribution (total variation) | 0.137 | **0.162** | 0.071 |
| Wide-spread share, model / data | 0.5 to 2 | **3.28** | **16.2** |
| OFI R² at 1 s, difference | ± 0.10 | **−0.137** | 0.037 |
| Mid variance at 1 s, ratio | 0.5 to 2 | 1.44 | 1.43 |
| Mid variance at 60 s, ratio | 0.5 to 2 | 1.08 | 1.88 |
| Response to an aggressive order, ratio | 0.67 to 1.5 | **1.90** | **2.92** |
| Criteria met | | 1 of 5 | 3 of 5 |

Re-estimating on recent days therefore does not validate the model: its five of five on the
test days did not repeat. The statistics differ strongly between single days (variance at 1 s
from 29 to 192 ticks² per second, median touch size from 58,000 to 412,000 USD).

## Data properties found here

- **Trades inside the recorded spread.** 9.3 % of aggressive orders (66,878 of 722,697) print
  at a price strictly inside the touch recorded just before them (0.5 % to 17.4 % by day). The
  trades and the book arrive on separate channels; an order placed inside the spread and taken
  at once can be received as a trade before its book update. Any analysis that conditions on
  the touch at the time of a trade inherits this.
- **A sparse hour.** On 2026-10-01 from 09:00 to 10:00 UTC the rebuilt touch has a spread above
  ten ticks in 3,521 of its seconds (median 230 ticks) while only 162 aggressive orders arrive,
  35 of them inside the recorded spread: book updates were missing without a gap long enough to
  be flagged.

## What these estimates are not

Apart from the forecast of the next day's variance, one instrument on one exchange, on twelve
non-consecutive days and, for the touch model, six more. The OFI, imbalance and micro-price
results describe the best quotes only (the pipeline stores no deeper levels). The fill-intensity
estimate ignores queue position: a quote at a level that an order reaches may still be behind
other orders.
