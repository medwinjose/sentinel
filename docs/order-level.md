# The depth weights on real orders

The simulation's defence gives each resting order the weight at which it can be believed
([depth-trust.md](depth-trust.md)): the chance that it is not cancelled within 5 s, against that of
ordinary orders. In the simulator most honest orders stay for seconds. This page asks what the same
weights, with the same settings, would do to the orders of a real exchange.

**They do what they say and do harm.** They foretell well which orders will be cancelled. But nearly
all orders near the best price are cancelled within seconds, so the weights remove three quarters of
the depth, and what is left says less about the next price change than the depth in full, on each
of 30 days. A cancelled order was not an empty one: the quotes that leave quickly carry a part of
what depth has to say. Weights learned from what the depth at each distance foretold do no such harm:
they do a little better than depth in full ([below](#weights-learned-from-what-depth-foretold)).

## Data

"An Open Book: Level 4 Order Book Data from the Hyperliquid Exchange" by J. Albers, M. Cucuringu,
S. Howison and A. Y. Shestopaloff, Zenodo, [doi 10.5281/zenodo.18184441](https://doi.org/10.5281/zenodo.18184441),
licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). Used here: every accepted
order of the bitcoin perpetual, 2 to 31 December 2025, with the time of each block, about 0.1 s
apart. The statistics on this page are derived from it; the files themselves are not in this
repository. The data numbers the owners of the orders. That number serves only for the owner score,
and nothing here is said of any owner. **Nothing in the data says that an order was meant to
deceive, and nothing here claims it of any.**

An order counts from the block that shows it to the block that ends it. A tick is 1 dollar, a lot
0.001 bitcoin. Partial fills are not in the file, so an order keeps its size until it ends. "Near"
means at most 5 ticks behind the best price of its side, the reach of the market maker in the
simulation. Each day is read alone from midnight and judged from 01:00, when the book is complete:
22.4 hours a day on average.

**The files have holes and repeats**, though their description says otherwise. On six days records
are missing for 17 to 68 minutes at a time, and on six days, mostly the same ones, stretches are
written twice (4.1 million records). Both showed as an order book whose best bid stood above its best ask, which a
limit fixed beforehand did not allow. Repeats are now skipped, and after a silence of more than 2 s
the book starts empty and is judged an hour later. With that no look at the book on any day is
crossed, and 99.98 % of the orders that end are known. The results below are therefore not a first
look at these days. The first count was discarded for this fault after its tests had been seen; they
had come out the same way. A second one, with the holes handled but not the repeats, failed the same
limit and its tests were not read.

## How long orders stay

![Lives of orders and what depth says](figures/order-level.svg)

| Placed near the best price | Real orders | Simulator |
|---|---|---|
| Orders a day | 7.6 million | |
| Median life | 0.40 s | 3.5 s in the standard market, 0.41 s in the following one |
| 90 % gone after | 2.3 s [1.8, 2.8] | 11.5 s, 1.4 s |
| End filled | 1.1 % of orders, 0.4 % of the quantity | |
| Cancelled within 5 s of a look at the book | 61 % [56, 67] of the orders there | |
| Placed at the best price | 16 % of all orders, 6 % of the quantity | |

Another 9.3 % of all orders come and go within one block and are never shown. The simulator's
standard market is far too patient for this exchange; its following market, whose lifetimes were
estimated from the data of another exchange ([stylised-facts.md](stylised-facts.md)), is close.

## What the weights do

Means over 30 days with 95 % t intervals over days. An AUC of 0.5 says nothing, 1 everything.

| | Anonymous weights | Owner weights |
|---|---|---|
| Quantity near the best price that is discounted | 75.6 % [70.6, 80.6] | 95.4 % [94.6, 96.3] |
| The same in the simulator, no spoofer | 15.0 %, following market 26.8 % | 11.3 %, 96.8 % |
| Orders with a weight below one half at first sight | 99.9 % | 99.9 % |
| Orders the detector's threshold would flag at first sight | 98.8 % | 98.9 % |
| The same among orders that ended filled | 83.5 % [79.4, 87.7] | 56.3 % [54.3, 58.2] |
| **A low weight foretells a cancel within 5 s: AUC** | **0.841 [0.833, 0.848]** | **0.723 [0.713, 0.734]** |
| **The imbalance foretells the next price change: AUC, less that of depth in full (0.782)** | **−0.053 [−0.061, −0.045]** | **−0.058 [−0.062, −0.054]** |

The four statistics in bold were tested against no effect (t tests over days, Holm): all four
differences are found, the first two above 0.5 on every day, the last two below 0 on every day.

- **As a forecast of cancels the anonymous score works**, better than the owners' trading record.
  The two agree only in part (rank correlation 0.48).
- **As a filter for depth it fails here, because the orders it removes are the ones that tell
  something.** Looked at after the tests, so exploratory: the imbalance of the removed quantity alone
  foretells the next price change with an AUC of 0.779 [0.769, 0.790] (owner weights 0.780), nearly
  that of the whole depth, and higher than that of the kept part, 0.729, on each of the 30 days. A likely reason, not
  tested: these are quotes that are moved along with the price.
- **The detector's threshold is of no use here**: chosen on simulated orders, it would flag nearly
  every real one.
- In the simulator's standard market honest orders stay longer than layers. The page on the score
  already found that it fails where they do not. Here most orders live for less than a second.

**Other settings (descriptive, not tested).**

| Setting | Anonymous: discounted | Cancel AUC | Direction AUC less full depth | Owner: the last again |
|---|---|---|---|---|
| As published: lot 0.001 bitcoin, horizon 5 s | 75.6 % | 0.841 | −0.053 | −0.058 |
| Lot 0.0001 bitcoin | 76.9 % | 0.847 | −0.052 | −0.053 |
| Lot 0.01 bitcoin | 75.2 % | 0.835 | −0.074 | −0.088 |
| Horizon 1 s | 47.2 % | 0.842 | −0.004 | −0.058 |

No setting makes the weighted depth more informative than the whole. A coarse lot makes the loss
larger. A horizon of 1 s in place of 5 s removes less and does nearly no harm, but its difference is
still below 0, [−0.0045, −0.0034]. The horizon enters only the anonymous score.

## Weights learned from what depth foretold

The published weights follow from one idea, that an order counts as far as it stays. The other way
round, depth can be counted as far as it has foretold the price. Per look, the number of lots on the bid
and on the ask at each of six distances from the best price (0 to 5 ticks) enters as
ln(1 + bid) − ln(1 + ask), and a logistic regression without a constant (ridge penalty 5) learns from
the three days before how these six numbers go with the direction of the next price change. Method,
days and tests were settled on 4 to 16 December; it was then judged once on 17 to 31 December, 15 days
that the results above had already used for the other weights.

| Signal on 17 to 31 December | AUC of the next price change |
|---|---|
| Weights learned by distance | 0.777 [0.763, 0.790] |
| Depth in full | 0.772 [0.757, 0.786] |
| Published anonymous weights | 0.727 [0.720, 0.734] |
| **Learned, less depth in full** | **+0.0044 [0.0032, 0.0056], above 0 on 15 of 15 days** |
| **Learned, less the published weights** | **+0.050 [0.040, 0.059], above 0 on 15 of 15 days** |

Intervals are from 10,000 resamples of the days. Both differences in bold are found by t tests over days (Holm). The
gain over depth in full is real and small. Nearly all the weight falls on the best price (0.264,
against at most 0.017 at any other distance): on this exchange the depth behind it adds little. So
the harm above comes from how the published weights are set, not from weighting depth as such. This
says nothing about manipulation: nobody is known to have placed these orders to mislead, and
weights learned in a calm month can be learned against by whoever knows them.

**What this page does not show.** Whether the weights would help or hurt a market maker's result on this
exchange: that needs its own orders in the book. Whether any of these orders was meant to mislead.
Anything about other coins, months or exchanges.

## How it is checked

The engine keeps the published score in a faster form for a book of this size; on 20 random streams
the two agree within 1e-9 on every weight before rounding. A small day is counted by hand. The book
rebuilt by separate code from the raw records gives the same best prices, depth and imbalance in all
21,600 looks compared, one hour of each of six days. Three hours of each of two days give
the same bytes on Windows and Linux. Each of 52 bugs was planted in the replay and
the score: tests caught 49, eight of them after tests had been added, and three change nothing that
can be seen. Each of 44 planted in the statistics was caught, 33 after tests had been added.

## Reproduce

Needs the data set's `btc_orders_202512.tar.xz` (19 GB), unpacked into one folder with the names
`YYYYMMDD_btc_HH.data.gz`. A day takes about a minute.

```bash
cd engine && cargo build --release -p sentinel-agents && cd ../analysis
python -m sentinel_analysis.empirical.order_level replay --dir HOURLY_FILES --work COUNTS
python -m sentinel_analysis.empirical.order_level analyse --work COUNTS \
    --out ../docs/evidence/order-level.json
python -m sentinel_analysis.empirical.plot_order_level \
    --json ../docs/evidence/order-level.json --out ../docs/figures/order-level.svg
# The learned weights: 18 more replays, then the 15 days.
python -m sentinel_analysis.empirical.learned_depth replay --dir HOURLY_FILES --work DISTANCES
python -m sentinel_analysis.empirical.learned_depth analyse --work DISTANCES --looks COUNTS \
    --out ../docs/evidence/learned-depth.json
```
