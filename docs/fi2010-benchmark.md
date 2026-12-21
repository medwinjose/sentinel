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
stationary label has an unchanged previous mid in 99.1–99.5 %. Either the labels sit at the end
of their horizon or the samples run backwards in time; the files cannot tell which. In both
cases the move a label records is largely visible in the current and earlier samples, which a
sequence model sees directly and single-sample models see in part through the time-derivative
features. The results above are therefore results on the benchmark as published, not
evidence of forecasting. A version of the benchmark whose targets lie wholly after every input
is planned, as a separate specification.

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

On one laptop (Intel i5-12450HX, NVIDIA RTX 3050 6 GB Laptop GPU, PyTorch 2.14.1 with CUDA
12.6) the single-sample models took 2 h 27 min on three worker processes and the sequence
network 2 h 47 min on the GPU. Both runs resume after a stop: each finished job is a file, and
the network saves a checkpoint after every epoch.

## Limits

- The features are normalised and carry no prices or depth in ticks, so no micro-price, cost
  model or strategy result is possible on this dataset.
- The first fold's validation is the last fifth of each stock's first day; each fold's z-score
  uses all of its training days, the validation day included (features only).
- Day 10's stock blocks are inferred, by a rule checked on the eight days whose blocks are known.
- The convolutions of the sequence network are written as a linear map of four consecutive
  steps, the same arithmetic as a 1-D convolution: cuDNN's deterministic convolution algorithms
  were 50 times slower on this GPU.
- No trained weights are published.
