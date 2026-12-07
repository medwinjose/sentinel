# Empirical microstructure: order-flow imbalance, price impact, fill intensity, the micro-price and volatility

Estimates on twelve days of Deribit BTC-PERPETUAL level-2 data (the first day of each month,
2025-12-01 to 2026-11-01), rebuilt by the [market-data pipeline](data-pipeline.md). Real market
data, not simulation. Every estimate, model and split below was written down before the
estimation, except where a paragraph is marked exploratory, and each is reported whatever it
showed. Only derived statistics are published; the
raw data stay local under the provider's licence.

```
python -m sentinel_analysis.empirical.microstructure \
    --processed data/processed/tardis/deribit --out docs/evidence/microstructure.json
```

The output, [`docs/evidence/microstructure.json`](evidence/microstructure.json), holds every
number on this page; two runs give byte-identical files (22 s on one laptop). The estimators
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
python -m sentinel_analysis.empirical.microprice     --processed data/processed/tardis/deribit --out docs/evidence/microprice.json
python -m sentinel_analysis.empirical.plot_microprice     --json docs/evidence/microprice.json --out docs/figures/microprice.svg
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
| 10 s | 505,846 | 767 | 0.14 % [0.12, 0.16] | −3.2 % [−9.8, 0.4] | 0.19 % [−0.34, 0.67] |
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

One instrument on one exchange, twelve non-consecutive days. The OFI, imbalance and micro-price
results describe the best quotes only (the pipeline stores no deeper levels). The fill-intensity
estimate ignores queue position: a quote at a level that an order reaches may still be behind
other orders.
