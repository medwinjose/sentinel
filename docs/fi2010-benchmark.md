# FI-2010 prediction benchmark

FI-2010 is a public limit-order-book dataset: ten trading days (1–14 June 2010) of five
Nasdaq Nordic stocks, as 144 normalised features per order-book event, with three-class labels
(up, stationary, down) of the mean mid-price change over the next k = 1, 2, 3, 5 and 10 events.
It is published by Ntakaris, Magris, Kanniainen, Gabbouj and Iosifidis
("Benchmark dataset for mid-price forecasting of limit order book data with machine learning
methods", Journal of Forecasting, 2018; arXiv 1705.03233) on Fairdata
(dataset 73eb48d7-4dbc-4a10-a52a-da745b47a649) under the
[Creative Commons Attribution 4.0](https://creativecommons.org/licenses/by/4.0/) licence. The
files are not redistributed here; the committed files hold only counts and metrics derived from
them.

This page compares five classifiers with the dataset paper's ridge regression on the paper's
own protocol, and reports a property of the published labels that decides how the results can
be read.

**Main finding.** In the published files a label mostly records a mid-price change that the
current and earlier samples already show, not one that lies ahead. Every model here beats the
paper's ridge regression, and a network that reads the last 100 samples reaches a macro F1 of
about 0.75 at every horizon, but none of this is evidence that the next moves can be forecast.
On [targets built to lie after every input](#targets-that-lie-after-every-input), the models rank
the direction of the next moves better than chance (AUC 0.62 to 0.70), and at the shortest
horizon classify worse than carrying the last move on. Some of the dataset's features also look
one sample ahead, so a naive forward target leaks.

## Protocol

The z-score, no-auction files and the paper's anchored folds are used: fold d trains on days
1 … d and tests on day d + 1 (9 folds; 394 337 samples in all). For each fold, horizon and
model, the settings are chosen on a validation day (day d, fitted on days 1 … d − 1; in fold 1
the last fifth of each stock's first day, after a gap of 10 samples), the chosen model is
refitted on the whole training file and scored once on the test day. The metric is the
unweighted mean over the three classes of per-class F1 ("macro F1"), with accuracy, precision
and recall beside it; mean and SD over the nine folds, as in the paper.

| Model | Inputs | Settings tried |
|---|---|---|
| Ridge regression (the paper's: targets ±1, largest output) | one sample, 144 features | λ ∈ {10⁻⁴, 10⁻², 1, 10², 10⁴} |
| Multinomial logistic regression | one sample | C ∈ {10⁻³, 10⁻², 10⁻¹, 1} |
| Gradient-boosted trees (histogram, 300 rounds) | one sample | learning rate {0.05, 0.1} × leaves {15, 63} |
| One-hidden-layer network (30 epochs) | one sample | hidden units {32, 128} × L2 {10⁻⁴, 10⁻²} |
| Convolutional and recurrent network on the GPU (two 1-D convolutions of 32 channels, kernel 4, an LSTM of 64 units) | the last 100 samples of the same stock and day | epochs ≤ 20 by validation loss |

The specification, the settings and the pass criteria were written before the data were
opened. Every model's result is one trial of the registry of the signal-research tools; the 20
comparisons with ridge regression are one-sided paired t-tests over the nine folds with Holm's
correction.

### Days and stocks are recovered from the files

The files carry no day or stock column, and the training files are not in time order across
stocks: each lists the five stocks one after another, each stock's days in order, and each fold
is z-scored on its own training file. Fold d's training file is fold d − 1's training file
followed, stock by stock, by fold d − 1's test file, under one affine change of scale per
feature. Merging the two earlier files into each training file under that change of scale
assigns every training sample to its day and stock with no ambiguous sample (largest relative
difference of a matched value 4.4·10⁻⁷). Day 10 is in no later file: its five stock blocks are
found by an ordered split on the 20 price features, a rule that recovers all 32 known
boundaries of test days 2–9 exactly. Counts by fold, stock and day:
[`docs/evidence/fi2010-layout.json`](evidence/fi2010-layout.json).

## Results

Macro F1 on the test days, mean ± SD over the nine folds:

| Model | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Ridge regression | 0.300 ± 0.013 | 0.393 ± 0.015 | 0.402 ± 0.021 | 0.437 ± 0.018 | 0.378 ± 0.036 |
| Logistic regression | 0.318 ± 0.015 | 0.405 ± 0.016 | 0.411 ± 0.021 | 0.438 ± 0.017 | 0.394 ± 0.034 |
| Boosted trees | 0.518 ± 0.014 | 0.644 ± 0.013 | 0.604 ± 0.017 | 0.553 ± 0.026 | 0.478 ± 0.050 |
| Network, one sample | 0.424 ± 0.019 | 0.483 ± 0.022 | 0.482 ± 0.016 | 0.473 ± 0.016 | 0.438 ± 0.020 |
| Network, last 100 samples | 0.751 ± 0.045 | 0.723 ± 0.066 | 0.757 ± 0.066 | 0.767 ± 0.078 | 0.753 ± 0.105 |

Difference to ridge regression in macro F1 (95 % t interval over the nine folds):

| Model | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Logistic regression | +0.018 [0.015, 0.021] | +0.013 [0.011, 0.014] | +0.010 [0.007, 0.012] | +0.001 [−0.001, 0.003] | +0.016 [0.011, 0.021] |
| Boosted trees | +0.218 [0.206, 0.229] | +0.251 [0.239, 0.264] | +0.203 [0.184, 0.221] | +0.116 [0.097, 0.135] | +0.100 [0.065, 0.135] |
| Network, one sample | +0.124 [0.108, 0.140] | +0.090 [0.071, 0.109] | +0.081 [0.062, 0.099] | +0.035 [0.026, 0.045] | +0.060 [0.042, 0.078] |
| Network, last 100 samples | +0.451 [0.414, 0.488] | +0.330 [0.277, 0.383] | +0.356 [0.300, 0.412] | +0.330 [0.269, 0.391] | +0.375 [0.291, 0.459] |

19 of the 20 differences are positive after Holm's correction, each in 9 of 9 folds; logistic
regression at k = 5 is not. Accuracy, precision, recall, the chosen settings per fold and every
fold's confusion matrix are in [`docs/evidence/fi2010.json`](evidence/fi2010.json).

**Checks.** No test sample's features (to six significant digits) equal a training sample's of
the same fold. Each of the four single-sample models refitted on labels shuffled within each
(stock, day) block scores below the real fit in mean at every horizon and in all 45 fold-horizon
pairs. The sequence network stopped after an epoch and restarted in a separate process ends
with the same validation losses, the same chosen epochs and the same test predictions (same
SHA-256) as an uninterrupted run; training is deterministic on this GPU. The one-sample network
stops at its 30-epoch cap in every fit, as specified.

**The paper's ridge regression is not reproduced under the metric fixed here.** Our ridge
regression is within 0.03 of the paper's Table 7 at one horizon of five (0.300 against 0.410 at
k = 1). Computed from the same confusion matrices, the harmonic mean of the class-averaged
precision and recall gives 0.415, 0.455, 0.442, 0.443 and 0.429 against the paper's 0.410,
0.440, 0.433, 0.427 and 0.416, within 0.016 at every horizon: the paper most likely reports
that quantity. This was found after the results; the main metric stays the mean of per-class
F1. The paper's one-hidden-layer network (SLFN) has 0.327 to 0.459 in its own metric.

### What the labels record

Taking the mid as the mean of the level-1 ask and bid features within each stock block, the
sign of an up or down label is compared with the mid change its definition describes, read
forward (the mean mid of the next k samples against this one) and moved back by k samples (the
mean mid of the last k samples, this one included, against the one k samples back). Share of
agreement, mean over the nine test files:

| | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Forward (the stated definition) | 0.537 | 0.666 | 0.608 | 0.582 | 0.576 |
| Moved back by k samples | 0.794 | 0.688 | 0.759 | 0.832 | 0.896 |

At k = 1, counting only non-zero changes, an up or down label has the sign of the change from
the previous sample into the current one in 97.5–98.3 % of cases (test files 1, 5 and 9), and a
stationary label has an unchanged previous mid in 99.1–99.5 %. The prices show that the samples
run forward in time (next section), so the labels sit at the end of their horizon. The move a
label records is largely visible in the current and earlier samples, which a sequence model sees
directly and single-sample models see in part through the time-derivative features. The results
above are therefore results on the benchmark as published, not evidence of forecasting.

## Targets that lie after every input

The published labels mostly record past moves, so the same models were run again on targets
built from the prices themselves. The specification and criteria were written before any fit;
the features, days and folds are those of the first run, so this is a second look at them.

### The features look one sample ahead

The dataset's decimal-precision files hold the prices divided by a power of ten: level-1 quotes
are whole ticks in every sample, with equal label rows and an exact affine match to the z-scored
rows in all 18 fold files. They show two things.

- **The samples run forward in time.** Between consecutive days of a stock, the last mid of one
  day is nearer to the first mid of the next than the reverse reading would give in 31 of 40
  cases (summed gaps 869 against 2 027 ticks).
- **The time-derivative features contain the move into the next sample.** The derivative of the
  best ask is non-zero in 99.9 % of the cases in which the ask changes from sample i to i + 1,
  and has the sign of that change in 97.4 %. For the changes before and after that one it is
  non-zero in about 30 %.

So a label read forward from sample i, the obvious repair, would leak its first step. What
sample i shows ends at the prices of sample i + 1, and the target starts there: the mean mid of
samples i + 2 … i + 1 + k against the mid of sample i + 1, up or down if the relative change is
at least 2·10⁻⁵ (the paper's 0.002 read as a percentage; read as a fraction it would leave
almost every sample stationary), stationary otherwise. Targets never cross a stock or a day, and
the last k + 1 samples of a day have none. In the first fold the gap before the validation part
is 20 samples, so that no fitting target reaches it.

| | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Up / stationary / down | 0.112 / 0.778 / 0.110 | 0.184 / 0.636 / 0.180 | 0.237 / 0.533 / 0.231 | 0.307 / 0.396 / 0.297 | 0.380 / 0.254 / 0.366 |
| Mean absolute change when it moved, ticks | 0.78 | 0.61 | 0.57 | 0.57 | 0.68 |

The median spread is 3 ticks, several times the moves to be forecast.

### Results on these targets

Two trivial forecasts are the bar: the training majority class, and the last known move (from
sample i to i + 1) carried on. *Direction AUC* is the probability that the model ranks an up
above a down, among samples that moved; the last known move is read in its better direction,
which is a reversal (its own AUC is 0.42 to 0.49). Mean ± SD over the nine folds.

Macro F1:

| Model | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Majority class | 0.291 ± 0.007 | 0.257 ± 0.014 | 0.228 ± 0.019 | 0.184 ± 0.027 | 0.185 ± 0.012 |
| Last known move | 0.352 ± 0.010 | 0.346 ± 0.011 | 0.336 ± 0.013 | 0.310 ± 0.017 | 0.267 ± 0.020 |
| Ridge regression | 0.294 ± 0.008 | 0.275 ± 0.013 | 0.297 ± 0.021 | 0.406 ± 0.018 | 0.376 ± 0.037 |
| Logistic regression | 0.298 ± 0.007 | 0.284 ± 0.013 | 0.316 ± 0.022 | 0.410 ± 0.016 | 0.386 ± 0.035 |
| Boosted trees | 0.319 ± 0.007 | 0.391 ± 0.018 | 0.445 ± 0.015 | 0.465 ± 0.028 | 0.441 ± 0.042 |
| Network, one sample | 0.310 ± 0.009 | 0.331 ± 0.015 | 0.382 ± 0.019 | 0.424 ± 0.012 | 0.412 ± 0.024 |
| Network, last 100 samples | 0.295 ± 0.008 | 0.314 ± 0.034 | 0.399 ± 0.026 | 0.451 ± 0.017 | 0.455 ± 0.033 |

Direction AUC:

| Model | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Last known move | 0.424 ± 0.015 | 0.438 ± 0.015 | 0.451 ± 0.015 | 0.468 ± 0.015 | 0.487 ± 0.015 |
| Ridge regression | 0.644 ± 0.013 | 0.642 ± 0.013 | 0.638 ± 0.014 | 0.634 ± 0.014 | 0.629 ± 0.017 |
| Logistic regression | 0.644 ± 0.013 | 0.643 ± 0.012 | 0.639 ± 0.013 | 0.635 ± 0.013 | 0.629 ± 0.015 |
| Boosted trees | 0.703 ± 0.014 | 0.702 ± 0.017 | 0.701 ± 0.015 | 0.689 ± 0.012 | 0.676 ± 0.012 |
| Network, one sample | 0.642 ± 0.019 | 0.644 ± 0.016 | 0.643 ± 0.015 | 0.642 ± 0.013 | 0.633 ± 0.015 |
| Network, last 100 samples | 0.634 ± 0.036 | 0.641 ± 0.033 | 0.641 ± 0.030 | 0.628 ± 0.026 | 0.622 ± 0.025 |

Macro F1 minus the better trivial forecast of the same fold (95 % t interval over folds):

| Model | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Ridge regression | −0.058 [−0.063, −0.052] (not supported) | −0.071 [−0.074, −0.067] (not supported) | −0.038 [−0.049, −0.027] (not supported) | +0.096 [0.076, 0.115] | +0.109 [0.067, 0.150] |
| Logistic regression | −0.054 [−0.059, −0.050] (not supported) | −0.062 [−0.065, −0.058] (not supported) | −0.020 [−0.032, −0.008] (not supported) | +0.100 [0.082, 0.118] | +0.119 [0.079, 0.158] |
| Boosted trees | −0.033 [−0.038, −0.027] (not supported) | +0.045 [0.030, 0.060] | +0.110 [0.095, 0.125] | +0.155 [0.130, 0.179] | +0.173 [0.134, 0.212] |
| Network, one sample | −0.042 [−0.048, −0.036] (not supported) | −0.015 [−0.022, −0.008] (not supported) | +0.047 [0.039, 0.054] | +0.114 [0.097, 0.131] | +0.144 [0.113, 0.176] |
| Network, last 100 samples | −0.057 [−0.064, −0.050] (not supported) | −0.032 [−0.059, −0.005] (not supported) | +0.064 [0.044, 0.084] | +0.141 [0.124, 0.158] | +0.188 [0.158, 0.218] |

Direction AUC minus the last known move's:

| Model | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Ridge regression | +0.068 [0.055, 0.081] | +0.080 [0.068, 0.093] | +0.089 [0.076, 0.103] | +0.102 [0.089, 0.114] | +0.113 [0.100, 0.127] |
| Logistic regression | +0.068 [0.055, 0.081] | +0.081 [0.069, 0.093] | +0.090 [0.077, 0.103] | +0.102 [0.090, 0.115] | +0.114 [0.100, 0.127] |
| Boosted trees | +0.127 [0.119, 0.135] | +0.141 [0.131, 0.150] | +0.152 [0.141, 0.164] | +0.157 [0.147, 0.166] | +0.161 [0.151, 0.171] |
| Network, one sample | +0.065 [0.051, 0.080] | +0.082 [0.071, 0.094] | +0.094 [0.082, 0.107] | +0.110 [0.099, 0.121] | +0.117 [0.105, 0.130] |
| Network, last 100 samples | +0.058 [0.030, 0.085] | +0.079 [0.057, 0.101] | +0.092 [0.071, 0.113] | +0.096 [0.076, 0.116] | +0.106 [0.089, 0.123] |

One-sided paired t-tests over the nine folds, Holm's correction over all 50.

- **The direction of the next moves can be ranked better than by the last move** by every model
  at every horizon (25 of 25). Boosted trees are best, 0.68 to 0.70; the network that reads 100
  samples, far ahead on the published labels, is behind them here.
- **As classifiers the models are weak.** 14 of 25 macro F1 comparisons are supported. At k = 1,
  where 78 % of samples do not move, every model scores below simply carrying the last move on,
  and accuracy is no higher than that of always saying "stationary" (0.774). The best macro F1 is
  0.465, against 0.77 on the published labels.
- **No profit follows.** The moves average 0.6 to 0.8 ticks against a median spread of 3.

Against ridge regression 19 of 20 macro F1 differences are positive after Holm's correction (the
sequence network at k = 1 is not). Refitted on labels shuffled within each stock and day, each
single-sample model loses in all 45 fold-horizon pairs, and its direction AUC averages 0.497 to
0.500.

### How much a target from sample i leaks

| Trees, macro F1 (direction AUC) | k = 1 | k = 2 | k = 3 | k = 5 | k = 10 |
|---|---|---|---|---|---|
| Target from sample i, all features | 0.956 (0.997) | 0.762 (0.934) | 0.668 (0.889) | 0.583 (0.834) | 0.505 (0.775) |
| Target from sample i, only the 84 rows without time derivatives | 0.322 (0.700) | 0.394 (0.697) | 0.423 (0.698) | 0.415 (0.688) | 0.385 (0.675) |
| Target from sample i + 1, all features (the main run) | 0.319 (0.703) | 0.391 (0.702) | 0.445 (0.701) | 0.465 (0.689) | 0.441 (0.676) |

With the target one sample earlier and every feature, trees appear to forecast the next move
almost perfectly at k = 1. Without the time derivatives and intensities the same target gives
the modest numbers of the main run. A forecasting result on this dataset that uses all 144
features needs the one-sample gap.

All metrics by fold: [`docs/evidence/fi2010-forward.json`](evidence/fi2010-forward.json).

## Reproduce

Download `BenchmarkDatasets.zip` from the Fairdata page (a browser download), check its
SHA-256 (`cea93692a270724fa91e8f124da641db727d757e5e0f0bb85067709e9932f664`), and extract
`BenchmarkDatasets/NoAuction/1.NoAuction_Zscore/*/*.txt` into
`data/raw/fi2010/zscore_noauction/`. Then, with the optional extras `ml` and `deep`:

```
python -m sentinel_analysis.empirical.fi2010 convert --raw data/raw/fi2010/zscore_noauction --npy data/processed/fi2010/npy
python -m sentinel_analysis.empirical.fi2010 layout --npy data/processed/fi2010/npy --out docs/evidence/fi2010-layout.json --cache data/processed/fi2010/layout.npz
python -m sentinel_analysis.empirical.fi2010_benchmark run --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz --work data/processed/fi2010/jobs --workers 3
python -m sentinel_analysis.empirical.fi2010_deep run --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz --work data/processed/fi2010/deep
python -m sentinel_analysis.empirical.fi2010_benchmark analyse --npy data/processed/fi2010/npy --work data/processed/fi2010/jobs --deep data/processed/fi2010/deep --layout data/processed/fi2010/layout.npz --out docs/evidence/fi2010.json
```

For the targets after every input, also extract the two files
`BenchmarkDatasets/NoAuction/3.NoAuction_DecPre/*/T*_Dst_NoAuction_DecPre_CF_9.txt` into
`data/raw/fi2010/decpre_noauction/`:

```
python -m sentinel_analysis.empirical.fi2010_forward convert --raw data/raw/fi2010/decpre_noauction --out data/processed/fi2010/prices.npz
python -m sentinel_analysis.empirical.fi2010_forward run --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz --prices data/processed/fi2010/prices.npz --work data/processed/fi2010/forward --workers 3
python -m sentinel_analysis.empirical.fi2010_forward deep --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz --prices data/processed/fi2010/prices.npz --work data/processed/fi2010/forward
python -m sentinel_analysis.empirical.fi2010_forward analyse --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz --prices data/processed/fi2010/prices.npz --work data/processed/fi2010/forward --out docs/evidence/fi2010-forward.json
```

On one laptop (Intel i5-12450HX, NVIDIA RTX 3050 6 GB Laptop GPU, PyTorch 2.14.1 with CUDA
12.6) the single-sample models took 2 h 27 min on three worker processes and the sequence
network 2 h 47 min on the GPU; on the targets after every input, 2 h 21 min and 1 h 55 min. Both runs resume after a stop: each finished job is a file, and
the network saves a checkpoint after every epoch.

## Limits

- The models read normalised features, and no cost model or strategy was run on this dataset.
- The targets after every input are a second look at the same days and features, and the bar is
  the last known move, not a book-imbalance rule. The one-sample look-ahead is measured from the
  files; how the features were computed is not documented there.
- The first fold's validation is the last fifth of each stock's first day; each fold's z-score
  uses all of its training days, the validation day included (features only).
- Day 10's stock blocks are inferred, by a rule checked on the eight days whose blocks are known.
- The convolutions of the sequence network are written as a linear map of four consecutive
  steps, the same arithmetic as a 1-D convolution: cuDNN's deterministic convolution algorithms
  were 50 times slower on this GPU.
- No trained weights are published.
