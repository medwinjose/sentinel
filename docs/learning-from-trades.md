# A market maker that learns from what trades cost it

The depth weights of [depth-trust.md](depth-trust.md) lose to an attacker that knows them
([robustness.md](robustness.md)). They are a fixed rule: nothing tells the market maker that
believing depth has just cost it money. Displayed orders are free to fake; trades are not. This
page tests a market maker that lets trades teach it: how far to stand from the price, and how much
to believe of the depth it sees. Everything here is simulated, except where real data are named.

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

Everything below was found on seeds 56000 to 59999. The comparisons run once on **seeds 60000 to
60999**, after this page and [the plan](evidence/costly-evidence-plan.json) are public.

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
```
