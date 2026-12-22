# Trust weights for displayed depth

A market maker that reads the depth of the book acts on orders that are never meant to trade. The
defence studied here lets each resting order count only as far as it can be believed, judged from
what an anonymous order-level feed shows. Everything on this page is simulated, on 20 pilot seeds,
and describes; the confirmatory experiment has not been run.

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
owner. No trader on an anonymous venue has the second: it is an upper bound.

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
selection by only 36.4.

## Reproduce

```bash
cd engine && cargo build --release -p sentinel-agents && cd ..
python -m sentinel_analysis.depth_trust --out docs/evidence/depth-trust.json
```

It takes about 10 s. The runs are byte-identical on Windows and Linux and for any number of
threads. The options of `depth-trust` are listed at the top of
`engine/crates/agents/src/bin/depth-trust.rs`; `--orders` writes one row per order.

## Limits

- The feed reaches the score at once and complete; lost or late messages are not modelled.
- If most orders at rest are spoofing orders, their cancel rate becomes the usual one.
- The market is not calibrated to data, and the spoofer does not adapt to the defence here.
