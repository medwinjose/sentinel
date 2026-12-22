# What the exchange's delay and a trader's latency cost a market maker

A replicated exchange answers late: it applies a request when it arrives, but holds the answer and
the market data until a majority of its nodes has the request on disk. A trader's own network
distance adds to that. This page measures the first delay, puts it into the simulation, varies the
second in the simulation and on replayed real data, and reports what each costs a market maker.

- **Simulation** results use the standard configuration, which is not calibrated to a real market.
- **Replay** results use twelve days of Deribit BTC-PERPETUAL (sample files of
  [Tardis.dev](https://tardis.dev)). The replayed market does not react to the quotes, and earlier
  studies used the same days, so this is a further look at them, not a test on unseen data.

Hypotheses, seeds and tests were written down before the runs; what was added afterwards is marked.
All numbers are in `docs/evidence/exchange-latency.json`.

## In short

- A slower market maker is **not** hurt through higher adverse selection per lot, as was
  expected: that falls. Its spread earned falls as much or more, and faster traders take more of
  its stale quotes, so its loss grows with the quantity.
- On the replayed data the first milliseconds matter most: a delay of 2 ms on orders raises the
  daily loss of the better quoting rule by three quarters, and one of 10 ms to 2.4 times.
- In the simulation, the typical commit delay of the replicated exchange (2 to 6 ms) has no cost
  to the market maker that 40 paired runs can show. Rare disk stalls can cost more, and a model that draws
  each request's delay independently overstates them about fivefold for 5 nodes.

## Measured delays

`consensus_bench latency` sends requests over loopback TCP on a fixed schedule and times each
answer from the moment the request was due (one laptop, Intel i5-12450HX, Windows 11, release
build, all nodes on one SSD). Six runs of 20 s per row, in two passes of opposite order:

| Exchange | Requests per second | Median | 90th percentile | 99th percentile |
|---|---|---|---|---|
| One gateway, no log | 1,000 | 0.10 ms | 0.16 ms | 0.25 ms |
| One gateway, no log | 5,000 | 0.03 ms | 0.08 ms | 0.17 ms |
| 3 nodes, every record synced | 50 | 2.10 ms | 2.33 ms | 2.99 ms |
| 3 nodes, every record synced | 200 | 1.90 ms | 2.10 ms | 2.79 ms |
| 5 nodes, every record synced | 50 | 2.92 ms | 3.33 ms | 60.6 ms |
| 5 nodes, every record synced | 200 | 2.75 ms | 14.1 ms | 96.7 ms |
| 3 nodes, synced every 16 records | 200 | 6.02 ms | 7.43 ms | 83.2 ms |
| 3 nodes, synced every 16 records | 1,000 | 6.14 ms | 10.1 ms | 104 ms |
| 5 nodes, synced every 16 records | 200 | 6.21 ms | 12.9 ms | 98.4 ms |
| 5 nodes, synced every 16 records | 1,000 | 6.30 ms | 10.0 ms | 81.1 ms |

The medians repeat between passes to within about a tenth. The 99th percentiles do not: they come
from stalls that hit some runs and not others, and depend on this disk.

These delays were measured before a thread per client took over the writing of answers, which
added about 0.25 ms to the median ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)).
The study below uses the delays as measured.

## The exchange's delay in the simulation

The agents trade as network clients ([network-clients.md](network-clients.md)), each 1 ms from the
exchange. The exchange applies a request on arrival and holds its reports and market data for a
measured delay, never releasing them before those of an earlier request. 40 seeds (7600 to 7639),
20,000 events each (about 21 simulated minutes), paired by seed. The table gives the change in what
the market maker loses to the informed trader within 5 s (adverse selection less effective spread,
ticks × lots per run, against 941 without a delay; 95 % bootstrap intervals):

| Exchange | Independent draws (specified) | Constant, at the median | Second measurement: independent draws | Second measurement: in the order of time |
|---|---|---|---|---|
| No log, 5,000/s | +2 [−9, 15] | | | +1 [−2, 4] |
| 3 nodes, every record, 200/s | +67 [38, 96] | +14 [−13, 41] | +34 [−5, 71] | +14 [−16, 44] |
| 3 nodes, every 16 records, 1,000/s | +264 [195, 339] | +0 [−40, 40] | +60 [13, 108] | +29 [−1, 59] |
| 5 nodes, every record, 200/s | +261 [196, 331] | +24 [−4, 53] | +292 [223, 371] | +54 [4, 106] |

The first column is what was specified. It suggested a large cost, and the second, added after
seeing it, showed that the cost comes from the stalls alone. That exposed a fault of the specified
model: one stall of 100 ms at 200 requests per second is about 20 requests that wait 100, 95,
90 ms and so on; drawn independently, they become many separate stalls. So the delays were measured
again and kept in the order of time (`--series`), and a request in the simulation takes the delay of
its moment. On the same second measurement, independent draws give 292 for 5 nodes where the order
of time gives 54. The last column is the better estimate of the size, and only the one for 5 nodes
has an interval above 0, without a correction for the number of comparisons. The market maker's
P&L shows no loss in any row of the last column.

## The market maker's own latency

**Simulation.** No exchange delay; everyone 1 ms away except the trader named. Per lot traded with
the informed trader, in ticks; changes against the first row:

| Setting | Lots with the informed trader | Effective spread per lot | Adverse selection per lot | Loss to the informed trader | Change | Change in P&L | Cancels too late |
|---|---|---|---|---|---|---|---|
| All 1 ms | 456 | 0.88 | 2.94 | 941 | | | 25 |
| Market maker 2 ms | 465 | 0.84 | 2.92 | 967 | +27 [5, 48] | +14 [−16, 47] | 49 |
| Market maker 5 ms | 482 | 0.75 | 2.81 | 993 | +53 [22, 84] | +13 [−25, 53] | 118 |
| Market maker 10 ms | 511 | 0.58 | 2.54 | 1,005 | +64 [22, 109] | −8 [−61, 45] | 244 |
| Market maker 20 ms | 571 | 0.36 | 2.25 | 1,082 | +141 [79, 215] | −99 [−163, −35] | 490 |
| Market maker 50 ms | 759 | −0.11 | 1.64 | 1,328 | +387 [315, 461] | −142 [−229, −57] | 1,252 |
| Informed trader 5 ms | 452 | 0.88 | 2.97 | 944 | +3 [−19, 27] | +10 [−25, 44] | 24 |
| Informed trader 20 ms | 432 | 0.88 | 2.95 | 894 | −47 [−89, −8] | +102 [53, 160] | 25 |

Adverse selection is counted from the mid at the moment of the fill. A stale quote fills after the
mid has moved, so the move is already in the (smaller, then negative) effective spread. Adverse
selection alone therefore makes a slow market maker look better; the two have to be read together.

**Replay.** The quoting study's rules ([quoting-strategies.md](quoting-strategies.md)) with a
constant latency between a decision and its effect, proportional cancel model, no fee; means of the
twelve days, spread and adverse selection at 1 s in bp of the value traded:

| Latency | Join the touch: traded per day | Spread earned | Adverse selection | P&L per day | Guéant–Lehalle–Fernandez-Tapia: traded per day | Spread earned | Adverse selection | P&L per day |
|---|---|---|---|---|---|---|---|---|
| 0 | 1.94 M USD | 0.06 | 0.99 | −2.60 mBTC | 0.83 M USD | 0.30 | 1.28 | −1.01 mBTC |
| 1 ms | 2.26 | −0.03 | 0.96 | −3.50 | 1.04 | 0.14 | 1.11 | −1.51 |
| 2 ms | 2.45 | −0.05 | 0.93 | −3.93 | 1.17 | 0.10 | 1.07 | −1.78 |
| 5 ms | 2.70 | −0.09 | 0.90 | −4.54 | 1.38 | 0.06 | 1.03 | −2.22 |
| 10 ms | 2.74 | −0.10 | 0.89 | −4.69 | 1.49 | 0.04 | 1.01 | −2.43 |
| 20 ms | 2.63 | −0.11 | 0.89 | −4.56 | 1.53 | 0.02 | 1.00 | −2.53 |
| 50 ms | 2.33 | −0.12 | 0.90 | −4.19 | 1.49 | 0.00 | 1.01 | −2.52 |
| 100 ms | 2.05 | −0.12 | 0.90 | −3.75 | 1.40 | 0.00 | 1.01 | −2.42 |

Both rules lose on every day at every latency. The same thing happens as in the simulation: per unit
traded, spread and adverse selection fall by the same amount, and the loss grows because more
quotes are hit. Most of the change comes in the first few milliseconds.

## The tests

Two-sided sign-flip tests over the paired seeds or days, Holm-corrected over all six. The last two
were added after a pilot on seeds 900 to 909, before the confirmatory seeds were run:

| Hypothesis | Difference | Outcome |
|---|---|---|
| Simulation: adverse selection per lot against the informed trader is higher with the 3-node delay than without | +0.05 ticks [−0.01, 0.11], p = 0.12 | Not supported |
| Simulation: the same, market maker at 20 ms against 1 ms | −0.69 ticks [−0.80, −0.58] | Not supported; significant in the opposite direction |
| Replay: adverse selection per unit traded is higher at 10 ms than at 0 | −0.27 bp [−0.46, −0.12] | Not supported; significant in the opposite direction |
| Replay: more is traded at 10 ms than at 0 | +0.67 M USD a day [0.30, 1.11], every day | Supported |
| Simulation: the loss to the informed trader is larger with the 3-node delay | +67 [38, 96] | Supported as specified, but not with delays in the order of time: +14 [−16, 44] |
| Simulation: the same, market maker at 20 ms against 1 ms | +141 [79, 215] | Supported |

## Limits

- The simulated agents were written for an exchange that answers at once: they do not allow for
  orders in flight. A market maker that did would lose less.
- The exchange's delays were measured at loads of 200 to 5,000 requests per second, not at the
  simulation's own rate, and the measured series of two minutes is repeated about ten times in a
  run. It holds few stalls (two with 3 nodes), so their frequency is poorly known.
- In the replay, latency delays the market maker's orders only; it sees the market data at the
  time the data's collector received them. A replicated exchange delays answers and data instead,
  so its delays cannot be read directly off the replay table.
- One laptop, one disk shared by all nodes, loopback network.

## Reproduce

From `engine/` (delays: about 25 minutes, needs an otherwise idle machine; the simulation: a minute):

```
cargo run --release -p sentinel-gateway --bin consensus_bench -- latency --nodes 3 \
  --policy always --rate 200 --clients 2 --runs 3 --seconds 20 \
  --quantiles n3always-200-1.q --series n3always-1.ser
cargo run --release -p sentinel-netsim --bin latency_study -- --delay NAME=TABLE \
  --series NAME_trace=5000:SERIES --threads 8 --out study.csv
```

From the repository root, with the level-2 files in place ([data-pipeline.md](data-pipeline.md)):

```
python -m sentinel_analysis.latency replay --raw data/raw/tardis/deribit --out replay.json
python -m sentinel_analysis.latency report --delays DIR --study study.csv --replay replay.json
```
