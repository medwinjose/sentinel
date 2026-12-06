"""Aggressive-order events from a trades file.

One event is a run of consecutive trades (file order) with the same exchange timestamp and
the same taker side: one aggressive order sweeping several price levels prints several
trades with one timestamp. Two aggressive orders of the same side inside one millisecond
are merged; the exchange timestamp has a resolution of 1 ms, so they cannot be told apart.
"""

from __future__ import annotations

import numpy as np
import pandas as pd

EVENT_COLUMNS = [
    "ts_us",
    "local_ts_us",
    "side",
    "n_trades",
    "size",
    "first_price",
    "last_price",
    "vwap",
    "first_id",
    "ids_consecutive",
    "pre_bid_px",
    "pre_bid_sz",
    "pre_ask_px",
    "pre_ask_sz",
    "segment",
    "touch_stale",
]


def aggressive_events(trades: pd.DataFrame) -> pd.DataFrame:
    """Group trades into aggressive-order events.

    `trades` has columns timestamp, local_timestamp, id, side ('buy'/'sell'), price, amount,
    in file (receive) order. The result has one row per event; the pre-event touch columns
    are left empty (NaN) for `attach_touch`.
    """
    n = len(trades)
    if n == 0:
        return pd.DataFrame(columns=EVENT_COLUMNS)
    ts = trades["timestamp"].to_numpy(dtype=np.int64)
    side_buy = (trades["side"].to_numpy() == "buy")
    start = np.ones(n, dtype=bool)
    start[1:] = (ts[1:] != ts[:-1]) | (side_buy[1:] != side_buy[:-1])
    idx = np.flatnonzero(start)
    end = np.append(idx[1:], n)
    price = trades["price"].to_numpy(dtype=np.float64)
    amount = trades["amount"].to_numpy(dtype=np.float64)
    ids = trades["id"].to_numpy(dtype=np.int64)
    loc = trades["local_timestamp"].to_numpy(dtype=np.int64)
    notional = price * amount
    csum_a = np.concatenate([[0.0], np.cumsum(amount)])
    csum_n = np.concatenate([[0.0], np.cumsum(notional)])
    size = csum_a[end] - csum_a[idx]
    vwap = (csum_n[end] - csum_n[idx]) / size
    count = end - idx
    first_id = ids[idx]
    last_id = ids[end - 1]
    nan = np.full(len(idx), np.nan)
    return pd.DataFrame(
        {
            "ts_us": ts[idx],
            "local_ts_us": loc[idx],
            "side": np.where(side_buy[idx], "buy", "sell"),
            "n_trades": count.astype(np.int64),
            "size": size,
            "first_price": price[idx],
            "last_price": price[end - 1],
            "vwap": vwap,
            "first_id": first_id,
            "ids_consecutive": (last_id - first_id + 1) == count,
            "pre_bid_px": nan,
            "pre_bid_sz": nan,
            "pre_ask_px": nan,
            "pre_ask_sz": nan,
            "segment": np.full(len(idx), -1, dtype=np.int64),
            "touch_stale": np.zeros(len(idx), dtype=bool),
        }
    )


def attach_touch(events: pd.DataFrame, top: np.ndarray) -> pd.DataFrame:
    """Add the reconstructed touch just before each event.

    `top` is the array of touch changes (columns local_ts, exchange_ts, bid_px2, bid_sz,
    ask_px2, ask_sz, segment, sorted by local_ts). The touch before an event is the last change
    with a receive time strictly before the event's first trade; events before the first
    change keep NaN. Prices are returned in price units (half-ticks / 2).
    """
    out = events.copy()
    if len(top) == 0 or len(out) == 0:
        return out
    pos = np.searchsorted(top[:, 0], out["local_ts_us"].to_numpy(dtype=np.int64), side="left") - 1
    ok = pos >= 0
    safe = np.where(ok, pos, 0)
    for col, j, scale in (
        ("pre_bid_px", 2, 0.5),
        ("pre_bid_sz", 3, 1.0),
        ("pre_ask_px", 4, 0.5),
        ("pre_ask_sz", 5, 1.0),
    ):
        vals = top[safe, j].astype(np.float64) * scale
        empty_px = top[safe, j] < 0 if j in (2, 4) else np.zeros(len(safe), dtype=bool)
        out[col] = np.where(ok & ~empty_px, vals, np.nan)
    out["segment"] = np.where(ok, top[safe, 6], -1)
    return out


def mark_stale(events: pd.DataFrame, intervals: list[tuple[int, int]]) -> pd.DataFrame:
    """Flag events received inside a resynchronisation interval (start, end]: the book was
    not being updated there, so the touch attached to them is not trustworthy."""
    out = events.copy()
    loc = out["local_ts_us"].to_numpy(dtype=np.int64)
    stale = np.zeros(len(out), dtype=bool)
    for start, end in intervals:
        stale |= (loc > start) & (loc <= end)
    out["touch_stale"] = stale
    return out
