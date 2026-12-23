# The defence in a market where honest depth is worth reading

**There the weights beat both alternatives:** with a spoofer in the market they leave 35.6 [33.7, 37.5]
less adverse selection per run than reading depth in full and 39.8 [37.6, 42.1] less than ignoring
it, more than a third of either. In the standard market they lose to ignoring depth
([confirmatory.md](confirmatory.md)). Both results stand: whether the defence is worth having depends
on whether honest depth has something to say. Everything on this page but one column of exchange
data is simulated.

In the standard simulated market a market maker does best by ignoring the depth of the book
([confirmatory.md](confirmatory.md)). That says little about a defence that lets it keep reading
depth if honest depth there has nothing to say. This page measures how much it says, in the
simulation and in exchange data, and sets up a market in which it says as much as in the data.

**This market was fixed on 2026-12-23, before any spoofer or any defence was run in it,** and
published before the pilot. The plan of the comparisons below was published after the pilot and before
any of their seeds was run.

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

## The plan for the defence

As published on 2026-12-23, before any of its seeds was run
([evidence/preregistration-informative.json](evidence/preregistration-informative.json)). It is the
plan of [preregistration.md](preregistration.md) carried over: the same question, the same score with
the same settings, the same tests, Holm's correction and rules, one run and one judgement.

- **Seeds 33000 to 33999.** The rule gives 200; 1,000 are taken, as before.
- **Main comparisons** of the market maker's adverse selection at 5 s: the weights less full depth and
  the weights less no depth, each with the spoofer and reported whichever way it comes out; and the
  weights less full depth without it, which must not be worse by 3 or more (10 % of the 38.1 of full
  depth in the pilot, rounded down).
- **Five secondary ones,** corrected by themselves: widening the spread less full depth; owner-id
  weights less full depth and less the anonymous weights; and, with the layer split into 25 orders,
  the weights less full depth and less no depth. The settings of the first plan that change how
  strongly traders react to depth are left out.
- **Cost to honest depth,** upper end of the interval within: 12 % of its quantity discounted with the
  spoofer, 11 % without, 14 s from the first layer to one recognised at sight.

What is known before the run, from a pilot on seeds 32500 to 32599 (ticks × lots per run):

| The market maker | Spoofer on | Spoofer off |
|---|---|---|
| widens its spread by the market-wide trust score | 101.7 | 40.1 |
| ignores depth | 99.2 | 63.3 |
| reads depth in full | 92.7 | 38.1 |
| **weights depth, anonymous** | **62.2** | **38.5** |
| weights depth, owner ids | 61.7 | 37.9 |

So the expected answer is that the weights do better than both, unlike in the standard market. At
1,000 seeds every comparison has more than 99 % power for half the pilot's difference, except owner ids
against anonymous weights (2 %): "no difference shown" there will not mean that they are equal.

## Results

The plan was carried out once, on 2026-12-23. Nothing was added, dropped or changed. Adverse
selection of the market maker at 5 s, ticks × lots per run, paired by seed; 1,000 seeds; paired t-tests
with Holm's correction within each family.

![What the depth weights do where honest depth is informative, in simulation](figures/confirmatory-informative.svg)

| Main comparison | Spoofer | Difference | Lower in | p | Finding |
|---|---|---|---|---|---|
| weights less full depth | on | −35.6 [−37.5, −33.7] | 893 of 1,000 | < 10⁻⁵⁰ | lower |
| weights less no depth | on | **−39.8 [−42.1, −37.6]** | 884 of 1,000 | < 10⁻⁵⁰ | **lower** |
| weights less full depth | off | +0.5 [−0.0, 1.1] | 436 of 1,000 | < 10⁻¹⁸ | not worse by 3 or more |

The p-values are before the correction; the last is for a difference of 3 or more.

| Secondary comparison, spoofer on | Difference | Finding |
|---|---|---|
| widening the spread less full depth | +8.7 [7.0, 10.4] | higher |
| owner-id weights less full depth | −35.7 [−37.6, −33.9] | lower |
| owner-id weights less anonymous weights | −0.1 [−1.5, 1.4], p = 0.88 | no difference shown |
| layer split into 25 orders: weights less full depth | −26.9 [−28.8, −24.9] | lower |
| layer split into 25 orders: weights less no depth | −31.1 [−33.4, −28.8] | lower |

| The market maker | Spoofer on | Spoofer off |
|---|---|---|
| widens its spread by the market-wide trust score | 109.8 | 41.8 |
| ignores depth | 105.3 | 67.9 |
| reads depth in full | 101.1 | 38.3 |
| **weights depth, anonymous** | **65.5** | **38.8** |
| weights depth, owner ids | 65.4 | 38.5 |

| Cost to honest depth | Result | Limit | |
|---|---|---|---|
| Honest displayed quantity discounted, spoofer on | 8.7 % [8.6, 8.8] | 12 % | within |
| The same, spoofer off | 8.2 % [8.1, 8.3] | 11 % | within |
| Median time from the first layer to one weighted below 0.1 at sight | 10.0 s [9.5, 10.7] | 14 s | within |

**What the spoofer destroys and the weights give back (exploratory, not in the plan; normal
intervals).** Without a spoofer, reading depth is worth 29.6 [28.4, 30.8] to the market maker. With
one it is worth 4.2 [2.1, 6.3] read in full, and 39.8 through the weights. The weights do not undo
all of the harm: the spoofer still adds 26.7 [25.0, 28.4] with them, against 62.8 read in full and
37.4 when depth is ignored.

**The market maker loses money every way** (exploratory): with the spoofer on, 9.7 per run with the
weights, 31.1 reading depth in full and 42.2 ignoring it, in ticks × lots. This is a comparison of
ways to read depth, not a strategy that pays.

## Limits

- **The informative orders are as patient as any others,** 5 s on average, by construction. The score
  judges orders by how likely they are to stay, so it would discount informed orders that are
  cancelled quickly. The exchange data give an estimated 0.59 s on average, and in a simulated
  market like that the score already fails ([depth-trust.md](depth-trust.md)). A later test with
  informed orders living 2.5 s and 1 s found that the weights still pay
  ([robustness.md](robustness.md)).
- The spoofer does not adapt to the defence. One that does takes the gain against full depth away
  ([robustness.md](robustness.md)).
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
which cannot be redistributed; the simulated runs need nothing. Its numbers are in
[evidence/informative-depth.json](evidence/informative-depth.json).

```bash
python -m sentinel_analysis.confirmatory run --plan docs/evidence/preregistration-informative.json \
    --runs docs/evidence/confirmatory-informative-runs.csv \
    --out docs/evidence/confirmatory-informative.json
python -m sentinel_analysis.confirmatory plot --json docs/evidence/confirmatory-informative.json \
    --out docs/figures/confirmatory-informative.svg
```

About a minute. [confirmatory-informative-runs.csv](evidence/confirmatory-informative-runs.csv) has
one row per run (16,000), [confirmatory-informative.json](evidence/confirmatory-informative.json)
every number of the results but the exploratory ones, which follow from the rows. The Windows and
the Linux build give the same runs byte for byte. The plan was written by
`python -m sentinel_analysis.confirmatory pilot --market informative --first-seed 32500
--confirm-from 33000 --confirm-seeds 1000 --plan PLAN.json`, apart from its date of approval.
