# A market in which honest depth is worth reading

In the standard simulated market a market maker does best by ignoring the depth of the book
([confirmatory.md](confirmatory.md)). That says little about a defence that lets it keep reading
depth if honest depth there has nothing to say. This page measures how much it says, in the
simulation and in exchange data, and sets up a market in which it says as much as in the data.

**This market was fixed on 2026-12-23, before any spoofer or any defence was run in it.** The
comparisons of the defence in it are planned.

## How much depth says

The order imbalance I = (bid − ask) / (bid + ask) of resting quantity at every whole second, against
the direction of the next change of the mid-price if it comes within 60 s. The AUC is the chance
that I is higher before a rise than before a fall: 0.5 says nothing. Brackets are 95 % intervals
(simulation: bootstrap over seeds; data: over half hours).

| Order imbalance | Deribit BTC-PERPETUAL, six days | Standard market | This market |
|---|---|---|---|
| at the best prices | 0.673 [0.665, 0.681] | 0.536 [0.532, 0.540] | **0.675 [0.671, 0.680]** |
| within 5 ticks of them | 0.667 [0.657, 0.677] | 0.518 [0.514, 0.520] | 0.682 [0.676, 0.687] |

The first row of the data is from [empirical-microstructure.md](empirical-microstructure.md); the
second is a further look at the same days. The simulation's second row leaves out the market maker's
own orders: it is what the market maker reads. No spoofer; 500 seeds each.

So the standard market's depth is nearly silent. Only the informed trader observes the value that
moves its price, and the noise trader's orders at rest, most of the book, are placed at random.

## The change

Besides the noise trader's orders, resting orders arrive from people who observe the fundamental
value with an error of up to 2 ticks, like the informed trader: a bid if what they see is above the
mid-price, an ask if below. **In everything else they follow the laws of the noise trader's passive
orders** (size, distance from the best price, lifetime), so only their side sets them apart and no
trust score is helped or hurt by a choice made here. They trade through the noise trader's account.
With a rate of 0, the default, nothing changes.

The rate is the one parameter, and it was not chosen by hand: it is where the AUC at the best prices
reaches the data's 0.673, on lines between whole rates.

| Informed resting orders per second | 0 | 1 | 2 | 3 | 4 | 5 | 10 |
|---|---|---|---|---|---|---|---|
| AUC at the best prices | 0.536 | 0.595 | 0.635 | 0.664 | 0.680 | 0.700 | 0.750 |

That gives **3.59 per second**; the last column of the first table checks it on 500 other seeds. An
earlier design, which let the noise trader's existing orders observe the value instead of adding
any, could not reach the data's figure even with all of them informed: about six honest orders rest
in the standard book at a time, too few to carry a signal.

## Is depth worth reading there?

Without a spoofer, on 500 further seeds, by a limit set beforehand (at least 10 % lower, interval
below zero). Ticks × lots per run of 5,000 events, simulated:

| The market maker | Adverse selection at 5 s | Profit and loss |
|---|---|---|
| ignores depth | 66.7 | −40.4 |
| reads depth in full | 38.4 | −14.2 |
| difference | **−28.3 [−30.0, −26.6]**, lower in 477 of 500 | +26.2 [21.8, 30.6] |

**Yes:** here a market maker that ignores depth gives something up, and a defence has something to
save.

## Limits

- One figure of the data is matched, not the market: the book, its variance and its order flow are
  not calibrated ([limitations.md](limitations.md)). Within 5 ticks the depth says slightly more
  than in the data.
- The added orders and their cancels are events, so a run of 5,000 events covers less time than in
  the standard market. Amounts per run are not comparable between the two.

## Reproduce

```bash
cd engine && cargo build --release -p sentinel-agents && cd ..
python -m sentinel_analysis.informative_depth match --processed data/processed/tardis/deribit \
    --out informative-depth.json
python -m sentinel_analysis.informative_depth gate --out informative-depth.json
```

About two minutes. `match` needs the processed exchange data ([data-pipeline.md](data-pipeline.md)),
which cannot be redistributed; the simulated runs need nothing. Every number is in
[evidence/informative-depth.json](evidence/informative-depth.json).
