# Empirical microstructure: order-flow imbalance, price impact and fill intensity

Estimates on twelve days of Deribit BTC-PERPETUAL level-2 data (the first day of each month,
2025-12-01 to 2026-11-01), rebuilt by the [market-data pipeline](data-pipeline.md). Real market
data, not simulation. Every estimate, model and split below was written down before the
estimation, and each is reported whatever it showed. Only derived statistics are published; the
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

One instrument on one exchange, twelve non-consecutive days. The OFI and imbalance results
describe the best quotes only (the pipeline stores no deeper levels). The fill-intensity
estimate ignores queue position: a quote at a level that an order reaches may still be behind
other orders.
