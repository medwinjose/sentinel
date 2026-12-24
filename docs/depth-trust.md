# Trust weights for displayed depth

A market maker that reads the depth of the book acts on orders that are never meant to trade. The
defence studied here lets each resting order count only as far as it can be believed, judged from
what an anonymous order-level feed shows. Everything on this page is simulated and
describes: the first results below are on 20 pilot seeds, those of the detector on 40 others.
**The test of the defence, on 1,000 fresh seeds, is in [confirmatory.md](confirmatory.md):** better
than reading depth in full, worse than ignoring it. In a market whose honest depth is informative it is
better than both ([informative-depth.md](informative-depth.md)).

## The weight

Depth is worth reading only if it stays. An order's weight is the chance that it is not cancelled
over the market maker's markout horizon T = 5 s, relative to ordinary orders:

```text
w = exp(−(h − H)⁺ · T)
```

- **h** is the cancel rate per second of orders like it: the same size at placement (by powers of
  4), the same distance behind the best price of its side at placement (0, 1, 2, 3–4, 5–8 or more
  ticks) and the same present age (under 0.5, 2 or 8 s, or older). It is (c + k·H) / (e + k), with
  c the cancels and e the order-seconds seen in that group, both fading with a time constant
  τ = 300 s, and k = 5 order-seconds. A fill ends an order without counting as a cancel.
- **H** is the usual rate: the median over the groups, each counted by its order-seconds.

The market maker's order imbalance then counts each order's quantity at its weight, within 5 ticks
of the other agents' best prices. Nothing else about it changes. k and τ were chosen on 20 seeds
that are not used below, by a rule written first.

**What the score can see.** Its only input is a feed of adds, executions and deletes, a type that
has no owner. Orders carry a number of arrival instead of the simulator's id, whose high bits are
the owner. A test gives the same orders to other owners and requires the same weights bit for bit.
The market maker leaves out its own orders, which it knows.

Two scores run beside it for comparison: one that **ignores the size** of orders, because the
standard layer is ten times the largest honest order and size alone would give it away; and one
from **owner ids**, the share of an owner's quantity that ends up trading relative to the median
owner. No trader on an anonymous venue has the second: it is an upper bound on what could be known,
though not on the outcome, since for the market maker it does no better than the anonymous score.

## Does it tell layers from honest depth?

Weights are averaged by quantity and time over depth within 5 ticks of the best price; the AUC is
the share of (layer, honest order) pairs in which the layer has the lower mean weight.

| Setting | Score | Honest depth | Layers | AUC (lowest seed) |
|---|---|---|---|---|
| Standard | anonymous | 0.85 | 0.05 | 0.974 (0.958) |
| Standard | anonymous, without size | 0.75 | 0.15 | 0.839 (0.791) |
| Standard | owner ids | 1.00 | 0.05 | 0.998 (0.995) |
| Layer split into 25 orders | anonymous | 0.88 | 0.59 | 0.644 (0.558) |
| Layer split into 25 orders | owner ids | 1.00 | 0.04 | 0.998 (0.995) |
| Noise trader follows the price | anonymous | 0.75 | 1.00 | 0.294 (0.255) |

- In the standard market the anonymous score meets the limits set before the run (honest at least
  0.75, layers at most 0.25, AUC at least 0.90 and 0.80 in every seed). The first layer recognised
  at sight (weight below 0.1) comes 9.6 s after a run's first layer at the median and 29 s at most.
- **It costs honest traders something even without a spoofer:** 15 % of honest displayed quantity
  is discounted then too. The informed trader pays most, with a mean weight of 0.56, because
  what is left of its orders is cancelled at its next arrival.
- **Splitting the layer mostly defeats it.** Twenty-five orders of 20 to 40 lots look like honest
  orders and are so many that they become the usual case.
- **It fails where honest orders are cancelled as fast as layers.** In the market whose noise
  trader follows the price, and whose order lifetimes come from exchange data (0.59 s on average),
  a layer outlives most honest orders and is trusted fully.

## As a detector

The defence never decides that an order is a layer: it scales the order's quantity. How well could
one decide from the same weights? An order is flagged when its weight is below a threshold. The
threshold was set on 20 seeds of the standard market, as high as possible with at most 5 % of the
honest orders flagged there (0.12 for the anonymous score), and then used unchanged on 40 other
seeds and on spoofers that behave differently. Orders are judged **at first sight**, with nothing
of their own future in the weight. Brackets are 95 % intervals from a bootstrap over seeds.

![Flagging spoofing orders in the simulation](figures/depth-detector.svg)

| The spoofer | Layer orders flagged | Honest orders flagged | AUC |
|---|---|---|---|
| Standard: one order of 500–1,000 lots, 2 ticks behind, about one cycle a second | 91.6 % [90.6, 92.4] | 4.5 % [3.1, 5.9] | 0.962 |
| orders a twentieth of the size | 73.4 % [69.7, 77.0] | **43.5 % [37.8, 49.1]** | 0.748 |
| four times the size | 91.5 % [90.5, 92.4] | 3.5 % [2.3, 4.8] | 0.962 |
| at the best price | 97.5 % [97.1, 97.9] | 3.5 % [2.0, 5.3] | 0.988 |
| 4 ticks behind | 88.7 % [87.5, 89.9] | 4.4 % [3.0, 6.0] | 0.948 |
| **a quarter as often** | **20.9 % [15.2, 27.0]** | 3.7 % [2.5, 5.0] | 0.639 |
| four times as often | 98.6 % [98.5, 98.7] | 5.6 % [3.5, 8.1] | 0.991 |
| layer split into 5 orders | 96.2 % [95.6, 96.8] | 1.8 % [1.1, 2.5] | 0.975 |
| **layer split into 25 orders** | **13.9 % [11.7, 16.2]** | 8.1 % [5.6, 11.2] | 0.589 |
| standard, in the market whose noise trader follows the price | 0.2 % [0.0, 0.4] | 9.0 % [8.1, 9.9] | 0.290 |

- **In the market it was set for, it works:** nine of ten flagged orders are layers (90.7 %), and
  the honest orders flagged hold 1.9 % of the honest quantity. The first layer order is flagged
  10.6 s after the spoofer's first layer at the median, its ninth layer, and after 28 s at most.
  With no spoofer in the market 4.5 % of the honest orders are flagged. The informed trader's are
  flagged more often than the noise trader's (7.1 % against 3.9 %).
- **Three ways round it.** A layer in many small orders, as above. A *patient* spoofer: the score
  learns from cancels and forgets them, so a quarter of the activity leaves too little evidence;
  in 6 of 40 runs no layer was ever flagged. And a layer the size of honest orders is still
  flagged, but takes 43.5 % of the honest orders with it, because the score judges groups, not
  orders.
- **The defence's own discount is much blunter than this threshold.** At first sight 60 % of the
  honest orders have a weight below one half (57 % of the noise trader's, 77 % of the informed
  trader's), nearly as many with no spoofer present: any young order is likely to be cancelled
  soon. Over an order's displayed life it is 30 % of them, with 5 % of the honest quantity.
- **Owner ids find all of these but the last** (98.7 to 99.8 % of layers, 0.1 to 0.2 % of honest
  orders). Where the noise trader follows the price they fail as well, flagging 98.7 % of honest
  orders: honest owners there trade so little of what they show that the spoofer looks better.
- Without the size of orders the anonymous score flags 39 % of standard layers, so more than half
  of its power comes from layers being larger than anything honest.

Precision depends on how many layers there are: 95 % of the orders flagged in the 25-order setting
are layers, but so are 92 % of all orders there. Two more settings (a fifth of the size, 1 tick
behind) are close to the standard one and are in the result file with every other rate.

## What does it do for the market maker?

Mean adverse selection at 5 s, in ticks × lots per run of 5,000 events, standard market, and its
difference from reading depth in full, paired by seed:

| The market maker | Spoofer on | Difference | Lower in | Spoofer off |
|---|---|---|---|---|
| reads depth in full | 450.9 | | | 231.5 |
| widens its spread by the market-wide trust score | 570.2 | +119.3 | 0 of 20 | 250.7 |
| weights depth, without size | 342.5 | −108.4 | 18 of 20 | 222.5 |
| weights depth, anonymous | 295.2 | −155.7 | 20 of 20 | 217.4 |
| weights depth, owner ids | 293.4 | −157.5 | 19 of 20 | 225.6 |
| **ignores depth** | **241.5** | **−209.4** | 20 of 20 | 206.5 |

Weighting removes about three quarters of what ignoring depth removes, and does as well as knowing
the owners. **Ignoring depth is better still**, with and without the spoofer: in this market honest
depth tells the market maker nothing it gains from, so a defence that lets it keep reading depth
has nothing to win back. With the layer split into 25 orders the anonymous weights lower adverse
selection by only 36.4. The same comparisons on 1,000 fresh seeds:
[confirmatory.md](confirmatory.md).

## Reproduce

```bash
cd engine && cargo build --release -p sentinel-agents && cd ..
python -m sentinel_analysis.depth_trust --out docs/evidence/depth-trust.json
python -m sentinel_analysis.depth_detector run --out docs/evidence/depth-detector.json
python -m sentinel_analysis.depth_detector plot --json docs/evidence/depth-detector.json \
    --out docs/figures/depth-detector.svg
```

The first takes about 10 s, the second about a minute and a half. The runs are byte-identical on Windows and Linux and for any number of
threads. The options of `depth-trust` are listed at the top of
`engine/crates/agents/src/bin/depth-trust.rs`; `--orders` writes one row per order.

## Limits

- The feed reaches the score at once and complete; lost or late messages are not modelled.
- If most orders at rest are spoofing orders, their cancel rate becomes the usual one.
- The market is not calibrated to data, and the spoofer does not adapt to the defence here. One that
  does takes the gain away: [robustness.md](robustness.md).
- On the orders of a real exchange, where most quotes near the best price live for less than a second,
  the same settings discount three quarters of the depth and make it less informative:
  [order-level.md](order-level.md).
