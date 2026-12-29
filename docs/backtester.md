# Event-driven backtester with queue position

The backtester replays licensed level-2 market data and lets a strategy place and cancel orders
against it. Level-2 data gives the size at each price, not the individual orders behind it, so
where an order of the strategy would stand in a queue is not in the data: it is estimated by a
stated queue-position model. The code is the crate `sentinel-backtest`
(`engine/crates/backtest/`). It uses no library from outside this project.

## What it does

- **Replay.** It reads the Tardis.dev `incremental_book_L2` and `trades` files of one day
  ([data-pipeline.md](data-pipeline.md)) directly; a `.gz` file is decompressed by an external
  program (`gzip -dc` by default, `--decompress` to change it). The two files are merged in
  receive order; at equal receive time trades come first, so the book a trade meets is the last
  one received strictly before it. The level book follows the rules of the Python pipeline:
  rows with one receive time are one message group, a snapshot block replaces the book and starts
  a segment, a size of 0 deletes a level. The full depth is kept, not only the touch.
- **Strategy interface.** A strategy is called at the end of each message group with the book,
  on each trade, and on each report of its own orders (accepted, rejected, filled, cancelled). It
  places limit orders (optionally post-only) and immediate-or-cancel orders and cancels them.
  One clock is used, the collector's receive time: an action decided at time t takes effect at
  t + latency, after all data received up to that time.
- **No market impact.** The strategy's orders never change the replayed data: other
  participants do not react to them, and volume the strategy takes is not removed from later
  book updates (it is only not taken twice, below).

## Fill model

1. **Joining a queue.** A resting order joins the back of its price level. The volume ahead of
   it is the displayed size at its price, adjusted for book changes not yet matched with trades
   (rule 5), and never less than that of an own order placed earlier at the same price.
2. **Trades at the order's price.** A trade at the order's price whose aggressor is on the other
   side removes volume from the front: first the volume ahead, then own orders in queue order.
3. **Trades through the order's price.** A trade at a worse price than a resting order (a sale
   below an own bid) means the aggressor passed it; the order fills up to the trade's quantity,
   shared by own orders in price and time order.
4. **Crossing depth.** Displayed opposite quantity at or through a resting order's price (an ask
   at or below an own bid) fills it, at the order's price.
5. **Cancellations.** The book and trade feeds arrive separately, so a size decrease is matched
   against trade volume at the same level received within a window W before or after it; the
   matched part is the trade's depletion and changes nothing more. A decrease that no trade
   explains within W is a cancellation, and the volume ahead of an own order moves by the
   cancel model:
   - **back**: cancellations come from behind the order (the volume ahead does not move);
   - **proportional**: the share of the cancelled quantity that was ahead equals the share of
     the level's volume that was ahead (rounded down);
   - **front**: cancellations come from ahead of the order.

   Changes received before an order arrived are not applied to it as cancellations: a decrease
   still unmatched when it arrives is counted in its volume ahead until a trade explains it or
   the window ends, and a trade still unmatched is taken off it. Afterwards the volume ahead is
   at most the displayed size plus the decreases not yet resolved.
6. **Feed gaps.** A snapshot block in the middle of a day follows a gap in the collector's feed;
   the queue is then unknown, so every own order is cancelled.
7. **Taking liquidity.** The marketable part of an incoming order takes the displayed opposite
   levels within its limit, best first; a post-only order that would take is rejected. Quantity
   taken by this rule or by rule 4 is remembered per level and reduced to the level's new size
   at each update, so the same displayed lot is not taken twice.

Trades printed off the book's half-dollar price grid (24 in the 12 days, block trades of up to
39 million USD) hit no displayed level and are ignored by the fill model; the replay keeps them
in the aggressive-order events, as the Python pipeline does.

Fees are rates in basis points of notional for maker and taker fills (negative for a rebate).
For an inverse contract such as BTC-PERPETUAL, whose amount is in USD, cash is in BTC: a buy of
q at price P adds q / P, and a position is marked at −position / P.

**Choice of W.** The window was chosen by a rule written before the measurement: the smallest of
0, 1, 5, 10, 25, 50, 100, 250 and 1,000 ms whose share of trade volume at the best price matched
to a decrease of that level is within 1 percentage point of the share at 1,000 ms, on the first
and the last day of the data. Measured (`sentinel-backtest matching`):

| W (ms) | 2025-12-01 | 2026-11-01 |
|---:|---:|---:|
| 0 | 5.1 % | 2.8 % |
| 1 | 87.2 % | 18.1 % |
| 5 | 98.8 % | 30.4 % |
| 10 | 99.4 % | 58.4 % |
| 25 | 99.5 % | 85.3 % |
| 50 | 99.5 % | 88.7 % |
| 100 | 99.5 % | 90.1 % |
| 250 | 99.5 % | 92.0 % |
| 1,000 | 99.6 % | 95.3 % |

Trade volume at the best price: 769,330,320 USD on 2025-12-01 and 431,921,780 USD on 2026-11-01.

On 2025-12-01, 5 ms suffices; on 2026-11-01 the share still rises between 250 ms and 1 s, so
the rule gives W = 1 s, the default. With a window this long a decrease that no trade explains
moves the queue up to 1 s late.

## How it is checked

- **Replay against the Python pipeline, 12 days.** `replay_check` runs the Rust replay on every
  day and compares, row by row, its best bid and ask (with segment numbers) and its
  aggressive-order events with the outputs of the Python pipeline: equal on all 12 days
  (570,528 to 4,657,221 touch rows and 19,976 to 131,485 events a day). The result is
  [evidence/backtest-replay.json](evidence/backtest-replay.json).
- **Replay against the Python pipeline, generated feeds.** A pytest test writes 24 seeded
  synthetic days (mid-stream snapshots, a repeated identical snapshot, deletes of absent levels,
  negative and off-grid amounts, unknown sides, off-grid trades) and requires the two
  implementations to agree, on plain and gzip files.
- **Fill rules by hand.** 18 integration tests in `tests/fills.rs`, each with fills computed by
  hand: queue consumption, several own orders at one price, trades through the price, crossing
  depth taken once, each cancel model, decreases matched in either order, changes before
  arrival, feed gaps, taking liquidity, post-only rejection, latency, fees for linear and
  inverse contracts.
- **Properties.** 1,000 random cases each: under the same data, every order fills at least as
  much under front as under proportional, and under proportional as under back; fills never
  exceed an order's quantity and the account adds up from the fills; the same stream gives the
  same fills.
- **Planted bugs.** 23 changes to the replay, merge order, grouping and fill rules were each
  made by hand and the tests run: all 23 were caught (four only after tests were added for them).
- **Determinism.** On the first and last day, `replay`, `run` with an idle strategy and `run`
  with the example strategy (three models, two latencies) print byte-identical output on Windows
  and Linux, and the idle run's touch hash equals the replay's.

## Running it

From `engine/` (the raw files are not part of the repository; see
[data-pipeline.md](data-pipeline.md)):

```
cargo build --release -p sentinel-backtest
target/release/sentinel-backtest replay --l2 ../data/raw/tardis/deribit/incremental_book_L2_2026-11-01_BTC-PERPETUAL.csv.gz \
    --trades ../data/raw/tardis/deribit/trades_2026-11-01_BTC-PERPETUAL.csv.gz
target/release/sentinel-backtest run --l2 ... --trades ... --models back,proportional,front \
    --latencies-us 0,10000 --qty 100 --max-position 1000
```

`depth` replays a day at full depth and prints the book's statistics within 20 ticks of the best
prices: mean depth by distance, the distance to the next level, the spread, quantity increases
by distance with their sizes, decreases, and aggressive orders with the imbalance before each
(`--series-out` also writes, for every 0.1 s sample, the mid, the imbalance, the quantity at the
two best prices, the quantity within 20 ticks, the spread and each side's distance to its next
level, so that statistics can be formed over any part of a day). Samples in a feed gap
or with an empty side are dropped. The estimated configuration of the simulator takes its
parameters from it ([stylised-facts.md](stylised-facts.md)).

`run` feeds every combination of cancel model and latency from one pass over the data, one
simulated exchange each, and prints one line per combination. From `analysis/`:
`python -m sentinel_analysis.data.replay_check` compares the replay with the pipeline's outputs
for every day, and `python -m sentinel_analysis.backtest` runs the example strategy over every
day and writes the results as JSON.

## Executing a parent order

`sentinel-backtest execute --plan FILE` works parent orders whose quantity per slot is given in
the plan (`LABEL buy|sell post|cross|lean:THETA START_US SLOT_US Q1,Q2,...`), one simulated
exchange per label:

- `post`: the slot's quantity is posted at the near touch and follows it; five seconds before the
  slot ends (`--lead-us`) what is left crosses. `cross`: it crosses at the start of the slot.
  `lean:THETA`: as `post`, but it crosses at once when the weighted mid lies at least THETA of the
  half-spread towards the order's worse side.
- An order is replaced only after its cancel is confirmed, so a parent is never overfilled.
  Crossing orders have no price limit. What a slot leaves unfilled is added to the next; after
  the last slot one more order crosses, and anything still open is valued at the last opposite
  touch and reported.
- The cost is measured against the mid in force when the order starts, and splits exactly into
  the mid's move, the posted fills, the crossing fills and the open quantity, each against the
  mid just before the fill. A posted fill can cost more than nothing: the mid may have moved
  through the order's price before the fill.

`sentinel-backtest probe --sizes ...` reports the mean cost of crossing given sizes at fixed
times, without placing anything. Tests: hand-computed fills, 1 000 generated markets with two
orders each (no overfill, the cost equal to the one computed from the fills alone), and 1 000
simulated orders per schedule on a book of constant depth, whose cost equals the linear-impact
model's and whose variance agrees with it. Schedules are compared in
[execution-schedules.md](execution-schedules.md).

## Example: joining the touch

`--strategy join-touch` quotes 100 USD post-only at the best bid and the best ask, requotes
when the touch moves, and stops quoting a side once its filled position reaches 1,000 USD. It is
an example of the fill model at work, not a trading strategy, and fees are 0 here. Summed over
the 12 days (`python -m sentinel_analysis.backtest`, results in
[evidence/backtest-join-touch.json](evidence/backtest-join-touch.json)):

| Cancel model | Latency | Maker fills | Maker quantity (USD) | Post-only rejections | Equity at the last mid (BTC) |
|---|---:|---:|---:|---:|---:|
| back | 0 | 246,373 | 21,530,430 | 0 | −0.0287 |
| proportional | 0 | 285,821 | 23,291,845 | 0 | −0.0312 |
| front | 0 | 315,645 | 24,699,080 | 0 | −0.0315 |
| back | 10 ms | 355,716 | 31,401,340 | 49,783 | −0.0546 |
| proportional | 10 ms | 392,492 | 32,855,612 | 51,755 | −0.0562 |
| front | 10 ms | 425,225 | 34,341,820 | 51,968 | −0.0562 |

The cancel models order the filled quantity as rule 5 says (back < proportional < front) on
every day. With 10 ms of latency the quotes fill more, not less: a quote that has not yet moved
with the touch is filled by trades through it and by crossing depth (rules 3 and 4), and the
equity loss doubles. The P&L attribution of these runs ([execution-metrics.md](execution-metrics.md))
shows how: spread capture turns negative and adverse selection at 1 s rises by about half, the
largest part of the extra loss. Equity is negative on every day in every
configuration. The inventory limit is checked against the filled position when a quote is
placed, so orders already in flight can take the position past it (at most 1,196 USD with
10 ms of latency).

## What a replay cannot show

- Own orders do not move other participants or the price, and taking liquidity does not remove
  it from later book updates.
- The real queue position is unknown: level-2 data has no order ids. The three cancel models
  bracket it from optimistic (front) to pessimistic (back); fills under rule 3 and rule 4 assume
  the aggressor or the seller would have traded with the own order.
- Hidden and iceberg orders, and trades not shown in the book, are not modelled.
- Latency is one number on the collector's clock, the same for orders and cancels.
- During a gap in the collector's feed nothing is known; own orders are cancelled at the
  resynchronising snapshot.
- The 12 days are the first day of each month, not a continuous series.
