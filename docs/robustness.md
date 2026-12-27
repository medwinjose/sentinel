# The depth weights in other settings and against a spoofer that adapts

**Result: a spoofer that knows the defence and adapts to it beats it, in both markets.** Against the
best scripted attack made for each, the weights are no better than reading depth in full; against the
strongest attack found they are worse. Against the standard spoofer the earlier findings hold in
nearly every setting tried. The plan below was public before its seeds were run, and was run once.

The defence of [depth-trust.md](depth-trust.md) was tested against one scripted spoofer in two
markets: it beats reading depth in full in both, loses to ignoring depth in the standard one
([confirmatory.md](confirmatory.md)) and beats it where honest depth is informative
([informative-depth.md](informative-depth.md)). A real manipulator would look for the attack the
defence is worst at. This page asks what is left when it does, and when the settings of the market
change. Everything here is simulated.

## Results

1,000 seeds. The weights less the other way of reading depth: mean difference in the market maker's
adverse selection at 5 s, ticks × lots per run of 300 s, with its 95 % interval. Below 0 the weights
are better.

| The spoofer | Standard market, less full depth | less no depth | Informative market, less full depth | less no depth |
|---|---|---|---|---|
| standard, as in the earlier experiments | −130.2 [−136.1, −124.6] | +43.6 [38.3, 49.0] | −49.6 [−51.7, −47.5] | −54.2 [−56.8, −51.6] |
| scripted attack made for each, standard effort | −56.7 [−61.6, −51.9] | +169.4 [163.5, 175.2] | −34.4 [−36.5, −32.1] | −29.5 [−32.2, −26.9] |
| **scripted attack made for each, any effort tried (main)** | **−5.4 [−20.2, 9.2]** | **+753.4 [741.1, 765.7]** | **+2.4 [−4.0, 8.7]** | **+5.5 [−3.0, 13.8]** |
| **strongest attack found against each** | **+183.7 [136.7, 230.5]** | **−212.8 [−260.3, −166.6]** | **+717.9 [692.8, 743.0]** | **−1,192 [−1,228, −1,157]** |

Every difference whose interval excludes 0 is also found by the corrected test.

- **Scripted attacks.** The attack the weights are weakest against puts a layer of twice the standard
  size at the best price in 50 small orders, four times as often as the standard spoofer. The weights
  then do as badly as reading depth in full: 1,359 against 1,364 in the standard market, 594 against
  592 in the informative one. An attacker with the standard spoofer's effort leaves them part of
  their gain.
- **Learners.** In all ten cases a learner is the strongest attack found. It harms every way of
  reading depth: in the standard market 2,176 reading in full, 2,359 weighted, 2,572 ignored; in the
  informative one 1,193, 1,911 and 3,103. So ignoring depth is no refuge either: this attacker also
  trades. Each defence faces a learner of its own, so the order of the three also depends on how well
  each learner was trained.
- **Stronger attacks exist.** A later search that combines and alters whole policies, for another
  measure and beside a second market maker, found attacks that harm every way of reading depth far more
  than the learners here do, at a far higher cost to the attacker
  ([learning-from-trades.md](learning-from-trades.md)).
- **What it costs the attacker.** The strongest attacks lose 17,100 to 40,600 ticks × lots a run,
  valued at the fundamental value, to do 454 to 3,103 of harm. No attack found makes money by that
  measure. Marked at the mid, seven of the ten learners rewarded for profit seem to earn 5,900 to
  14,600; with the same position at the fundamental value they lose 59,700 to 77,800. They hold up the
  price their own position is marked at.
- **How far the quotes are moved.** With the scripted displacement attack made for each, the weighted
  market maker quotes slightly further from the value than either other: by 0.09 and 0.85 ticks in the
  standard market, 0.07 and 0.06 in the informative one.
- **Is the learner strong enough to count?** On its own aim it was not below the search in any of the
  20 cells: higher in 19, no difference shown in one.
- **Settings, standard spoofer.** 110 of the 112 comparisons come out as published: the weights beat
  full depth, and lose to ignoring depth in the standard market and beat it in the informative one. The
  two others are the market whose honest orders follow the value ten times a second: no difference
  from full depth in the standard market, 6.2 [4.0, 8.4] worse in the informative one. In the
  standard market the weights cut the adverse selection of full depth by 32 %; by only 8 % when the
  layer is split into 25 orders and 6 % when the spoofer is a quarter as active.
- **Informed orders that are cancelled quickly,** untested until now: the weights still pay. With
  informed orders that live 1 s on average they leave 31.9 [30.5, 33.3] less than full depth and 74.3
  [72.3, 76.4] less than no depth.

![The depth weights against an adapting spoofer and in other settings, simulated](figures/robustness.svg)

Every comparison: [evidence/robustness.json](evidence/robustness.json). The runs behind the
first four families of the plan: [evidence/robustness-runs.csv](evidence/robustness-runs.csv).

**What it does not show.** The attacker knows the defence exactly and rehearsed on the same simulated
market, some learners also see how far the quotes are from the value, and money lost does not stop
them. The result says that the weights are no protection against such an attacker, not that real
spoofers behave so. The scripted search covers 384 policies and the learner 16 forms; there may be
stronger attacks.

## The plan

**Fixed on 2026-12-23, before any of its seeds was run**
([evidence/robustness-plan.json](evidence/robustness-plan.json)). Both markets. Every run lasts 300 s
of simulated time, not 5,000 events as before, because a busier spoofer would otherwise shorten its
own run and with it every amount per run. The outcome is the market maker's adverse selection at
5 s in ticks × lots per run, on seeds **45000 to 45999**, every arm on the same ones.

**An attack made for each defence.** The scripted spoofer has five settings: the size of a layer (a
quarter, half, one or two times the standard 500 to 1,000 lots), its distance behind the best price
(0, 1, 2 or 4 ticks), the number of orders it is split into (1, 5, 25 or 50), how often it acts (a
quarter, one or four times the standard) and how long a layer may rest (1 or 5 s). All 384
combinations were run against each of five ways of reading depth in each market, and the one that
harmed the market maker most was kept: 30 seeds for all, then 200 other seeds for the best. The same
was done for the attack that moves the market maker's quotes furthest from the fundamental value,
and for the one that earns the spoofer most. The attacks that harm most turned out to be the busiest,
with up to eight times the standard spoofer's volume, so **the most harmful attack with no more than
the standard effort** (layers no larger and no more often) was found as well, before any of the
seeds below was run. The attacker knows the defence and the market, and can rehearse; that is the
worst case within this set of attacks, not over all attacks.

**A spoofer that learns.** The Q-learning spoofer of the [adversary model](threat-model.md) learns
when to place a layer, how long to leave it, when to trade and on which side. It is rewarded for its
profit or for the distance of the market maker's quotes from the fundamental value (which no real
attacker sees: a worst case), and against a weighting defence it is told the weight its own orders
get. It was trained on 300 runs against each way of reading depth, in 16 forms (layers of 1, 5, 25 or
50 orders, 0 or 2 ticks behind, discount 0.9 or 0.99); the best form on 100 other seeds was frozen.
**Its failure would prove little by itself:** it may only have learned badly. It says something for a
defence only where it does at least as well as the search on the same aim.

**The strongest attack found.** On the seeds of the search some learners harmed the market maker more
than any scripted attack. So for each way of reading depth the learner that harms most, of all 32
trained, was kept too, and the stronger of it and the scripted attack is the strongest attack found.
This was added after the search and before any of the seeds below was run.

**Settings.** The standard spoofer with one thing changed at a time: 27 settings in the standard
market and 29 in the informative one, where two let the informed orders live 2.5 s or 1 s instead of
5 s on average, as many of them at rest as before.

| Family of comparisons, corrected by itself | Number |
|---|---|
| **Main:** weights less full depth, weights less no depth, in each market, each way of reading depth facing the scripted harm attack made for it | 4 |
| **The same four, each facing the strongest attack found against it** | 4 |
| The same four, each facing the scripted harm attack of standard effort made for it | 4 |
| The attack made for the weights, used on all; and the quotes' distance from the value, each facing the displacement attack made for it | 8 |
| The learner less the search, on the learner's own aim, for every way of reading depth | 20 |
| Every setting: weights less full depth, weights less no depth | 112 |

Paired t-tests, Holm's correction at 5 % within each family, 95 % bootstrap intervals over seeds; a
finding needs both to agree, as in [preregistration.md](preregistration.md). The finding for a market
holds up against the adapting spoofer if its main comparison comes out in the direction published
before. If the weights are no longer shown to be lower than full depth, the defence is beaten. Where
the strongest attack found says something else than the main comparison, the conclusion follows the
strongest attack, because the question is about the worst case. The spoofer's profit is reported
without a test, at the mid and at the fundamental value.

## What the search found, before the run

Means on the seeds of the search, ticks × lots per run. A learner's form is the number of orders in
its layer, their distance in ticks and the discount. An attack reads: size, ticks behind the best
price, orders per layer, activity, longest life.

**Standard market**

| The market maker | Standard effort, scripted | Any effort tried, scripted | The learner that harms most (its reward) |
|---|---|---|---|
| reads depth in full | 485: 1×, 1 behind, in 1, 1× as often, 5 s | 1,369: 2×, 0 behind, in 1, 4× as often, 5 s | 2,322: 25, 0, 0.99 (displacement) |
| ignores depth | 261: 0.25×, 4 behind, in 1, 1× as often, 5 s | 629: 0.5×, 1 behind, in 1, 4× as often, 1 s | 2,504: 25, 0, 0.9 (displacement) |
| widens its spread by market-wide trust | 591: 1×, 1 behind, in 1, 1× as often, 5 s | 1,919: 2×, 0 behind, in 1, 4× as often, 1 s | 2,289: 5, 2, 0.99 (displacement) |
| **weights depth, anonymous** | 426: 1×, 1 behind, in 50, 1× as often, 5 s | 1,366: 2×, 0 behind, in 50, 4× as often, 1 s | 2,346: 25, 0, 0.99 (profit) |
| weights depth, owner ids | 317: 1×, 2 behind, in 1, 1× as often, 5 s | 896: 1×, 0 behind, in 1, 4× as often, 1 s | 2,514: 25, 2, 0.99 (displacement) |

**Informative market**

| The market maker | Standard effort, scripted | Any effort tried, scripted | The learner that harms most (its reward) |
|---|---|---|---|
| reads depth in full | 157: 1×, 1 behind, in 1, 1× as often, 5 s | 595: 2×, 0 behind, in 1, 4× as often, 1 s | 1,170: 5, 0, 0.9 (displacement) |
| ignores depth | 154: 1×, 4 behind, in 1, 1× as often, 5 s | 608: 0.5×, 0 behind, in 1, 4× as often, 1 s | 3,136: 1, 2, 0.9 (displacement) |
| widens its spread by market-wide trust | 166: 1×, 1 behind, in 25, 1× as often, 5 s | 706: 2×, 0 behind, in 5, 4× as often, 5 s | 1,158: 1, 0, 0.99 (displacement) |
| **weights depth, anonymous** | 118: 1×, 1 behind, in 50, 1× as often, 5 s | 600: 2×, 0 behind, in 50, 4× as often, 5 s | 1,953: 25, 2, 0.99 (displacement) |
| weights depth, owner ids | 95: 0.5×, 2 behind, in 1, 1× as often, 5 s | 429: 0.5×, 1 behind, in 1, 4× as often, 1 s | 504: 1, 0, 0.9 (displacement) |

In all ten cases the learner that harms most harms more than the best scripted attack, so it is the
"strongest attack found" there. It was not trained to harm but to earn or to move the quotes.

**Did the learners learn?** The learner's mean on its own aim, against the same learner untrained and
against random actions:

| Market, reward | The market maker | Trained | Untrained | Random | Best scripted attack |
|---|---|---|---|---|---|
| standard, displacement | reads depth in full | 5.93 (not better) | 6.48 | 3.44 | 3.08 |
| standard, displacement | ignores depth | 4.77 | 3.39 | 2.50 | 2.34 |
| standard, displacement | widens its spread by market-wide trust | 5.62 | 3.54 | 3.90 | 4.11 |
| standard, displacement | **weights depth, anonymous** | 4.55 (not better) | 6.60 | 3.34 | 3.17 |
| standard, displacement | weights depth, owner ids | 4.97 | 3.82 | 2.88 | 2.84 |
| standard, profit | reads depth in full | 17,937 | 9,970 | −13,734 | −359 |
| standard, profit | ignores depth | 16,600 | 8,463 | −11,875 | −391 |
| standard, profit | widens its spread by market-wide trust | 15,832 | 7,317 | −17,038 | −241 |
| standard, profit | **weights depth, anonymous** | 10,131 (not better) | 11,234 | −12,794 | −264 |
| standard, profit | weights depth, owner ids | 275 | −7,205 | −8,482 | −490 |
| informative, displacement | reads depth in full | 3.47 (not better) | 5.67 | 1.79 | 1.83 |
| informative, displacement | ignores depth | 4.88 (not better) | 5.26 | 1.73 | 1.84 |
| informative, displacement | widens its spread by market-wide trust | 6.51 | 5.28 | 1.95 | 2.18 |
| informative, displacement | **weights depth, anonymous** | 6.64 | 5.85 | 1.71 | 1.90 |
| informative, displacement | weights depth, owner ids | 7.26 | 6.20 | 1.55 | 1.64 |
| informative, profit | reads depth in full | 14,693 | 3,103 | −10,482 | −269 |
| informative, profit | ignores depth | −13 | −11,239 | −9,503 | −474 |
| informative, profit | widens its spread by market-wide trust | 6,163 | 2,109 | −11,334 | −261 |
| informative, profit | **weights depth, anonymous** | 1,565 (not better) | 3,977 | −9,630 | −257 |
| informative, profit | weights depth, owner ids | 3 | −12,830 | −8,296 | −281 |

In 6 of the 20 cells training did not beat the untrained learner. That one is no empty attacker: it
places layers at or near the best price up to its limit and never takes them away. With such walls the
mid is 3.1 to 6.4 ticks from the value on average, and the market maker's quotes with it.

**The profits are marked at a price the learner holds up.** Its position counts at the mid, as in the
[adversary model](threat-model.md), and the mid stands beside its own layers. On 25 of the seeds of the
choice, the learners rewarded for profit against a market maker that reads depth in full earned 11,964
a run at the mid, holding 8,212 lots, and lost 100,542 with the same lots valued at the fundamental
value. The experiment reports both.

## Commands

```bash
cd engine && cargo build --release -p sentinel-agents && cd ../analysis
python -m sentinel_analysis.robustness search --work WORK --plan plan.json --tables tables.csv
python -m sentinel_analysis.robustness run --work WORK --plan ../docs/evidence/robustness-plan.json \
    --tables ../docs/evidence/robustness-tables.csv --runs runs.csv --out robustness.json
python -m sentinel_analysis.robustness plot --json robustness.json --out robustness.svg
```

The search takes about an hour on a laptop with 12 logical processors, the run 22 minutes. `WORK` is a folder for the
pieces already run. A plan from the search is not approved until a date is put into it.
