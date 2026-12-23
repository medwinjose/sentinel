# Does weighting depth by trust help a market maker against spoofing?

**The weights do worse than ignoring depth: 46.5 ticks × lots more adverse selection per run
[41.1, 51.8].** They do much better than reading depth in full: 141.0 less [135.2, 147.0], about a
third of it. Everything here is simulated.

The hypotheses, tests, margin, limits and number of seeds were published before any of these seeds
was run ([preregistration.md](preregistration.md)). The plan was carried out once, on 2026-12-23,
on seeds 30000 to 30999. Nothing was added, dropped or changed. Brackets are 95 % bootstrap
intervals over seeds.

![What the depth weights do for the market maker, in simulation](figures/confirmatory.svg)

## Main comparisons

Adverse selection of the market maker at 5 s, ticks × lots per run of 5,000 events, paired by seed;
1,000 seeds; paired t-test with Holm's correction over the three at 5 %.

| Comparison | Spoofer | Difference | Lower in | p | Finding |
|---|---|---|---|---|---|
| weights less full depth | on | −141.0 [−147.0, −135.2] | 939 of 1,000 | < 10⁻⁵⁰ | lower |
| weights less no depth | on | +46.5 [41.1, 51.8] | 276 of 1,000 | < 10⁻⁵⁰ | **higher** |
| weights less full depth | off | +1.3 [−0.9, 3.5] | 462 of 1,000 | < 10⁻⁵⁰ | not worse by 23 or more |

The p-values are before the correction. The last is for a difference of 23 or more, not for a
difference of 0.

| The market maker | Spoofer on | Spoofer off |
|---|---|---|
| widens its spread by the market-wide trust score | 556.5 | 264.0 |
| reads depth in full | 441.8 | 232.8 |
| weights depth, owner ids | 306.6 | 231.4 |
| **weights depth, anonymous** | **300.8** | **234.1** |
| ignores depth | 254.3 | 200.0 |

## Cost to honest depth

| Measure | Result | Limit | |
|---|---|---|---|
| Honest displayed quantity discounted, spoofer on | 15.9 % [15.8, 16.1] | 21 % | within |
| The same, spoofer off | 15.6 % [15.5, 15.8] | 21 % | within |
| Median time from the first layer to one weighted below 0.1 at sight | 11.3 s [10.5, 11.8] | 16 s | within |

The limits were set from a pilot: they show that the cost repeats, not that it is acceptable. About
a sixth of what honest traders display is discounted whether or not anyone is spoofing.

## Secondary comparisons

Spoofer on; the same test, with Holm's correction over these thirteen. All thirteen differences
are found.

| Setting | Comparison | Difference | Finding |
|---|---|---|---|
| Standard | widening the spread less full depth | +114.6 [108.9, 120.4] | higher |
| Standard | owner-id weights less full depth | −135.3 [−140.7, −129.8] | lower |
| Standard | owner-id weights less anonymous weights | +5.8 [1.2, 10.4], p = 0.015 | higher |
| Layer split into 25 orders | weights less full depth | −31.3 [−36.1, −26.8] | lower |
| Layer split into 25 orders | weights less no depth | +156.2 [150.4, 161.9] | higher |
| Noise trader leans less (θ = 0.25) | weights less full depth | −143.5 [−149.3, −137.8] | lower |
| | weights less no depth | +47.1 [41.8, 52.5] | higher |
| Noise trader leans more (θ = 0.75) | weights less full depth | −140.9 [−146.9, −134.9] | lower |
| | weights less no depth | +45.4 [39.9, 50.8] | higher |
| Market maker leans less (ψ = 1) | weights less full depth | −68.5 [−73.2, −63.9] | lower |
| | weights less no depth | +11.4 [7.0, 15.7] | higher |
| Market maker leans more (ψ = 4) | weights less full depth | −247.9 [−256.3, −239.8] | lower |
| | weights less no depth | +165.6 [157.4, 173.8] | higher |

- **Widening the spread by a market-wide trust score makes things worse** than doing nothing.
- **Knowing the owners gives no advantage here.** The owner-id weights were meant as an upper bound;
  they do slightly worse than the anonymous ones. The difference is small and its direction holds in
  only about half of the seeds.
- **Splitting the layer takes away most of the gain:** the weights then remove 17 % of what ignoring
  depth removes, against 75 % in the standard market.
- **The order never changes:** in every setting the weights beat reading depth in full and lose to
  ignoring it, and the loss grows with how strongly the market maker reacts to depth.

## Why ignoring depth wins (exploratory)

Not part of the plan. Of the 46.5 by which the weights lose, 34.1 [30.8, 37.5] are there with no
spoofer at all, and 12.4 [6.7, 18.0] come with it (normal intervals over seeds). The weights thus
remove most of the harm the spoofer adds: it raises adverse selection by 66.7 with them, by 54.4
when depth is ignored and by 209.1 when it is read in full. What remains is mostly the price of
reading depth in this market, where honest depth tells the market maker nothing it gains from.

The profit and loss points the same way: with the spoofer on, the weights earn 130.4 more per run
than reading depth in full and 55.9 less than ignoring it, in ticks × lots, simulated.

## What this does and does not show

- A market maker that must read depth is better off weighting it, against this spoofer. One that
  can leave depth alone should, in this market. Where honest depth carries
  information the answer turns round: [informative-depth.md](informative-depth.md).
- The market is not calibrated to data, and the spoofer does not adapt to the defence. Splitting
  its layer already takes away most of the gain, and one that adapts takes all of it
  ([robustness.md](robustness.md)).
- With 1,000 seeds very small differences are found; the sizes matter more than the p-values.

## Reproduce

```bash
cd engine && cargo build --release -p sentinel-agents && cd ..
python -m sentinel_analysis.confirmatory run --plan docs/evidence/preregistration.json \
    --runs docs/evidence/confirmatory-runs.csv --out docs/evidence/confirmatory.json
python -m sentinel_analysis.confirmatory plot --json docs/evidence/confirmatory.json \
    --out docs/figures/confirmatory.svg
```

About two minutes. [confirmatory-runs.csv](evidence/confirmatory-runs.csv) has one row per run
(40,000), [confirmatory.json](evidence/confirmatory.json) every number above except those of the
exploratory section, which follow from the rows. Both files
are the same byte for byte from the Windows and the Linux build.
