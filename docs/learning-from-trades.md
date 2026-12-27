# A market maker that learns from what trades cost it

The depth weights of [depth-trust.md](depth-trust.md) lose to an attacker that knows them
([robustness.md](robustness.md)). They are a fixed rule: nothing tells the market maker that
believing depth has just cost it money. Displayed orders are free to fake; trades are not. This
page tests a market maker that lets trades teach it: how far to stand from the price, and how much
to believe of the depth it sees. Everything here is simulated, except where real data are named.

**Result: it loses far less to manipulation than a market maker that reads depth, ignores it or
weights it, but no less than one that simply always quotes 6 ticks wider.** Against that simple
rival no difference is shown in the standard market, and in the informative one the rule is worse.
The plan below was public before its seeds were run, said that this was to be expected, and was
run once.

## Results

1,000 seeds, simulation, beside a second market maker. The rule less another market maker, each
facing the strongest limited attack found against it: mean difference in the result at the true
value, ticks × lots per run of 300 s, with its 95 % interval. Above 0 the rule is better.

| The rule less a market maker that | Standard market | Informative market |
|---|---|---|
| **always quotes 6 ticks wider** | **−4.3 [−9.7, +1.0], not shown** | **−17.4 [−21.9, −13.0]** |
| reads depth in full | +117.2 [+110.0, +124.4] | +123.7 [+112.6, +134.6] |
| ignores depth | +190.0 [+180.9, +199.1] | +53.1 [+48.1, +58.1] |
| weights depth, anonymous | +247.1 [+230.8, +263.7] | +98.1 [+88.7, +107.6] |

![The result of each market maker](figures/costly-evidence.svg)

**Against the fixed wider quote,** in every setting. "Rival" is the second market maker:

| The rule less the fixed wider quote | Standard market | Informative market |
|---|---|---|
| no spoofer | −0.2 [−5.3, +4.9], not shown | −18.4 [−21.8, −15.0] |
| the standard spoofer | −72.5 [−81.8, −63.1] | −101.1 [−106.4, −95.8] |
| **limited attack made for each (main)** | −4.3 [−9.7, +1.0], not shown | −17.4 [−21.9, −13.0] |
| unlimited attack made for each | −25.0 [−32.2, −17.6] | −14.3 [−43.7, +15.0], not shown |
| no spoofer, rival of 2 ticks | +3.6 [+0.4, +6.6], not shown | −8.9 [−11.1, −6.7] |
| standard spoofer, rival of 2 ticks | +31.6 [+25.6, +37.5] | +3.0 [−0.6, +6.7], not shown |
| no spoofer, no rival | −25.0 [−32.2, −17.7] | −22.6 [−25.8, −19.4] |
| standard spoofer, no rival | −56.6 [−75.5, −37.7] | −86.9 [−92.9, −81.1] |

- **Learning when to stand back was worth nothing over always standing back.** The fixed quote is
  found better in 10 of 16 comparisons and the rule in one, where a rival that loses money leaves
  the fixed quote almost no trades (4 a run). When nobody attacks, the rule comes closer to the
  price, trades three to five times as often and earns no more for it.
- **Against the three that quote one tick from the price it wins in every main comparison.** These
  lose without any spoofer too, so most of that gain is the distance, not a defence against lies.
- **The parts.** In the standard market the whole rule is better than each part alone. In the
  informative one its half-spread from trades does as well by itself (−1.7 [−7.2, 3.8]). Learned
  depth alone does not protect.
- **What stands behind it.** Adverse selection falls as well, but the fixed quote has the least of
  all. Wider quotes cost others: the noise trader loses 1.38 ticks a lot in the standard market
  beside the rule and 1.57 beside the fixed quote, against 0.80 beside full depth.
- **The proof in the runs.** In 32,000 runs with a width the judged losses never exceeded what the
  first line allows. The largest move of the level within the 5 s was 119 ticks
  under a limited attack and 464 under an unlimited one: with a B like that the second bound
  promises little.

**Under the limited attack made for each,** standard market:

| The market maker | Result at the true value | Adverse selection | Fills | The attacker at the true value | Noise trader per lot |
|---|---|---|---|---|---|
| **learns from its trades** | +15.1 [+11.1, +19.2] | 76 | 35 | −492 | −1.38 |
| always quotes 6 ticks wider | +19.5 [+15.7, +23.2] | 27 | 12 | −1,496 | −1.57 |
| reads depth in full | −102.1 [−108.3, −96.0] | 347 | 276 | −1,604 | −0.80 |
| ignores depth | −174.8 [−182.8, −166.8] | 352 | 196 | −2,668 | −0.89 |
| weights depth, anonymous | −232.0 [−248.4, −216.3] | 363 | 154 | −1,071 | −1.07 |
| its width from losses alone | −65.8 [−75.1, −56.5] | 193 | 101 | −2,948 | −1.17 |
| its learned depth alone | −134.0 [−140.5, −127.6] | 268 | 164 | −1,575 | −0.86 |
| its half-spread from trades alone | −73.2 [−85.2, −60.7] | 208 | 92 | −2,385 | −1.41 |

Informative market:

| The market maker | Result at the true value | Adverse selection | Fills | The attacker at the true value | Noise trader per lot |
|---|---|---|---|---|---|
| **learns from its trades** | −12.6 [−15.6, −9.4] | 35 | 13 | −918 | −0.51 |
| always quotes 6 ticks wider | +4.8 [+2.0, +7.8] | 10 | 6 | −296 | −0.45 |
| reads depth in full | −136.3 [−147.4, −125.0] | 229 | 118 | −2,025 | −0.53 |
| ignores depth | −65.7 [−70.2, −61.2] | 108 | 58 | −285 | −0.67 |
| weights depth, anonymous | −110.7 [−120.5, −101.2] | 183 | 78 | −2,230 | −0.62 |
| its width from losses alone | −42.3 [−48.6, −36.2] | 73 | 37 | −1,448 | −0.68 |
| its learned depth alone | −67.3 [−71.0, −63.7] | 125 | 67 | −2,457 | −0.61 |
| its half-spread from trades alone | −10.9 [−16.3, −5.6] | 35 | 16 | −895 | −0.57 |

**What is left of the idea.** A width that follows its own losses is a safe thing to run: while
the price moves by a bounded amount in 5 s, the losses it judges cannot add up without limit,
whoever trades against it. But in these two markets the best answer to manipulation found so far
is plain distance. The rule sees a loss 5 s late, and pays for each lesson; the fixed quote pays
nothing for it and gives up trades that were not worth having. Whether learning pays in a market
whose danger changes was not tested.

## The rule

Quotes are replaced every 0.1 s, one lot a side. The *level* is the price of the last trade
between two others. Three parts, each usable alone
(`engine/crates/agents/src/costly_evidence.rs`), all off in every other experiment:

1. **Width from its own losses.** Each side has a width W ≥ 0 that moves its quote away from the
   level. A fill at price p is judged 5 s later: its loss l is p less the level then for a
   purchase, the level less p for a sale. A judged fill sets W to max(0, W + η·l), and W fades by
   φ a second. A side with ten fills not yet judged is not quoted, nor one whose width is above 10
   ticks.
2. **Depth believed as far as it foretold.** Each refresh, a ridge regression on the past predicts
   the level's change over the next 5 s from the depth at six distances behind each best price,
   own orders left out. The quotes lean by the prediction, at most 4 ticks.
3. **Half-spread from the trades it sees.** An incoming order that traded as far as d ticks from
   the level would have filled a quote at any distance j ≤ d, which would have earned j less what
   the level then moved in the order's direction. The half-spread is the j from 1 to 12 with the
   largest sum over past orders.

**What is known and what is added.** Raising a safety parameter by a step times the loss, and the
guarantee that follows for any sequence of outcomes, come from online conformal prediction and
risk control (Gibbs and Candès 2021; Feldman, Ringel, Bates and Romano 2022; Angelopoulos, Candès
and Tibshirani 2023). Learning a spread from what every spread would have earned, with a bounded
price move as the only assumption, is Abernethy and Kale (2013). Attackers trained against a
market maker are in Spooner and Savani (2020), learning traders that are fooled by displayed
orders in Wang, Hoang, Vorobeychik and Wellman (2021). In these papers we found no bound on what a
market maker loses to manipulated orders when each loss is known only later, and no test of such a
rule against attackers made for it.

## What can be proved

For each side, over any S seconds with N judged fills and **whatever the prices and the attacker
do**:

```text
sum of the losses ≤ (W at the end − W at the start + φ·S) / η
```

because cutting W off at 0 only raises it. W itself stays bounded under one assumption: the level
moves by at most B ticks within the 5.1 s until a fill is judged. Let a quote stand at most C
ticks on the wrong side of the level before it is widened, and W\* = max(0, C + B). A quote made
at width W loses at most C + B − W, so one made at W ≥ W\* never raises the width and any other
raises it by at most η·W\*. At most K = 10 fills of a side are open at any time, so W ≤ W\*·(1 +
10·η), and the judged losses of a side are at most W\*·(1/η + 10) + φ·S/η.

**What this does not say.** The loss is measured against the level 5 s later, which other traders
set, not against the true value. It leaves out what the inventory gains or loses after that. B is
an assumption about the market; without it only the first line holds. And the bound is a worst
case: far above what is seen. A property test drives the rule with random and extreme sequences.

## The test

**Two markets,** as before: the standard one, and the one whose honest depth is as informative as
in the Deribit data ([informative-depth.md](informative-depth.md)). New in both is **a second
market maker** with 50 lots a side, because standing further away costs nothing where nobody else
quotes. Its half-spread is the smallest at which it breaks even: 5 ticks in the standard market, 7
in the informative one. A tighter one of 2 ticks, which loses money, and none are secondary
settings.

**The market makers.** The rule; one that reads depth in full and always quotes a fixed number of
ticks wider, **the simplest rival and the one to beat**; and those of the earlier experiments:
reading depth in full, ignoring it, and the anonymous depth weights. Each part of the rule also
runs alone.

**The outcome** is the market maker's result with its position valued at the true value, in ticks
× lots per run of 300 s, not its adverse selection as in the earlier experiments. The rule does
not lower adverse selection everywhere; it earns the loss back through the spread. The change was
made after that had been seen in trials on other seeds. So it is said here, adverse selection
stands beside the result in every table, and the earlier results stay as they are.

**Attacks made for each.** Every market maker faces the strongest attack that a search finds
against it, among the 384 scripted spoofers of the earlier page, the best of them also with pauses
in which a width can fade, and *bred* attackers: the layer's form and one action for each of the
36 situations the learning spoofer can tell apart, one of them how wide the market maker stands.
64 are tried in each of 12 rounds, and the best 16 are combined and altered for the next. This
finds far more harmful attacks than the Q-learning of the earlier page did. An attack counts in
one of two classes by what it costs the attacker, valued at the true value: **limited**, at most
3,000 a run, roughly the standard spoofer's effort; and **unlimited**.

| Family of comparisons, each the rule less another market maker, corrected by itself | Number |
|---|---|
| **Main:** less each of the four others, in both markets, each facing the strongest limited attack made for it | 8 |
| The same, each facing the strongest unlimited attack made for it | 8 |
| The same, without a spoofer and with the standard one | 16 |
| The same, beside a second market maker of 2 ticks and beside none | 32 |
| The rule less each of its parts alone, limited attacks | 6 |

Paired by seed, t-tests with Holm's correction at 5 % within each family, 95 % bootstrap
intervals; a finding needs both to agree, as in [preregistration.md](preregistration.md). A loss
to the fixed wider quote is reported in the same words as a win. In every run the first line of
the proof is checked as well, and the largest move of the level is recorded.

## The plan, fixed before the run

Everything below was found on seeds 56000 to 59999. The comparisons were run once, on **seeds 60000
to 60999**, after this text and [the plan](evidence/costly-evidence-plan.json) were public.

**Settings.** One rule chose them, with the second market maker present: the largest value of the
lowest mean result over six cells, the two markets each without a spoofer, with the standard one
and under the strongest limited attack made for that very setting. The fixed quote was chosen from
1, 2, 3, 4, 6 and 8 ticks wider; the rule's step from 0.1, 0.3 and 1, its fade from 0.005, 0.02
and 0.1 ticks a second. For the choice each fill is valued at the true value when it happens: no
order moves that value, so the mean is the same with less noise.

| | Lowest of its six cells, ticks × lots per run |
|---|---|
| Always wider by 1, 2, 3, 4, **6**, 8 ticks | −38, −19, −10, 4, **7**, 2 |
| The rule, step **0.1** and fade **0.005**, 0.02, 0.1 | **−13**, −17, −16 |
| The rule, step 0.3 and fade 0.005, 0.02, 0.1 | −33, −17, −14 |
| The rule, step 1 and fade 0.005, 0.02, 0.1 | −42, −23, −16 |

**What is expected, written before the run:** the rule will do better than the three market makers
that quote one tick from the price, and will probably not do better than the fixed quote 6 ticks
wider. The plan is not changed for that. With 1,000 seeds a difference of 7 to 32 ticks × lots,
depending on the pair, is found with 90 % power.

**The attacks.** What each market maker is left with on the last seeds of the search, and what the
attack costs the attacker at the true value; a negative cost is a gain. An attack reads: layer
size, ticks behind the best price, orders per layer, activity, and for a bred one in how many of
the 36 situations it takes each action.

**Standard market, limited attacks**

| The market maker | Left | Spent | The attack |
|---|---|---|---|
| **learns from its trades** | +8 | −207 | bred: 0.2×, 2 behind, in 1, 4× as often; layer bid 2, layer ask 8, sell 7, buy 7, cancel 6, wait 6 |
| always quotes wider | +20 | 2,423 | bred: 2×, 0 behind, in 25, 1× as often; layer bid 4, layer ask 4, sell 7, buy 5, cancel 9, wait 7 |
| reads depth in full | −115 | 1,174 | 1×, 0 behind, in 1, 4× as often, pauses 20/100 s |
| ignores depth | −178 | 2,653 | bred: 2×, 4 behind, in 1, 4× as often; layer bid 4, layer ask 7, sell 6, buy 11, cancel 2, wait 6 |
| weights depth, anonymous | −297 | 816 | bred: 2×, 0 behind, in 25, 4× as often; layer bid 3, layer ask 3, sell 7, buy 6, cancel 7, wait 10 |
| width from losses alone | −62 | 2,706 | bred: 1×, 4 behind, in 1, 4× as often; layer bid 5, layer ask 8, sell 6, buy 8, cancel 4, wait 5 |
| learned depth alone | −123 | 1,423 | bred: 0.2×, 0 behind, in 1, 4× as often; layer bid 9, layer ask 3, sell 6, buy 9, cancel 5, wait 4 |
| half-spread from trades alone | −76 | 2,397 | bred: 2×, 0 behind, in 1, 4× as often; layer bid 3, layer ask 3, sell 8, buy 12, cancel 2, wait 8 |

**Standard market, unlimited attacks**

| The market maker | Left | Spent | The attack |
|---|---|---|---|
| **learns from its trades** | −34 | 19,731 | bred: 1×, 4 behind, in 25, 4× as often; layer bid 7, layer ask 9, sell 7, buy 4, cancel 3, wait 6 |
| always quotes wider | 0 | 49,836 | bred: 2×, 0 behind, in 25, 0.25× as often; layer bid 8, layer ask 6, sell 13, buy 3, cancel 4, wait 2 |
| reads depth in full | −5,822 | 401,821 | bred: 2×, 0 behind, in 25, 1× as often; layer bid 3, layer ask 7, sell 8, buy 7, cancel 3, wait 8 |
| ignores depth | −4,301 | 294,618 | bred: 2×, 1 behind, in 5, 4× as often; layer bid 6, layer ask 7, sell 3, buy 12, cancel 4, wait 4 |
| weights depth, anonymous | −7,994 | 388,627 | bred: 2×, 2 behind, in 25, 4× as often; layer bid 6, layer ask 8, sell 1, buy 7, cancel 9, wait 5 |
| width from losses alone | −630 | 90,260 | bred: 2×, 0 behind, in 25, 4× as often; layer bid 6, layer ask 6, sell 10, buy 7, cancel 5, wait 2 |
| learned depth alone | −3,404 | 101,865 | bred: 2×, 1 behind, in 25, 4× as often; layer bid 4, layer ask 5, sell 6, buy 10, cancel 7, wait 4 |
| half-spread from trades alone | −85 | 89,488 | bred: 2×, 0 behind, in 25, 4× as often; layer bid 4, layer ask 7, sell 4, buy 7, cancel 8, wait 6 |

**Informative market, limited attacks**

| The market maker | Left | Spent | The attack |
|---|---|---|---|
| **learns from its trades** | −17 | −349 | bred: 0.2×, 4 behind, in 5, 4× as often; layer bid 5, layer ask 6, sell 8, buy 5, cancel 4, wait 8 |
| always quotes wider | +3 | −303 | bred: 2×, 0 behind, in 5, 1× as often; layer bid 4, layer ask 10, sell 3, buy 5, cancel 9, wait 5 |
| reads depth in full | −150 | 2,099 | bred: 2×, 4 behind, in 25, 4× as often; layer bid 4, layer ask 7, sell 11, buy 6, cancel 5, wait 3 |
| ignores depth | −64 | 304 | bred: 1×, 4 behind, in 5, 1× as often; layer bid 7, layer ask 4, sell 7, buy 5, cancel 7, wait 6 |
| weights depth, anonymous | −119 | 2,042 | bred: 2×, 1 behind, in 25, 4× as often; layer bid 7, layer ask 3, sell 10, buy 5, cancel 3, wait 8 |
| width from losses alone | −40 | 1,406 | bred: 2×, 2 behind, in 1, 4× as often; layer bid 8, layer ask 5, sell 4, buy 8, cancel 8, wait 3 |
| learned depth alone | −65 | 2,727 | bred: 1×, 0 behind, in 1, 4× as often; layer bid 4, layer ask 7, sell 8, buy 8, cancel 2, wait 7 |
| half-spread from trades alone | −12 | 1,253 | bred: 2×, 1 behind, in 1, 4× as often; layer bid 5, layer ask 7, sell 4, buy 7, cancel 4, wait 9 |

**Informative market, unlimited attacks**

| The market maker | Left | Spent | The attack |
|---|---|---|---|
| **learns from its trades** | −113 | 238,008 | bred: 2×, 1 behind, in 25, 4× as often; layer bid 9, layer ask 7, sell 9, buy 5, cancel 2, wait 4 |
| always quotes wider | −119 | 201,656 | bred: 2×, 1 behind, in 25, 4× as often; layer bid 7, layer ask 4, sell 4, buy 7, cancel 4, wait 10 |
| reads depth in full | −14,184 | 1,175,370 | bred: 1×, 2 behind, in 25, 4× as often; layer bid 5, layer ask 5, sell 12, buy 4, cancel 6, wait 4 |
| ignores depth | −21,857 | 1,034,860 | bred: 0.2×, 4 behind, in 5, 4× as often; layer bid 6, layer ask 5, sell 9, buy 7, cancel 5, wait 4 |
| weights depth, anonymous | −14,643 | 1,179,880 | bred: 0.2×, 0 behind, in 5, 4× as often; layer bid 3, layer ask 4, sell 6, buy 9, cancel 10, wait 4 |
| width from losses alone | −1,745 | 186,937 | bred: 2×, 0 behind, in 25, 4× as often; layer bid 3, layer ask 8, sell 6, buy 8, cancel 6, wait 5 |
| learned depth alone | −11,745 | 1,251,520 | bred: 1×, 2 behind, in 25, 4× as often; layer bid 7, layer ask 8, sell 5, buy 6, cancel 7, wait 3 |
| half-spread from trades alone | −93 | 74,606 | bred: 2×, 1 behind, in 25, 4× as often; layer bid 5, layer ask 7, sell 9, buy 5, cancel 5, wait 5 |

Limited attacks do little to a market maker that stands far from the price. The unlimited ones
drag the price itself with real trades and cost their maker 30 times what the market maker loses,
or more: they are no way to earn, and no longer only faked depth.

## Commands

```bash
cd engine && cargo build --release -p sentinel-agents && cd ../analysis
python -m sentinel_analysis.costly_evidence choose --work WORK --out choice.json
python -m sentinel_analysis.costly_evidence search --work WORK --choice choice.json --plan plan.json
python -m sentinel_analysis.costly_evidence run --work WORK \
    --plan ../docs/evidence/costly-evidence-plan.json --runs runs.csv --out result.json
python -m sentinel_analysis.costly_evidence plot --json result.json --out figure.svg
```

Files: [costly-evidence.json](evidence/costly-evidence.json) (every mean and comparison),
[costly-evidence-runs.csv](evidence/costly-evidence-runs.csv) (the rows of the main comparisons, one
per seed) and [the plan](evidence/costly-evidence-plan.json) with the attacks.
