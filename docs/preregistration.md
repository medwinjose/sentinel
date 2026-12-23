# The planned experiment on the depth weights

**Status: fixed on 2026-12-23, before any of the seeds below was run:** hypotheses, tests, number of
seeds, margin and limits. The plan is
[evidence/preregistration.json](evidence/preregistration.json); the command that carries it out
refuses a plan that is not marked approved.

**Results: [confirmatory.md](confirmatory.md).** The rest of this page is as published before the run.

## Question

In a simulated limit order book whose market maker reads displayed depth, does discounting each
resting order by a trust score from an anonymous order feed lower the adverse selection that
layering causes, and what does it cost honest depth? The weights are described in
[depth-trust.md](depth-trust.md).

## What is known before the run

A pilot on seeds 900 to 999 (parts of which also chose the score's settings and thresholds, so
nothing from it counts as a result). Mean adverse selection at 5 s, ticks × lots per run:

| The market maker | Spoofer on | Spoofer off |
|---|---|---|
| widens its spread by the market-wide trust score | 535.9 | 264.7 |
| reads depth in full | 426.4 | 232.0 |
| **weights depth, anonymous** | **290.3** | **224.7** |
| weights depth, owner ids | 285.5 | 229.7 |
| ignores depth | 236.3 | 203.6 |

So the expected answer is: the weights help against reading depth in full, and **ignoring depth is
better than the weights**. The run measures both on fresh seeds; it is not expected to overturn
either. The first line of its results will say how the weights compare with ignoring depth, whichever
way it comes out.

## Design

- Standard market, 5,000 events a run. Every arm runs on the same seeds, with and without the
  spoofer. The unit is the seed; the outcome is the market maker's adverse selection at 5 s.
- **Seeds 30000 to 30999.** The rule below gives 200, which is enough for the three main comparisons.
  1,000 was chosen instead, before any of them was run, to make every interval less than half as wide.
- Six settings: the standard one; the layer split into 25 orders; the noise trader leaning less or
  more with the imbalance (θ = 0.25, 0.75 in place of 0.5); the market maker leaning less or more
  (ψ = 1, 4 in place of 2).

## Main comparisons

| | Comparison | Spoofer | Holds if |
|---|---|---|---|
| 1 | weights less full depth | on | lower |
| 2 | weights less no depth | on | reported either way: lower, higher or no difference shown |
| 3 | weights less full depth | off | not worse by 23 or more |

**Test.** Paired t-test on the differences by seed; two-sided for 1 and 2, one-sided against the
margin for 3 with its p doubled. Holm's correction over the three at 5 %. Beside each stands a 95 %
bootstrap interval of the mean over seeds (10,000 draws). A finding needs both: the corrected test
rejects and the interval lies on the same side of 0 (or below the margin). In samples of 1,000
from the pilot's centred differences the t-test rejected a true null in 4.8 to 5.2 % of cases.

**Margin.** 10 % of the adverse selection of the market maker that reads depth in full, without a
spoofer, in the pilot (232.0), rounded down. It is a convention, not an economic threshold.

**Number of seeds.** The smallest multiple of 100 from 200 to 2,000 with 95 % power at the strictest
Holm level for half the pilot's difference (comparisons 1 and 2) or for no difference at all
(comparison 3). That is 200, with power above 99.9 %, 98.4 % and above 99.9 %. At the 1,000 used, all
three are above 99.9 %. With so many seeds a small difference can be found too, so every finding is
reported with its size.

## Cost to honest depth

Each holds if the upper end of its 95 % bootstrap interval is within the limit, which is the pilot's
value and a third more, rounded up. The limits test whether the pilot's cost repeats, not whether
it is acceptable.

| Measure | Pilot | Limit |
|---|---|---|
| Honest displayed quantity discounted, spoofer on | 15.7 % | 21 % |
| The same, spoofer off | 15.6 % | 21 % |
| Median time from the first layer to one weighted below 0.1 at sight | 11.6 s | 16 s |

A run in which no layer is recognised counts as an infinite time.

## Secondary comparisons

Thirteen, with a Holm correction of their own and the same test: widening less full depth; owner
ids less full depth; owner ids less anonymous weights; with the split layer, weights less full depth
and less no depth; and comparisons 1 and 2 again at each of the two other values of θ and of ψ.

One of them has little power even at 1,000 seeds. Owner ids and anonymous weights differed by 4.8 in
the pilot with a standard deviation of 64.6, which gives 29 % power at the strictest Holm level, so "no
difference shown" there will not mean they are equal. At ψ = 1, weights less no depth has 96 % power for
half the pilot's difference.

## Rules

- One run, one judgement. No seeds are added and no comparison is dropped afterwards.
- Anything not listed here is reported as exploratory.
- A failed criterion is reported as failed. If the program has a defect that changes the outcome, the
  defect, the old and the new numbers are all reported.
- The result holds for this simulated market, which is not calibrated to data, and for a spoofer
  that does not adapt to the defence. An adapting one is a separate experiment.

## Carrying it out

```bash
cd engine && cargo build --release -p sentinel-agents && cd ..
python -m sentinel_analysis.confirmatory run --plan docs/evidence/preregistration.json \
    --runs docs/evidence/confirmatory-runs.csv --out docs/evidence/confirmatory.json
```

It takes about two minutes. The plan was written by
`python -m sentinel_analysis.confirmatory pilot --plan PLAN.json --confirm-seeds 1000`, which gives the
same file each time, apart from the date of approval.
