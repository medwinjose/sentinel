# Quoting strategies on the backtester

Four ways of quoting Deribit BTC-PERPETUAL are compared on the level-2 backtester of
[backtester.md](backtester.md), with the P&L attribution of [execution-metrics.md](execution-metrics.md).
Parameters are chosen on the six training days; the six test days have judged earlier analyses
of the same data, so the comparison on them is a second look. The results describe these rules
under the stated fill model, latency and fees; they are not a claim that any strategy is
profitable, and none of the four was.

```
cargo build --release -p sentinel-backtest -p sentinel-agents
cd analysis
python -m sentinel_analysis.market_making --raw ../data/raw/tardis/deribit \
    --out ../docs/evidence/market-making.json
python -m sentinel_analysis.market_making --simulation \
    --out ../docs/evidence/market-making-simulation.json
```

## Strategies

Both model-based rules quote at distances linear in inventory: the bid at f − (h + q·w) and
the ask at f + (h − q·w), rounded outward to the 0.5 USD grid, with q the position in lots of
100 contracts and f the fair value. They differ in how the half-spread h and the skew per lot w
follow from the inputs.

| | Rule | h and w (ticks) |
|---|---|---|
| S0 | Join the best bid and ask (the backtester's example) | — |
| S1 | Avellaneda–Stoikov with a constant risk horizon H = 1 s | w = γσ²H, h = w/2 + ln(1 + γ/k)/γ |
| S2 | Guéant–Lehalle–Fernandez-Tapia approximation (their section 4) | w = √(σ²γ/(2kA) · (1 + γ/k)^(1 + k/γ)), h = ln(1 + γ/k)/γ + w/2 |
| S3 | S2 with the fair value moved towards the weighted mid | f = mid + β·(weighted mid − mid) |

S0, S1 and S2 use the mid as fair value. Inputs come from the training days: σ² = 182.8
ticks²/s (mean realised kernel, [empirical-microstructure.md](empirical-microstructure.md)),
k = 1.048 per tick and A = 0.471 per second (the fill-intensity fit, whose exponential form the
data reject). Quotes are post-only, kept at or behind the touch, and a side is not quoted if a
fill could take the position beyond 10 lots, counting every order still live, cancels in flight
included. Grids: γ ∈ {0.001, 0.003, 0.01, 0.03, 0.1} for S1 and S2, β ∈ {0.5, 1} for S3; the
value with the highest mean daily P&L on the training days is kept.

Main setting: the proportional cancel model, 10 ms latency, no fees, P&L in BTC marked at each
day's last mid (equal to the attribution total).

## Results

| | Training days, P&L per day | Test days, P&L per day | Test days, quantity per day | Loss per unit traded (test) |
|---|---|---|---|---|
| S0 join the touch | −0.00565 BTC (−427 USD) | −0.00372 BTC (−267 USD) | 3.04 M contracts | −0.89 bp |
| S1 A-S, γ 0.1 | −0.00205 (−156) | −0.00103 (−74) | 0.94 M | −0.79 bp |
| S2 GLFT, γ 0.1 | −0.00310 (−235) | −0.00175 (−126) | 1.54 M | −0.82 bp |
| S3 GLFT + weighted mid, β 1 | −0.00302 (−229) | −0.00169 (−122) | 1.50 M | −0.82 bp |

- **Every strategy loses on every day**, training and test, in every setting tried. Adverse
  selection exceeds spread capture for all four (test days: 0.00301, 0.00110, 0.00174 and 0.00169
  BTC a day of adverse selection against −0.00002, 0.00024, 0.00030 and 0.00031 of spread
  capture).
- On the test days, paired over the six days with Holm's correction, S2 loses less than S0 by
  0.00197 BTC a day [0.00065, 0.00328], S1 less than S0 by 0.00269 [0.00092, 0.00445], and S3 less
  than S2 by 0.000059 [0.000002, 0.000115]; each holds on all six days.
- **They lose less mainly by trading less**: a third to a half of S0's quantity, with far smaller
  inventory (time-weighted variance 4,499 to 14,190 contracts² against 406,679). Per unit traded
  they are only slightly better than S0, and the weighted mid changes the loss per unit by
  0.002 bp.
- In both families the best γ is the largest in the grid: the losses fall steadily as the
  quotes widen, so the limit of the rule is not to quote.

Sensitivity on the test days: the cancel models move the P&L by under 6 %; with no latency every
strategy loses less and trades less; a maker rebate of 0.25 bp or a fee of 0.5 bp (hypothetical
values, not the exchange's schedule) shifts the losses without making any day positive.

In the simulator (uncalibrated, labelled simulation; spoofer removed, trust modifier off, 20
seeds, γ scaled to the same skew per lot) the ranking is reversed: its market maker loses most
with the widest quotes (−2,789 to −6,069 ticks × lots per run). Its book is thin and the market
maker sets the touch, so the two settings are not comparable as markets.

## Distances learned from trades

Can a quoter set its distances by what its trades cost it, as the simulated market maker of
[learning-from-trades.md](learning-from-trades.md) does? Here nobody attacks and nobody reacts to its
orders, so this asks only whether the rule is a sensible quoter on recorded prices. The base is
S1. The rule takes the half-spread that would have earned most on the orders of the last
minutes, and widens each side by its own losses 5 s after a fill, fading with time, up to 100
ticks. Its rival is S1 with a fixed number of ticks added. The step and fade of the one (nine
settings) and the ticks of the other (0 to 64) were chosen on the training days; tests and
settings were fixed before the run, which was made once.

| Test days, proportional cancels, 10 ms, no fee | BTC per day | USD traded per day | Per unit traded |
|---|---|---|---|
| S1 | −0.00103 | 942,638 | −0.84 bp |
| S1, 64 ticks wider | +0.00002 | 4,632 | +2.5 bp |
| The rule | −0.00011 | 20,978 | −3.7 bp |
| Its width from losses alone | −0.00009 | 18,355 | −3.7 bp |
| Its half-spread from trades alone | −0.00093 | 826,964 | −0.85 bp |

The last column is bitcoin lost per bitcoin traded. The first table counts both in dollars, at each
day's mean price, which gives S1 −0.79 for the same trades.

**The rule loses less than S1 on 6 of 6 days** (+0.00093 BTC a day [0.00032, 0.00153]), **but
only by trading a fiftieth as much, and each dollar it trades loses more.** The fixed wider
quote did better than the rule on 6 of 6 days; with six days that is not shown (−0.00012
[−0.00025, 0.00001], p 0.057). Both chosen settings are at the edge of what was tried, the
widest quote and the largest step: the days reward not trading. The wide quote's gain comes from
some 56 fills a day and is worth nothing as a claim.

```
python -m sentinel_analysis.learning_quotes --raw ../data/raw/tardis/deribit \
    --out ../docs/evidence/learning-quotes.json
```

Files: `docs/evidence/learning-quotes.json`, `docs/evidence/market-making.json` (every setting, per day, with the attribution and
markout curves) and `docs/evidence/market-making-simulation.json`.

## Limits

- The fill model assumes our orders do not change other participants' behaviour; the queue
  position is bracketed by three cancel models.
- The fill-intensity model behind S1 and S2 is rejected by the data (most fills happen at the
  touch), so their inputs are rough.
- Six test days give little power, and those days are a second look.
- The γ grid was not extended after its edge was reached, because the test results were known.
