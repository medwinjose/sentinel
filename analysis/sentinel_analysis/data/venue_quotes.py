"""Best quotes and trades of several venues from Tardis.dev ``quotes`` and
``trades`` files, and the clock blocks in which every venue is present.

A row has the exchange's own time and the time of arrival at the recorder.
Trades are complete. Quotes are snapshots: a venue sends its best bid and ask
at most once per ``spacing`` milliseconds, which differs between venues and
over the year. The raw files stay on the local machine
(docs/data-pipeline.md); a file that differs from its manifest, or whose rows
break one of the checks below, is refused.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

import numpy as np
import pyarrow as pa
import pyarrow.csv as pacsv

from .manifest import compute_file_sha256

SYMBOLS = {
    "binance-futures": "BTCUSDT",
    "bybit": "BTCUSDT",
    "okex-swap": "BTC-USDT-SWAP",
}
DAY_MS = 86_400_000
BLOCK_MS = 1_800_000
MAX_SILENCE_MS = 10_000
MAX_STEP_BACK_SHARE = 0.01


@dataclass
class Prices:
    """One venue's day in receive order: receive and exchange time in whole
    milliseconds (UTC) and the log price in basis points (the mid of a quote).
    ``spacing`` is the shortest time between two snapshots; None if every
    change is in the file."""

    receive: np.ndarray
    exchange: np.ndarray
    price: np.ndarray
    stepped_back: np.ndarray  # rows whose exchange time is behind an earlier row
    spacing: int | None = None

    def clock(self, name: str) -> np.ndarray:
        return {"exchange": self.exchange, "receive": self.receive}[name]


def _prices(receive_us, exchange_us, price, spacing=None) -> Prices:
    if len(receive_us) == 0:
        raise ValueError("no rows")
    if np.any(np.diff(receive_us) < 0):
        raise ValueError("receive time goes back")
    exchange = exchange_us // 1000
    running = np.maximum.accumulate(exchange)
    return Prices(
        receive=receive_us // 1000,
        exchange=running,
        price=1e4 * np.log(price),
        stepped_back=exchange < running,
        spacing=spacing,
    )


def _mid(bid, ask) -> np.ndarray:
    if not np.all((bid > 0) & (ask > bid)):  # also refuses missing sides
        raise ValueError("a quote is missing, not positive, locked or crossed")
    return (bid + ask) / 2.0


def shortest_spacing(exchange_us: np.ndarray) -> int:
    """The time (ms) that all but one in a hundred rows keep from the row
    before."""
    gaps = np.diff(exchange_us) // 1000
    return int(np.percentile(gaps, 1, method="lower")) if len(gaps) else 0


def _columns(raw: Path, kind: str, venue: str, day: str, prices) -> list[np.ndarray]:
    """Receive time, exchange time and the price columns of one file, checked
    against the manifest beside it."""
    name = f"{kind}_{day}_{SYMBOLS[venue]}.csv.gz"
    path = raw / venue / name
    manifest = json.loads((raw / venue / f"{kind}.manifest.json").read_text("utf-8"))
    if compute_file_sha256(path) != manifest["files"][name]["sha256"]:
        raise ValueError(f"{name} differs from its manifest")
    types = {
        "symbol": pa.string(),
        "local_timestamp": pa.int64(),
        "timestamp": pa.int64(),
        **{c: pa.float64() for c in prices},
    }
    table = pacsv.read_csv(
        path,
        read_options=pacsv.ReadOptions(use_threads=False),
        convert_options=pacsv.ConvertOptions(
            include_columns=list(types), column_types=types
        ),
    )
    if table["symbol"].unique().to_pylist() != [SYMBOLS[venue]]:
        raise ValueError(f"{name} holds another symbol")
    return [table[c].to_numpy() for c in list(types)[1:]]


def load_quotes(raw: Path, venue: str, day: str) -> Prices:
    cols = ("bid_price", "ask_price")
    receive, exchange, bid, ask = _columns(raw, "quotes", venue, day, cols)
    spacing = shortest_spacing(exchange)
    return _prices(receive, exchange, _mid(bid, ask), spacing=spacing)


def load_trades(raw: Path, venue: str, day: str) -> Prices:
    receive, exchange, price = _columns(raw, "trades", venue, day, ("price",))
    if not np.all(price > 0):
        raise ValueError("a trade without a positive price")
    return _prices(receive, exchange, price)


def day_start_ms(day: str) -> int:
    d = datetime.strptime(day, "%Y-%m-%d").replace(tzinfo=timezone.utc)
    return int(d.timestamp() * 1000)


def blocks(
    venues: list[Prices], day: str, trades: list[Prices] = ()
) -> list[tuple[int, int, int]]:
    """(number, start, end) of the half hours in which every venue is usable,
    judged by its quotes (a pause between trades is not a fault):
    none silent for more than ten seconds on the recorder's clock, and exchange
    time stepping back in at most one row in a
    hundred. The first and the last are cut to the time every venue is
    present on both clocks; one cut by more than ten seconds is dropped."""
    first = max(max(q.receive[0], q.exchange[0]) for q in [*venues, *trades])
    last = min(min(q.receive[-1], q.exchange[-1]) for q in [*venues, *trades])
    d0 = day_start_ms(day)
    out = []
    for k in range(DAY_MS // BLOCK_MS):
        s, e = d0 + k * BLOCK_MS, d0 + (k + 1) * BLOCK_MS
        start, end = max(s, first), min(e, last)
        if (start - s) + (e - end) > MAX_SILENCE_MS:
            continue
        if all(_usable(q, start, end) for q in venues):
            out.append((k, int(start), int(end)))
    return out


def _usable(q: Prices, start: int, end: int) -> bool:
    # From the row in force at the start to the first row at or after the end.
    i = int(np.searchsorted(q.receive, start, side="right")) - 1
    j = min(int(np.searchsorted(q.receive, end, side="left")), len(q.receive) - 1)
    rows = slice(i, j + 1)
    return bool(
        np.max(np.diff(q.receive[rows]), initial=0) <= MAX_SILENCE_MS
        and np.mean(q.stepped_back[rows]) <= MAX_STEP_BACK_SHARE
    )


def observations(
    time: np.ndarray,
    price: np.ndarray,
    start: int,
    end: int,
    spacing: int | None = None,
) -> tuple[np.ndarray, np.ndarray]:
    """Times (ms after start) and prices in a block, with one row at each
    change and one where the old price was last known to hold: the row before
    or, for snapshots, ``spacing`` before the change if that is later, since an
    earlier change would have been sent earlier. Rows that only repeat a price
    are left out. The first row is the price in force at the start; of several
    rows in a millisecond the last counts."""
    i = int(np.searchsorted(time, start, side="right")) - 1
    j = int(np.searchsorted(time, end, side="right"))
    if i < 0:
        raise ValueError("no price before the block starts")
    t = np.maximum(time[i:j] - start, 0)
    p = price[i:j]
    keep = np.r_[t[1:] != t[:-1], True]
    t, p = t[keep], p[keep]
    at = np.flatnonzero(p[1:] != p[:-1]) + 1
    held = t[at - 1]
    if spacing is not None:
        held = np.maximum(held, t[at] - spacing)
    times = np.r_[t[0], np.column_stack([held, t[at]]).ravel()]
    prices = np.r_[p[0], np.column_stack([p[at - 1], p[at]]).ravel()]
    keep = np.r_[True, times[1:] > times[:-1]]
    return times[keep], prices[keep]
