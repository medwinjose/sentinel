# Signal research with control of the whole search

`analysis/sentinel_analysis/empirical/signals.py` tests every signal tried, records each trial,
and corrects for the number of trials, so that a signal that looks good is not just the best of
many tries. Results are statements about prediction under the stated costs, not claims that any
strategy is profitable. Data: the Deribit BTC-PERPETUAL touch of the twelve first-of-month days
of [data-pipeline.md](data-pipeline.md); derived statistics only are published.

```
cd analysis
python -m sentinel_analysis.empirical.signals --checks --out ../docs/evidence/signals-checks.json
python -m sentinel_analysis.empirical.signals --processed ../data/processed/tardis/deribit \
    --out ../docs/evidence/signals.json
```

## Method

- **Trials.** Each of the 13 order-book features of [empirical-microstructure.md](empirical-microstructure.md) at each
  horizon (1, 10 and 60 s) is one trial: 39 in all, every one recorded in a registry that is
  written to the result file. Features are computed from rows received strictly before each
  start time (tested in `test_prediction.py`).
- **Purged, embargoed folds.** On the six training days, each day is a test fold in turn. A
  training sample is removed if its label (the mid change over [s, s + h]) overlaps the test
  labels of any run of test samples, or if it starts within 60 s after such a run (the
  embargo). The forecast on a test fold is β̂·x, with β̂ fitted on the remaining training rows.
- **Predictive test.** The Spearman correlation of forecast and outcome over all out-of-fold
  samples (information coefficient, IC), its standard error from a bootstrap over 30-minute
  blocks, and a one-sided test of IC > 0; Holm and Benjamini–Hochberg at 5 % over the 39 trials.
  A mean of per-block correlations was the first choice and was replaced before any real data
  was used: with overlapping labels a block holds few independent outcomes, and centring
  within blocks biases that statistic below 0 (found on simulated data).
- **Costs and strategy.** For each trial, a position of one lot in the direction of the forecast
  every h seconds, held h seconds; half the spread at the start is paid for each lot traded;
  turnover is lots traded per position, and capacity the median touch size on the side traded.
- **Strategy-level control.** Net results summed over 30-minute blocks; the trial with the
  highest training-day Sharpe ratio is selected, and judged by the deflated Sharpe ratio
  (Bailey and López de Prado, 2014; N = 39 treated as independent, which makes it conservative)
  and by the probability of backtest overfitting from combinatorially symmetric
  cross-validation with 16 parts (Bailey, Borwein, López de Prado and Zhu, 2015).
- **Test days.** Each trial is refitted on all training days and scored once on the six test
  days. Those days have judged earlier analyses of this data, so these results are a second
  look at them.

## Checks on simulated data (run before the real data)

| Check | Result |
|---|---|
| A forecaster that copies the labels of neighbouring samples, with overlapping 60 s labels | IC above 0.5 without purging in 20 of 20 runs; with purging and the embargo, an interval wholly above 0 in 1 of 20 (limit 2) |
| 40 pure-noise signals, 200 runs | Any rejection in 5.0 % of runs by Benjamini–Hochberg and by Holm (limit 8.1 %) |
| 4 true signals (IC 0.05) among 40 | Mean false-discovery proportion 6.3 % (limit 8.1 %); all four found in every run |
| Deflated Sharpe ratio against the paper's example | 0.900, 0.9505 and 0.9505, as the paper reports |
| Probability of backtest overfitting, 20 strategies, 100 runs | 0.49 when all are noise; 0.003 when one has a block Sharpe ratio of 0.3 |

A first criterion for the purging check, an interval containing 0 in each of 20 runs, would
fail by chance about two times in three even for a correct method; it failed and is recorded
as failed, and the bound on false wins above was written before its run.

## Results on the data

- **Predictive.** Holm rejects 29 of the 39 nulls and Benjamini–Hochberg 32. The book-state
  features are the strongest: the weighted-mid adjustment, the imbalance and the micro-price
  have an IC of about 0.29–0.31 at 1 and 10 s and 0.15 at 60 s on the training days; the
  order-flow imbalance over the last second has 0.22 at 1 s, falling to 0.07 at 60 s. The
  spread and the time since the last mid change predict nothing at any horizon.
- **Test days (second look).** 30 of the 32 discoveries keep an interval above 0, with lower
  ICs (the weighted-mid adjustment at 1 s: 0.22 against 0.31); the recent mid variance does
  not.
- **Strategy.** The selected trial is the weighted-mid adjustment at 10 s: block Sharpe ratio
  1.62 over 288 blocks, deflated Sharpe ratio above 0.9999, probability of backtest
  overfitting 0.000 over 12,870 combinations. After half the spread it gains 7.45 ticks per
  position on the training days and 3.33 on the test days. **It breaks even at a fee of
  0.67 bp of the price per lot traded on the training days and 0.32 bp on the test days**, and
  it trades at the touch quoted at the start time with no latency and no queue, so the gain
  does not survive realistic execution; the result says that these signals predict the mid,
  not that trading them pays.

Files: `docs/evidence/signals.json` (every trial, the corrections, the strategies, the
selection), `docs/evidence/signals-checks.json`.

## Limits

- The trials share data and are correlated; the corrections treat them as 39 separate tests
  (conservative for the deflated Sharpe ratio and Holm, valid for Benjamini–Hochberg under
  positive dependence).
- Signals are the existing features, one at a time; combinations of features are
  [empirical-microstructure.md](empirical-microstructure.md)'s models and are not part of this search.
- No fee, latency, queue position or market impact is modelled; fills are at the touch.
