"""Tests for the level-2 reconstruction, the event definition and the daily pipeline."""

import gzip
import hashlib
import json
import random

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.data.book import NO_PRICE, BookReconstructor
from sentinel_analysis.data.events import aggressive_events, attach_touch, mark_stale
from sentinel_analysis.data.l2_pipeline import process_day, reconstruct_file

GAP = 1_000_000


def feed(rec, rows):
    """rows: (local, ts, snap, bid, price2, amount) tuples."""
    cols = list(zip(*rows)) if rows else [[]] * 6
    rec.process(*[list(c) for c in cols])


def make_feed(seed, messages=400, start_local=1_000_000_000):
    """A random book with known updates. Returns (rows, truth_books_per_message).

    The first message is a snapshot; after it every message changes 1-3 levels near 1000.
    truth[i] = (bids, asks) after message i (the book as it should be reconstructed).
    """
    rng = random.Random(seed)
    bids = {1000 - k: rng.randint(1, 50) for k in range(1, 30)}
    asks = {1000 + k: rng.randint(1, 50) for k in range(1, 30)}
    rows = []
    truth = []
    local = start_local
    for p, a in bids.items():
        rows.append((local, local // 1000, True, True, p, a))
    for p, a in asks.items():
        rows.append((local, local // 1000, True, False, p, a))
    truth.append((dict(bids), dict(asks)))
    for _ in range(messages):
        local += rng.randint(1, 5000)
        for _ in range(rng.randint(1, 3)):
            bid = rng.random() < 0.5
            book = bids if bid else asks
            p = (1000 - rng.randint(1, 35)) if bid else (1000 + rng.randint(1, 35))
            if rng.random() < 0.4:
                a = 0
                book.pop(p, None)
            else:
                a = rng.randint(1, 80)
                book[p] = a
            rows.append((local, local // 1000, False, bid, p, a))
        truth.append((dict(bids), dict(asks)))
    return rows, truth


def test_reconstruction_equals_known_book_after_every_message():
    rows, truth = make_feed(1)
    rec = BookReconstructor(gap_us=GAP)
    i = 0
    for k, (expected_bids, expected_asks) in enumerate(truth):
        loc = rows[i][0]
        j = i
        while j < len(rows) and rows[j][0] == loc:
            j += 1
        feed(rec, rows[i:j])
        i = j
        if k >= 1:  # the snapshot (message 0) is applied once the next message starts
            assert rec.bids == expected_bids and rec.asks == expected_asks
            bp, bs, ap, asz = rec.best()
            assert (bp, bs) == (max(expected_bids), expected_bids[max(expected_bids)])
            assert (ap, asz) == (min(expected_asks), expected_asks[min(expected_asks)])
    rec.finish()
    assert rec.counters.crossed_groups == 0


def test_touch_series_matches_known_book_at_every_group():
    rows, truth = make_feed(2)
    rec = BookReconstructor(gap_us=GAP)
    feed(rec, rows)
    rec.finish()
    # Replay the truth: the touch recorded for each group equals the true touch, and only
    # changes are recorded.
    locals_ = sorted({r[0] for r in rows})
    expected = []
    last = None
    for loc, (b, a) in zip(locals_, truth):
        t = (max(b), b[max(b)], min(a), a[min(a)])
        if t != last:
            expected.append((loc, *t))
            last = t
    got = [(t[0], *t[2:6]) for t in rec.top]
    assert got == expected


def test_matching_snapshot_agrees():
    rows, truth = make_feed(3)
    rec = BookReconstructor(gap_us=GAP)
    feed(rec, rows)
    loc = rows[-1][0] + 10
    snap = [(loc, loc // 1000, True, True, p, a) for p, a in truth[-1][0].items()]
    snap += [(loc, loc // 1000, True, False, p, a) for p, a in truth[-1][1].items()]
    feed(rec, snap)
    rec.finish()
    mid = [s for s in rec.snapshots if not s.initial]
    assert len(mid) == 1
    assert mid[0].agrees
    assert mid[0].compared_levels >= len(truth[-1][0]) + len(truth[-1][1])


def test_dropped_rows_are_reported_by_the_snapshot_comparison():
    rows, truth = make_feed(4)
    # Plant a gap: drop every row of messages 385-399 (later messages must not overwrite it) that is not a snapshot row.
    locals_ = sorted({r[0] for r in rows})
    lo, hi = locals_[385], locals_[399]
    kept = [r for r in rows if r[2] or not (lo <= r[0] <= hi)]
    rec = BookReconstructor(gap_us=GAP)
    feed(rec, kept)
    loc = rows[-1][0] + 10
    snap = [(loc, loc // 1000, True, True, p, a) for p, a in truth[-1][0].items()]
    snap += [(loc, loc // 1000, True, False, p, a) for p, a in truth[-1][1].items()]
    feed(rec, snap)
    rec.finish()
    mid = [s for s in rec.snapshots if not s.initial]
    assert not mid[0].agrees
    assert mid[0].mismatched_levels > 0


def test_silence_and_resync_are_flagged_and_unflagged_crossing_is_counted():
    rec = BookReconstructor(gap_us=GAP)
    base = 5_000_000_000
    snap = [(base, 1, True, True, 99, 5), (base, 1, True, False, 101, 5)]
    feed(rec, snap)
    feed(rec, [(base + 10, 2, False, True, 100, 7)])
    # silence of exactly the threshold, then a crossing update: flagged, not unflagged
    feed(rec, [(base + 10 + GAP, 3, False, True, 102, 4)])
    assert rec.counters.silence_gaps == 1
    assert rec.silences == [(base + 10 + GAP, GAP)]
    rec.finish()
    assert rec.counters.crossed_groups == 1
    assert rec.counters.crossed_groups_unflagged == 0
    # a crossing with no silence before it is unflagged
    rec2 = BookReconstructor(gap_us=GAP)
    feed(rec2, snap)
    feed(rec2, [(base + 5, 2, False, True, 102, 4)])
    rec2.finish()
    assert rec2.counters.crossed_groups_unflagged == 1


def test_exchange_time_regression_and_absent_delete_are_counted():
    rec = BookReconstructor(gap_us=GAP)
    base = 7_000_000_000
    feed(rec, [(base, 1, True, True, 99, 5), (base, 1, True, False, 101, 5)])
    feed(rec, [(base + 1, 5_000, False, True, 98, 3)])
    feed(rec, [(base + 2, 4_000, False, True, 98, 0)])  # exchange time goes back by 1000
    feed(rec, [(base + 3, 4_001, False, False, 150, 0)])  # delete of a level that is absent
    rec.finish()
    assert rec.counters.exchange_time_regressions == 2
    assert rec.counters.max_regression_us == 1000
    assert rec.counters.deletes_of_absent_level == 1


def test_negative_sizes_are_counted_and_never_enter_the_book():
    rec = BookReconstructor(gap_us=GAP)
    feed(rec, [(1, 1, True, True, 99, 5), (1, 1, True, True, 98, -3), (1, 1, True, False, 101, 5)])
    feed(rec, [(2, 2, False, False, 102, -4)])
    rec.finish()
    assert rec.counters.negative_amounts == 2
    assert rec.bids == {99: 5} and rec.asks == {101: 5}


def test_empty_side_and_snapshot_replaces_book():
    rec = BookReconstructor(gap_us=GAP)
    feed(rec, [(1, 1, True, True, 99, 5)])
    rec.finish()
    assert rec.best() == (99, 5, NO_PRICE, 0)
    rec2 = BookReconstructor(gap_us=GAP)
    feed(rec2, [(1, 1, True, True, 99, 5), (1, 1, True, False, 101, 5)])
    feed(rec2, [(2, 1, True, True, 90, 1), (2, 1, True, False, 95, 1)])
    rec2.finish()
    assert rec2.bids == {90: 1} and rec2.asks == {95: 1}


def test_events_group_trades_by_timestamp_and_side():
    trades = pd.DataFrame(
        {
            "timestamp": [1000, 1000, 1000, 2000, 2000, 3000, 3000],
            "local_timestamp": [1100, 1101, 1102, 2100, 2101, 3100, 3101],
            "id": [1, 2, 3, 4, 5, 7, 9],
            "side": ["buy", "buy", "buy", "sell", "buy", "buy", "buy"],
            "price": [100.0, 100.5, 101.0, 99.5, 100.0, 100.0, 100.0],
            "amount": [10, 20, 30, 5, 5, 1, 3],
        }
    )
    ev = aggressive_events(trades)
    assert ev["n_trades"].tolist() == [3, 1, 1, 2]
    assert ev["side"].tolist() == ["buy", "sell", "buy", "buy"]
    assert ev["size"].tolist() == [60.0, 5.0, 5.0, 4.0]
    assert ev["first_price"].tolist()[0] == 100.0 and ev["last_price"].tolist()[0] == 101.0
    assert abs(ev["vwap"].iloc[0] - (1000 + 2010 + 3030) / 60) < 1e-12
    assert ev["ids_consecutive"].tolist() == [True, True, True, False]  # ids 7 and 9 skip 8
    assert ev["local_ts_us"].tolist() == [1100, 2100, 2101, 3100]


def test_attach_touch_uses_last_change_strictly_before_the_event():
    trades = pd.DataFrame(
        {
            "timestamp": [10, 20, 30],
            "local_timestamp": [150, 200, 90],
            "id": [1, 2, 3],
            "side": ["buy", "sell", "buy"],
            "price": [101.0, 100.0, 101.0],
            "amount": [1, 1, 1],
        }
    )
    top = np.array(
        [
            [100, 0, 200, 5, 202, 6, 0],  # bid 100.0 / ask 101.0
            [200, 0, 202, 7, 204, 8, 1],  # at the second event's receive time: not yet visible
        ],
        dtype=np.int64,
    )
    ev = attach_touch(aggressive_events(trades), top)
    assert ev["pre_bid_px"].iloc[0] == 100.0 and ev["pre_ask_px"].iloc[0] == 101.0
    assert ev["pre_bid_px"].iloc[1] == 100.0  # strictly before 200 -> first change
    assert np.isnan(ev["pre_bid_px"].iloc[2])  # before any change
    assert ev["segment"].tolist() == [0, 0, -1]
    flagged = mark_stale(ev, [(100, 150)])
    assert flagged["touch_stale"].tolist() == [True, False, False]  # (100, 150] holds 150 only


def test_segments_start_at_each_snapshot_and_first_row_is_recorded():
    rec = BookReconstructor(gap_us=GAP)
    base = 9_000_000_000
    snap = [(base, 1, True, True, 99, 5), (base, 1, True, False, 101, 5)]
    feed(rec, snap)
    feed(rec, [(base + 5, 2, False, True, 98, 3)])  # touch unchanged
    # Same touch in the next snapshot: still recorded as the first row of segment 1.
    feed(rec, [(base + 10, 3, True, True, 99, 5), (base + 10, 3, True, False, 101, 5)])
    feed(rec, [(base + 20, 4, False, True, 98, 4)])
    rec.finish()
    assert [t[6] for t in rec.top] == [0, 1]
    assert [t[0] for t in rec.top] == [base, base + 10]


def _write_day(raw, day, l2_rows, trades_rows):
    l2 = "exchange,symbol,timestamp,local_timestamp,is_snapshot,side,price,amount\n" + "".join(
        f"deribit,BTC-PERPETUAL,{r[1]},{r[0]},{'true' if r[2] else 'false'},"
        f"{'bid' if r[3] else 'ask'},{r[4] / 2},{r[5]}\n"
        for r in l2_rows
    )
    tr = "exchange,symbol,timestamp,local_timestamp,id,side,price,amount\n" + "".join(
        f"deribit,BTC-PERPETUAL,{t[0]},{t[1]},{t[2]},{t[3]},{t[4]},{t[5]}\n" for t in trades_rows
    )
    names = {}
    for kind, text, mname in (
        ("incremental_book_L2", l2, "incremental_book_L2"),
        ("trades", tr, "trades"),
    ):
        fn = f"{kind}_{day}_BTC-PERPETUAL.csv.gz"
        with gzip.open(raw / fn, "wb") as f:
            f.write(text.encode())
        sha = hashlib.sha256((raw / fn).read_bytes()).hexdigest()
        (raw / f"{mname}.manifest.json").write_text(json.dumps({"files": {fn: {"sha256": sha}}}))
        names[kind] = fn
    return names


def test_file_reader_is_independent_of_chunk_size(tmp_path):
    rows, _ = make_feed(5, messages=120)
    raw = tmp_path
    _write_day(raw, "2026-01-01", rows, [])
    path = raw / "incremental_book_L2_2026-01-01_BTC-PERPETUAL.csv.gz"
    a, top_a, _ = reconstruct_file(path, chunk_rows=7)
    b, top_b, _ = reconstruct_file(path, chunk_rows=10_000)
    assert np.array_equal(top_a, top_b)
    assert a.bids == b.bids and a.asks == b.asks
    assert a.counters == b.counters


def test_process_day_is_deterministic_and_checks_the_raw_hash(tmp_path):
    rows, truth = make_feed(6, messages=200)
    loc = rows[-1][0] + 10
    snap = [(loc, loc // 1000, True, True, p, a) for p, a in truth[-1][0].items()]
    snap += [(loc, loc // 1000, True, False, p, a) for p, a in truth[-1][1].items()]
    trades = [
        (1_001_000, rows[5][0] + 1, 1, "buy", 500.5, 10),
        (1_001_000, rows[5][0] + 2, 2, "buy", 501.0, 20),
        (1_002_000, rows[50][0] + 1, 3, "sell", 499.5, 5),
    ]
    raw = tmp_path / "raw"
    raw.mkdir()
    _write_day(raw, "2026-01-01", rows + snap, trades)
    r1 = process_day("2026-01-01", str(raw), str(tmp_path / "o1"))
    r2 = process_day("2026-01-01", str(raw), str(tmp_path / "o2"))
    assert r1["outputs"] == r2["outputs"]
    assert r1["criteria"]["snapshot_agreement"] and r1["criteria"]["no_unflagged_crossed_group"]
    assert r1["snapshots"]["mid_day"] == 1 and r1["snapshots"]["mid_day_agreeing"] == 1
    assert r1["trades"]["trades"] == 3 and r1["trades"]["events"] == 2
    # A corrupted raw file is refused.
    path = raw / "trades_2026-01-01_BTC-PERPETUAL.csv.gz"
    path.write_bytes(path.read_bytes() + b"x")
    with pytest.raises(ValueError, match="SHA-256"):
        process_day("2026-01-01", str(raw), str(tmp_path / "o3"))
