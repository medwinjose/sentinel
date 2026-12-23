# Which venue moves first

The same asset trades on several exchanges at once. This page asks which of three venues shows a
price move first, and how much each contributes to the lasting price. The answer is limited: **OKX
trades move about 25 ms before Bybit trades; between Binance and either of the others no leader is
shown, and no venue dominates the long-run price.**

![Lead and lag between three venues](figures/price-discovery.svg)

## Data and clocks

Bitcoin perpetuals quoted in USDT on Binance, Bybit and OKX, the first day of each month from
2025-12 to 2026-11, from the free sample files of [Tardis.dev](https://tardis.dev) (`trades` and
`quotes`). The raw files are not in the repository; the provider's licence does not allow it.

Every row has two times: the exchange's own and the time it reached the recorder. They answer
different questions, because the venues stand in different cities (from the provider's
[collection details](https://docs.tardis.dev/historical-data-details)):

| Venue | Its servers | Recorder | Typical delay |
|---|---|---|---|
| Binance | Tokyo | Tokyo | 2–3 ms |
| Bybit | Singapore | Tokyo | 36–50 ms |
| OKX, 2025-12 to 2026-05 | Hong Kong | Hong Kong | 3 ms |
| OKX, 2026-06 to 2026-08 | Hong Kong | Tokyo | 29 ms |
| OKX, 2026-09 to 2026-11 | Tokyo | Tokyo | 4–5 ms |

**Exchange time** says who traded at a price first. **Receive time** says who a reader in Tokyo
saw first. The exchanges' clocks are not synchronised with each other, so a lead of 5 ms or less
in exchange time is not counted as one.

**Quotes are snapshots.** A venue sends its best quotes at most once per fixed interval: Binance
every 52 ms until 2026-05 and every 26 ms from 2026-06, Bybit every 20 ms, OKX every 10 ms until
2026-05 and every 100 ms from 2026-06. Trades are all recorded, so the main results use the price
of the last trade, and quotes are the check.

## Method

- Times are cut to whole milliseconds; the last price of a millisecond counts. The unit is the half
  hour, and one is left out if a venue's quotes are silent for more than 10 s: 570 of 576 are used.
- **Lag.** The covariance of price changes seen at different times (Hayashi–Yoshida), with the second
  venue moved in time by every millisecond up to 200 and every ten up to 1,000, both ways
  ([Hoffmann, Rosenbaum and Yoshida, 2013](https://arxiv.org/abs/1303.4871)). The lag is where it is
  largest. The **lead–lag ratio**
  ([Huth and Abergel, 2012](https://arxiv.org/abs/1111.7103)) divides the squared correlations within
  200 ms on one side by those on the other. A change is placed between the last row that still showed
  the old price and the first that shows the new one; for quotes, no earlier than one sending
  interval before.
- **Shares.** An error-correction model of the three log prices every 10 ms, with 5 s of lagged
  changes. The *component share* is a venue's weight in the long-run price; the *information share* is
  its part of that price's variance, which depends on the order in which correlated errors are
  assigned and is given as the range over all orders.
- **Intervals** resample half hours 5,000 times.
- **Findings.** Seven comparisons were fixed beforehand, each judged at the 99.29 % level (5 % divided
  by seven). A venue leads another only if its lag is above 5 ms in exchange time, the ratio is on its
  side, the lag has the same sign in receive time, and it leads on at least ten of the twelve days.

## Results

570 half hours, last trade price. Intervals at 99.29 % (one of seven findings); lags in ms, positive
if the first venue is ahead; a ratio above 1 means that the first venue leads.

| Pair | Lag, exchange time | Lag, receive time | Lead–lag ratio | Same direction | Finding |
|---|---|---|---|---|---|
| Bybit and OKX | −25 [−40, −25] | −52 [−61, −43] | 0.67 [0.61, 0.74] | 11 of 12 days | **OKX leads** |
| Binance and Bybit | 46 [42, 65] | 97 [79, 116] | 1.06 [0.97, 1.16] | 11 of 12 days | none: the ratio shows no side |
| Binance and OKX | 27 [−41, 35] | 30 [25, 37] | 0.71 [0.65, 0.78] | 7 of 12 days | none: lag and ratio disagree |

- **Influence runs both ways.** The curves for Binance and OKX have two peaks of nearly equal height,
  one on each side (0.13 at −39 ms and at 28 ms): each venue follows the other after a delay. A single
  "lag" then jumps from one peak to the other between days, so it should not be read as a leader.
- **Long-run price.** Component shares every 10 ms, exchange time: Binance 0.34 [0.24, 0.41], Bybit
  0.27 [0.24, 0.32], OKX 0.39 [0.34, 0.45]. The largest is not clearly ahead, so no venue is named.
  Outside the seven findings, OKX's share is above Bybit's by 0.11 [0.09, 0.14]. Information shares:
  0.40–0.48, 0.16–0.19 and 0.35–0.44. On a grid of 1 s they range from 0.01 to 0.94 with the order
  assumed, which says nothing.
- **OKX's move from Hong Kong to Tokyo** should have brought it closer to Binance. The lag went from
  27 to 8 ms, a difference of 19 [−49, 54]: not shown.
- **Receive time misleads.** A reader in Tokyo sees Bybit about 40 ms later than its exchange time
  says, which alone would make Binance look like the leader.

**The check with quotes** (lags only) agrees that OKX leads Bybit (−18 [−22, −16], ratio 0.31). It
also puts Binance ahead of Bybit on all twelve days (37 [33, 41], ratio 3.8 [3.4, 4.4]) and shows a
change at OKX's move (17 ms before, −5 after). The first is not confirmed by the trades. The second
cannot be separated from the change of OKX's quote feed, from every 10 ms to every 100 ms, in the same
weeks. Correlations are 0.7 for quotes and 0.1–0.3 for trades, whose prices also jump between bid and
ask.

## How the method was checked

On simulated prices with known answers, 40 runs per case (100 for the shares):

- With no true lag, a true lead of 35 ms, news from both sides, and a second venue that is only
  *received* later, the rule names the right leader, or none, in every run.
- Component shares are within 0.004 of the truth on average, and their 95 % intervals cover it in 90
  to 97 % of runs.
- **Feeds built like the real ones** decided which price to use. From trades, lags are right to 0.1 ms
  and the true leader's component share is 0.99. From quotes, lags are right to 1 ms, but the leader's
  share is 0.60 at the intervals up to May and 1.00 at those from June, for the same truth; with no
  leader at all, the venue with the shortest interval gets 0.79. **Shares from quotes measure the feed,
  so none are reported.**
- A component share also falls with a venue's own noise: a true leader with noisy prices gets 0.13.
- Each of 75 bugs planted in the loader, the estimators and the simulated feeds made a test fail, 10
  of them only after tests were added.

## Limits

- **This is a second look at these days.** A first run measured each change from the previous
  *change* instead of the previous observation, which stretched the intervals and gave correlations
  above 1. It was discarded, and the corrected method and the choice between trades and quotes were
  settled on simulated feeds before the days were read again. The findings, limits and levels stayed
  as first written.
- Twelve separate days, three venues, one asset. Other venues, and spot markets, may lead all three.
- The exchanges' clocks may differ by an unknown amount; 5 ms is an allowance, not a measurement.
- Trades show a price only when somebody trades, and carry the bid–ask bounce.
- Being first by 25 ms is not a trading result: no cost, queue or latency is modelled.

## Reproduce

With the sample files and their manifests in `data/raw/tardis/`:

```
python -m sentinel_analysis.empirical.price_discovery \
    --raw data/raw/tardis --out docs/evidence/price-discovery.json
python -m sentinel_analysis.empirical.price_discovery --raw data/raw/tardis \
    --price quotes --out docs/evidence/price-discovery-quotes.json
python -m sentinel_analysis.empirical.price_discovery \
    --recovery docs/evidence/price-discovery-recovery.json --workers 9
python -m sentinel_analysis.empirical.plot_price_discovery \
    --json docs/evidence/price-discovery.json --out docs/figures/price-discovery.svg
```

The first two take about two minutes each and give the same file for any number of workers; the
third takes about twenty and needs no data.
