# Market-data pipeline

The pipeline rebuilds the top of the order book and the aggressive-order events from licensed
level-2 data and checks the result. It is a reference implementation in Python
(`analysis/sentinel_analysis/data/`); the Rust order book keeps individual orders, and level-2
data has none, so it is not used here. The backtester replays the same files at full depth in
Rust with the same rules and is checked against this pipeline row by row
([backtester.md](backtester.md)).

## Data

Deribit BTC-PERPETUAL, `incremental_book_L2` and `trades`, the first day of each month from
2025-12-01 to 2026-11-01 (12 days, not consecutive), from the free sample files of Tardis.dev.
The raw files stay on the local machine and are not redistributed; only statistics derived from
them are published. 351,665,472 book rows and 1,530,433 trades.

Each L2 file is in receive order (`local_timestamp`, microseconds). Rows with `is_snapshot` set
form a block that replaces the book; any other row sets the size of one price level, and size 0
deletes it. There are no sequence numbers in the files.

## What it does

```
python -m sentinel_analysis.data.l2_pipeline --raw data/raw/tardis/deribit \
    --out data/processed/tardis/deribit --workers 4
```

For each day it checks the raw files against the SHA-256 in the raw manifests, replays the book
(`book.py`), and writes to the output directory:

- `book_top_<day>.parquet`: the best bid and ask (price and size), one row for each message
  group in which one of the four changed, with a `segment` number that starts at each snapshot
  block. The first row of a segment is always written; its change from the previous row is a
  resynchronisation, not a market event.
- `trade_events_<day>.parquet`: one row per aggressive order, with the touch just before it.
- `quality_<day>.json`: every check below, with counts.
- `book_top.manifest.json`, `trade_events.manifest.json`: one manifest per dataset, with the
  SHA-256 of every output and of every raw input.

**Event definition.** One aggressive order is a run of consecutive trades with the same exchange
timestamp and the same taker side; one order sweeping several price levels prints several
trades with one timestamp. Two aggressive orders of the same side inside one millisecond are
merged, because the exchange timestamp has a resolution of 1 ms. The touch attached to an event
is the last recorded change with a receive time strictly before the event's first trade.

**Order.** Receive order is used throughout. The exchange timestamp goes backwards in some files
(up to 1.84 s); each regression is counted with its size and nothing is reordered.

## Checks

- **Snapshot agreement.** Before a mid-day snapshot replaces the book, the replayed book is
  compared with it over the price range the snapshot covers; a level is a mismatch if the sizes
  differ.
- **Crossed book.** The best bid must stay below the best ask at the end of each message group.
- **Gaps.** Silence of at least one second between message groups, snapshot blocks after the
  first of the day, regressions of the exchange timestamp, off-grid prices, negative sizes,
  deletes of a level that is not in the book.
- **Trades.** Trade ids strictly increasing, no duplicates.

## Results

| Day | L2 rows | Touch rows | Trades | Events | Mid-day snapshots | Longest silence (s) | Exchange-time regressions |
|---|---|---|---|---|---|---|---|
| 2025-12-01 | 49,519,126 | 4,657,221 | 173,943 | 84,354 | 5 | 10.7 | 0 |
| 2026-01-01 | 13,595,402 | 1,392,334 | 63,927 | 43,213 | 3 | 8.7 | 0 |
| 2026-02-01 | 46,046,304 | 3,760,974 | 149,742 | 78,887 | 1 | 12.8 | 0 |
| 2026-03-01 | 44,175,390 | 4,564,226 | 123,852 | 56,584 | 3 | 12.1 | 0 |
| 2026-04-01 | 41,210,516 | 3,073,614 | 94,990 | 44,533 | 14 | 11.9 | 0 |
| 2026-05-01 | 24,108,341 | 2,479,998 | 128,741 | 53,359 | 16 | 11.9 | 0 |
| 2026-06-01 | 30,513,900 | 3,135,243 | 100,842 | 51,223 | 15 | 12.8 | 0 |
| 2026-07-01 | 42,368,218 | 3,671,340 | 97,394 | 50,331 | 19 | 13.2 | 0 |
| 2026-08-01 | 12,587,804 | 908,399 | 31,473 | 19,976 | 16 | 14.8 | 164 |
| 2026-09-01 | 18,381,461 | 579,222 | 93,563 | 56,083 | 22 | 10,049.9 | 1,253 |
| 2026-10-01 | 19,931,458 | 1,022,802 | 280,411 | 131,485 | 27 | 1,294.6 | 217,657 |
| 2026-11-01 | 9,227,552 | 570,528 | 191,555 | 52,669 | 6 | 3.6 | 74,866 |

- **No crossed book** in any of the 12 days (0 crossed message groups).
- **Snapshots do not agree with the replayed book: 0 of 147 mid-day snapshots match.** Every
  one is preceded by a receive gap of at least 0.39 s, and no trade was received inside any gap
  interval (0 of 722,697 events fall in one): the collector's connection was down and resubscribed, so the
  incremental rows of that interval are missing. The mismatch (2 to 434 levels of about 2,000)
  measures what changed while nothing was received, not an error of the replay: a second,
  independently written implementation reproduces the counts of 2026-11-01 exactly
  (`crosscheck.py`). Each snapshot therefore starts a new `segment`, and the book is only
  trusted within a segment. Gaps are not recoverable from the files. 2026-09-01 has one hole of
  about 2.8 hours in both feeds.
- **Trades.** Trade ids are strictly increasing with no duplicates in every file. The first
  price of an event is at or through the touch recorded just before it in 86.1 % of 722,697
  events; the rest trade after the book update that consumed the level was received (the two
  feeds are separate messages).

## Limits

- No sequence numbers exist in the files, so a lost message that is not followed by a snapshot
  cannot be detected except through a crossed book or a later snapshot.
- Only the best bid and ask are stored; the backtester keeps the full depth
  ([backtester.md](backtester.md)).
- Trades are not reconciled with the depletion of the levels they hit.
- Two same-side aggressive orders within one millisecond count as one event.
- The days are the first of each month; nothing here is a continuous series.

## Tests

`analysis/tests/test_book.py`: a seeded generator makes a book with known updates and the replay
equals it after every message; planted dropped rows are reported by the snapshot comparison;
silences, crossed books, exchange-time regressions and deletes of absent levels are counted;
results do not depend on the chunk size; the daily outputs are byte-identical across runs and
a raw file that differs from its manifest is refused.

## Three more venues

`venue_quotes.py` reads the `quotes` and `trades` sample files of bitcoin perpetuals on Binance
(USDT-margined), Bybit and OKX for the same twelve days, from the same provider and under the same
terms. They hold the best quotes and the trades directly, so no book is rebuilt. Each file is checked
against the SHA-256 in its manifest; a missing, crossed or non-positive price, a second symbol, or a
receive time that goes back stops the run. A half hour is used only if every venue's quotes arrive
without a pause of more than 10 s and at most one row in a hundred steps back in exchange time.

Quotes are snapshots sent at most once per interval, which differs between the venues and changed
during the year; trades are complete ([price-discovery.md](price-discovery.md#data-and-clocks)).
