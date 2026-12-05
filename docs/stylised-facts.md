# Book shape and stylised facts

How the simulated book and mid-price compare with regularities reported for real limit order
books. The simulator is not calibrated to data, so this is a check of the model's shape, not a
claim about any market. All figures are simulation output.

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
lifetimes, which are not estimated from data. Calibrating them to licensed market data is
planned.

## Sources

1. J.-P. Bouchaud, M. Mézard, M. Potters, "Statistical properties of stock order books: empirical
   results and models", Quantitative Finance 2 (2002) 251–256, arXiv:cond-mat/0203511.
2. R. Cont, A. Kukanov, S. Stoikov, "The price impact of order book events", Journal of
   Financial Econometrics 12 (2014) 47–88, arXiv:1011.6402.
3. M. D. Gould, M. A. Porter, S. Williams, M. McDonald, D. J. Fenn, S. D. Howison, "Limit order
   books", arXiv:1012.0349.
4. A. Chakraborti, I. Muni Toke, M. Patriarca, F. Abergel, "Econophysics: empirical facts and
   agent-based models", arXiv:0909.1974.
