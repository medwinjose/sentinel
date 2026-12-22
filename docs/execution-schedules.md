# Execution schedules on the backtester

An order too large to send at once is cut into pieces. How it is spread over time trades two
costs against each other: trading fast pays for depth, trading slowly leaves the rest exposed to
the price. Four ways of spreading a 30-minute order in Deribit BTC-PERPETUAL are compared on the
level-2 backtester of [backtester.md](backtester.md). Parameters come from the six training days;
the six test days have judged earlier analyses of the same data, so the comparison on them is a
second look. The results describe these rules under the stated fill model and latency; they do not
say that any schedule is best in real trading.

```
cargo build --release -p sentinel-backtest
cd analysis
python -m sentinel_analysis.execution --raw ../data/raw/tardis/deribit \
    --processed ../data/processed/tardis/deribit --out ../docs/evidence/execution.json
```

## Design

**Orders.** In every clock half hour that lies inside one uninterrupted stretch of data
(242 on the training days, 184 on the test days), one order buys and one sells the same quantity, each alone in its own simulated
exchange: 84,410 or 844,140 USD, 1 % and 10 % of the median volume traded in
such a half hour on the training days (main: 10 %). The mean of the two removes the drift of the price from the cost; the risk is
the standard deviation over single orders.

**Schedules**, 30 slots of 60 seconds:

| | Quantity per slot |
|---|---|
| TWAP | equal |
| VWAP | in proportion to the training days' mean volume in that minute of the day, smoothed over 15 minutes |
| AC(κT) | the front-loaded schedule of Almgren and Chriss (*Optimal Execution of Portfolio Transactions*, 2000, equations 16–18): the share left at time t is sinh(κ(T − t))/sinh(κT); κT = 1, 3 (main) and 6 |
| Lean | equal, but a slot crosses at once when the weighted mid lies at least θ of the half-spread towards the order's worse side; θ chosen from 0.3, 0.6 and 0.9 by the mean cost on the training days |

Inside a slot every schedule works its quantity the same way, so schedules are compared and not
order types: the quantity is posted at the near touch and follows it, and what is left crosses
five seconds before the slot ends.

**Cost.** The shortfall: the average price paid against the mid at the start, in basis points,
positive when it costs. It splits exactly into the mid's move up to each fill, and the posted,
crossing and unfilled quantity against the mid at that moment. Main setting: proportional cancel
model, 10 ms latency, no fee.

**Inputs of the cost model** (training days): σ² is the mean realised kernel
([empirical-microstructure.md](empirical-microstructure.md)); the cost of crossing n is fitted as
ε + (η/τ)n by a line through the mean cost of crossing four sizes at every minute. No permanent
impact is used: when it is linear its cost does not depend on the schedule, and on this data
impact is concave in size and decays, so a linear coefficient is not identified.

**Impact the replay cannot show.** The replayed market does not react. Lots an order takes stay
taken until their level shrinks, but the price does not move. Beside the replay's cost the table
gives a modelled one: the price that each crossing order would have left behind for the order's
later fills, from the decaying kernel fitted to all aggressive orders of the training days. The
kernel does not depend on size, so it is an indication, not an estimate for these sizes.

**Statistics.** Differences are paired by half hour; intervals and p-values come from a bootstrap
over two-hour blocks (10,000 draws); four comparisons, corrected with Holm's method, were written
down before the run.

## Results

Inputs: σ² = 45.7 USD² per second, ε = 0.68 USD, η/τ = 2.79·10⁻⁵ USD per
USD of order. θ = 0.3 has the lowest training cost (0.25, 0.34, 0.62 bp for 0.3, 0.6, 0.9).

Test days, 844,140 USD per order. The columns from the mid's move to the crossing fills
add up to the mean cost; every order was filled completely.

| | Mean cost, bp | Standard deviation, bp | Mid's move | Posted fills | Crossing fills | Crossed | Modelled impact, bp |
|---|---|---|---|---|---|---|---|
| TWAP | 1.49 [0.87, 2.65] | 15.7 | 0.85 | 0.07 | 0.57 | 22 % | 0.56 |
| VWAP | 1.47 [0.87, 2.58] | 16.0 | 0.84 | 0.07 | 0.55 | 22 % | 0.55 |
| AC(1) | 1.49 [0.87, 2.61] | 14.9 | 0.85 | 0.08 | 0.56 | 21 % | 0.52 |
| AC(3) | 1.47 [0.92, 2.46] | 11.9 | 0.87 | 0.09 | 0.50 | 21 % | 0.36 |
| AC(6) | 1.44 [0.96, 2.28] | 9.1 | 0.88 | 0.11 | 0.45 | 20 % | 0.21 |
| Lean, θ = 0.3 | 0.70 [0.19, 1.71] | 15.5 | 0.00 | 0.03 | 0.67 | 73 % | 1.64 |
| TWAP, crossing | 0.57 [0.13, 1.44] | 15.2 | 0.00 | 0.00 | 0.57 | 100 % | 2.21 |
| VWAP, crossing | 0.55 [0.14, 1.37] | 15.6 | 0.00 | 0.00 | 0.55 | 100 % | 2.17 |
| AC(3), crossing | 0.53 [0.18, 1.21] | 11.3 | 0.00 | 0.00 | 0.53 | 100 % | 1.42 |

| Hypothesis | Difference to TWAP | Days below zero | Supported |
|---|---|---|---|
| AC(3) has a lower standard deviation | −3.84 bp [−5.07, −2.59] | 6 of 6 | yes |
| AC(3) costs more on average | −0.029 bp [−0.201, 0.071] | 1 of 6 | no |
| Lean costs less on average | −0.80 bp [−0.96, −0.65] | 6 of 6 | yes, but see below |
| VWAP and TWAP differ on average | −0.024 bp [−0.072, 0.004] | 4 of 6 | no |

- **Trading early lowers the risk and its cost cannot be seen.** The standard deviation falls from
  15.7 to 11.9 bp with κT = 3 and to 9.1 with 6. The cost model expects the mean to rise by
  0.06 bp with κT = 3, which lies inside the interval found. Its risk is close to that of the
  training days: 22.5, 15.3 and 10.4 bp expected for TWAP, AC(3) and AC(6), 24.2, 17.7 and 12.8 found.
- **In the replay, posting is the expensive part.** Posted fills arrive just before the price moves through them:
  at the fill the mid has not moved yet, so the loss shows as the mid's move
  (+0.85 bp for TWAP), not as a posted price worse than the mid. Checked afterwards on the
  test days: within one second of the posted fills the mid moves 0.62 bp further in the
  direction that would have made them cheaper; after the crossing fills it moves less than 0.01.
  The size agrees with what quoting on both sides loses per unit traded on the same data, 0.8 to 0.9 bp
  ([quoting-strategies.md](quoting-strategies.md)).
- **Lean's gain is not evidence for its signal.** It crosses 73 % of its quantity, and crossing
  everything at the start of each slot, which looks at no signal, costs less still (0.57
  against 0.70 bp). This comparison was not one of the four written down before.
- **The replay flatters crossing.** With the modelled impact added, TWAP costs 2.06 bp, Lean
  2.34 and TWAP crossing 2.78: the ranking reverses. Which of posting and crossing is cheaper in the market itself cannot be read from
  this replay.
- A taker fee of 0.5 bp (hypothetical; the exchange's schedule was not used) would put TWAP at
  1.60 bp, Lean at 1.06 and TWAP crossing at 1.07.
- The means of the test days are pulled up by one hour with few orders in the book, 09:00 to
  10:00 UTC on 2026-10-01: its two half hours cost TWAP 32 and 68 bp, and without them its mean is
  0.96. On that day AC(3) costs 0.58 bp less than TWAP, on the other five 0.01 to 0.10 more.

Smaller orders (84,410 USD) cost 1.14 bp with TWAP and 0.31 with Lean, with the same standard
deviations within 1 bp. On the training days the means are 1.61 (TWAP), 1.65 (AC(3)) and 0.25 (Lean).

**Sensitivity**, test days, mean cost and (standard deviation) in basis points, by latency and by
cancel model at 10 ms:

| | 0 ms | 100 ms | back | front |
|---|---|---|---|---|
| TWAP | 1.37 (15.8) | 1.53 (15.7) | 1.50 (15.7) | 1.48 (15.7) |
| VWAP | 1.35 (16.1) | 1.50 (16.0) | 1.48 (16.0) | 1.46 (16.0) |
| AC(3) | 1.31 (12.1) | 1.50 (11.8) | 1.47 (11.9) | 1.46 (11.9) |
| Lean, θ = 0.3 | 0.58 (15.4) | 0.75 (15.5) | 0.70 (15.5) | 0.70 (15.5) |

## Limits

- The market does not react to the order, so the replay understates the cost of crossing; the
  modelled impact ignores the order's size.
- Lots taken from a level are not offered again until the level shrinks below them. This makes
  repeated crossing at one price dearer than it would be if other participants refilled it.
- The queue position is unknown and bracketed by three cancel models.
- The slot length, the five seconds before its end and the 30 minutes were fixed beforehand, not
  optimised.
