"""The Rust backtester's replay against the Python pipeline on generated feeds.

Needs the `sentinel-backtest` program (``cargo build --release -p sentinel-backtest``); the
tests are skipped without it unless ``SENTINEL_REQUIRE_ENGINE=1``.
"""

from __future__ import annotations

import gzip
import os
import random
import shutil
from pathlib import Path

import numpy as np
import pytest

from sentinel_analysis.data.events import aggressive_events
from sentinel_analysis.data.l2_pipeline import read_trades, reconstruct_file
from sentinel_analysis.data.replay_check import (
    find_binary,
    python_events,
    run_replay,
    rust_events_comparable,
)


def _binary() -> Path:
    try:
        return find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip("sentinel-backtest not built")


L2_HEADER = "exchange,symbol,timestamp,local_timestamp,is_snapshot,side,price,amount"
TRADE_HEADER = "exchange,symbol,timestamp,local_timestamp,id,side,price,amount"


def _price(p2: int) -> str:
    return f"{p2 // 2}.5" if p2 % 2 else f"{p2 // 2}"


def generate(seed: int) -> tuple[str, str]:
    """A feed with snapshots mid-stream, deletes, negative amounts, off-grid prices, unknown
    sides, groups sharing a receive time, sweeps and trades at book receive times."""
    rng = random.Random(seed)
    l2, trades = [L2_HEADER], [TRADE_HEADER]
    t, ex = 1_000_000, 999_000
    trade_id = 1

    def snapshot(loc: int, exts: int) -> list[str]:
        mid = rng.randint(190, 210)
        block = []
        for k in range(1, rng.randint(2, 8)):
            block.append(f"bid,{_price(mid - k)},{rng.randint(1, 9) * 10}")
            block.append(f"ask,{_price(mid + k)},{rng.randint(1, 9) * 10}")
        l2.extend(f"d,s,{exts},{loc},true,{b}" for b in block)
        return block

    block = snapshot(t, ex)
    # The same snapshot again with nothing in between: the touch does not change, but a new
    # segment starts and must be recorded.
    t += 7
    l2.extend(f"d,s,{ex},{t},true,{b}" for b in block)
    for _ in range(rng.randint(50, 400)):
        t += rng.choice([0, 1, 5, 40, 300])
        ex += rng.choice([-2000, 0, 1000, 1000, 3000])
        r = rng.random()
        if r < 0.04:
            snapshot(t, ex)
            continue
        for _ in range(rng.randint(1, 4)):
            side = rng.choice(["bid", "ask", "bid", "ask", "other"] if r < 0.1 else ["bid", "ask"])
            p2 = rng.randint(180, 220)
            price = f"{p2 / 2:.2f}" if rng.random() > 0.03 else f"{p2 // 2}.25"
            amount = rng.choice([0, 0, 10, 20, 50, 70, -10 if rng.random() < 0.05 else 30])
            l2.append(f"d,s,{ex},{t},false,{side},{price},{amount}")
        # Trades: some at this book receive time, some later; sweeps share a timestamp.
        if rng.random() < 0.5:
            tt = t + rng.choice([0, 0, 1, 2])
            tex = ex + rng.choice([0, 1000])
            taker = rng.choice(["buy", "sell"])
            for _ in range(rng.randint(1, 3)):
                p2 = rng.randint(185, 215)
                price = _price(p2) if rng.random() > 0.05 else f"{p2 // 2}.37"
                trades.append(f"d,s,{tex},{tt},{trade_id},{taker},{price},{rng.randint(1, 9) * 10}")
                trade_id += rng.choice([1, 1, 2])
    return "\n".join(l2) + "\n", "\n".join(trades) + "\n"


def python_outputs(l2: Path, tr: Path) -> tuple[np.ndarray, np.ndarray]:
    _, top, _ = reconstruct_file(l2)
    ev = python_events(aggressive_events(read_trades(tr)))
    return top.astype(np.int64), ev


@pytest.mark.parametrize("seed", range(24))
def test_rust_replay_equals_python_on_generated_feeds(seed: int, tmp_path: Path) -> None:
    binary = _binary()
    l2_text, tr_text = generate(seed)
    variants = [("plain", tmp_path / "l2.csv", tmp_path / "tr.csv", None)]
    if shutil.which("gzip"):
        variants.append(("gzip", tmp_path / "l2.csv.gz", tmp_path / "tr.csv.gz", None))
    for name, l2, tr, decompress in variants:
        if name == "plain":
            l2.write_text(l2_text, encoding="utf-8")
            tr.write_text(tr_text, encoding="utf-8")
        else:
            l2.write_bytes(gzip.compress(l2_text.encode()))
            tr.write_bytes(gzip.compress(tr_text.encode()))
        py_top, py_ev = python_outputs(l2, tr)
        work = tmp_path / name
        work.mkdir()
        counters, top, ev = run_replay(binary, l2, tr, work, decompress)
        assert np.array_equal(top, py_top), name
        assert np.array_equal(rust_events_comparable(ev), py_ev), name
        assert counters["events"] == len(py_ev)


def test_the_generator_covers_the_cases() -> None:
    """At least one generated feed has each feature the comparison is meant to cover."""
    text = "".join(a + b for a, b in (generate(s) for s in range(24)))
    for needle in (",other,", ".25,", ",-10\n", ".37,"):
        assert needle in text, needle
    l2 = [generate(s)[0] for s in range(24)]
    mid_snapshots = sum(
        len({line.split(",")[3] for line in feed.splitlines()[1:] if ",true," in line}) > 1
        for feed in l2
    )
    assert mid_snapshots >= 5
