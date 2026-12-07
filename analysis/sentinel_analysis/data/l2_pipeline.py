"""Daily pipeline: raw Tardis L2 and trades files -> reconstructed touch, events, quality.

For each day it checks the raw files against the SHA-256 of the raw manifests, rebuilds the
book from the incremental rows (`book.BookReconstructor`), writes the touch series and the
aggressive-order events as Parquet, and a quality JSON with the snapshot, crossed-book and
gap checks. One manifest per derived dataset lists every output with its SHA-256 and the
raw inputs it came from.

    python -m sentinel_analysis.data.l2_pipeline --raw data/raw/tardis/deribit \
        --out data/processed/tardis/deribit --workers 4
"""

from __future__ import annotations

import argparse
import json
from concurrent.futures import ProcessPoolExecutor
from datetime import datetime, timezone
from pathlib import Path

import numpy as np
import pandas as pd
import pyarrow as pa
import pyarrow.parquet as pq

from sentinel_analysis.data.book import BookReconstructor
from sentinel_analysis.data.events import aggressive_events, attach_touch, mark_stale
from sentinel_analysis.data.manifest import compute_file_sha256

SYMBOL = "BTC-PERPETUAL"
GAP_US = 1_000_000
CHUNK_ROWS = 2_000_000
PARQUET_COMPRESSION = "zstd"


def l2_name(day: str) -> str:
    return f"incremental_book_L2_{day}_{SYMBOL}.csv.gz"


def trades_name(day: str) -> str:
    return f"trades_{day}_{SYMBOL}.csv.gz"


def reconstruct_file(path: Path, gap_us: int = GAP_US, chunk_rows: int = CHUNK_ROWS):
    """Replay one L2 file. Returns (reconstructor, touch array, extra counters)."""
    rec = BookReconstructor(gap_us=gap_us)
    parts: list[np.ndarray] = []
    off_grid = 0
    unknown_side = 0
    cols = ["timestamp", "local_timestamp", "is_snapshot", "side", "price", "amount"]
    for chunk in pd.read_csv(path, usecols=cols, chunksize=chunk_rows):
        side = chunk["side"].to_numpy()
        is_bid = side == "bid"
        known = is_bid | (side == "ask")
        price2 = chunk["price"].to_numpy(dtype=np.float64) * 2.0
        grid = price2 == np.rint(price2)
        amount = chunk["amount"].to_numpy(dtype=np.float64)
        if not np.all(amount == np.rint(amount)):
            raise ValueError(f"{path.name}: non-integer amounts are not supported")
        keep = known & grid
        unknown_side += int((~known).sum())
        off_grid += int((known & ~grid).sum())
        if not keep.all():
            chunk = chunk[keep]
            is_bid = is_bid[keep]
            price2 = price2[keep]
            amount = amount[keep]
        rec.process(
            chunk["local_timestamp"].tolist(),
            chunk["timestamp"].tolist(),
            chunk["is_snapshot"].tolist(),
            is_bid.tolist(),
            np.rint(price2).astype(np.int64).tolist(),
            amount.astype(np.int64).tolist(),
        )
        rows = rec.drain_top()
        if rows:
            parts.append(np.asarray(rows, dtype=np.int64))
    rec.finish()
    rows = rec.drain_top()
    if rows:
        parts.append(np.asarray(rows, dtype=np.int64))
    top = np.concatenate(parts) if parts else np.empty((0, 7), dtype=np.int64)
    rec.counters.off_grid_prices += off_grid
    return rec, top, {"unknown_sides": unknown_side}


def read_trades(path: Path) -> pd.DataFrame:
    return pd.read_csv(
        path, usecols=["timestamp", "local_timestamp", "id", "side", "price", "amount"]
    )


def trade_checks(trades: pd.DataFrame, events: pd.DataFrame) -> dict:
    ids = trades["id"].to_numpy(dtype=np.int64)
    ts = trades["timestamp"].to_numpy(dtype=np.int64)
    loc = trades["local_timestamp"].to_numpy(dtype=np.int64)
    out = {
        "trades": len(trades),
        "events": len(events),
        "ids_strictly_increasing": bool(np.all(np.diff(ids) > 0)),
        "duplicate_ids": int(len(ids) - len(np.unique(ids))),
        "exchange_time_decreases": int((np.diff(ts) < 0).sum()),
        "receive_time_decreases": int((np.diff(loc) < 0).sum()),
        "events_with_gap_in_ids": int((~events["ids_consecutive"]).sum()),
        "trades_per_event_max": int(events["n_trades"].max()) if len(events) else 0,
        "events_with_one_trade": int((events["n_trades"] == 1).sum()),
    }
    ok = events["pre_bid_px"].notna() & events["pre_ask_px"].notna()
    out["events_with_touch"] = int(ok.sum())
    buy = events["side"] == "buy"
    # Share of events whose first price is at or beyond the opposite touch just before them.
    at_touch_buy = (events["first_price"] >= events["pre_ask_px"]) & ok & buy
    at_touch_sell = (events["first_price"] <= events["pre_bid_px"]) & ok & ~buy
    out["events_first_price_at_or_through_touch"] = int((at_touch_buy | at_touch_sell).sum())
    return out


def process_day(day: str, raw_dir: str, out_dir: str, verify_raw: bool = True) -> dict:
    raw, out = Path(raw_dir), Path(out_dir)
    out.mkdir(parents=True, exist_ok=True)
    l2_path, tr_path = raw / l2_name(day), raw / trades_name(day)
    raw_hashes = {}
    for path, manifest in (
        (l2_path, raw / "incremental_book_L2.manifest.json"),
        (tr_path, raw / "trades.manifest.json"),
    ):
        recorded = json.loads(manifest.read_text(encoding="utf-8"))["files"][path.name]["sha256"]
        if verify_raw:
            actual = compute_file_sha256(path)
            if actual != recorded:
                raise ValueError(f"{path.name}: SHA-256 differs from the raw manifest")
        raw_hashes[path.name] = recorded

    rec, top, extra = reconstruct_file(l2_path)
    trades = read_trades(tr_path)
    # A mid-day snapshot is a resubscription: nothing was received between the last row
    # before it and the snapshot, so the touch of events in that interval is stale.
    resyncs = [
        (s.local_timestamp - s.silence_before_us, s.local_timestamp)
        for s in rec.snapshots
        if not s.initial
    ]
    events = mark_stale(attach_touch(aggressive_events(trades), top), resyncs)

    top_df = pd.DataFrame(
        {
            "local_ts_us": top[:, 0],
            "ts_us": top[:, 1],
            "bid_px": np.where(top[:, 2] < 0, np.nan, top[:, 2] / 2.0),
            "bid_sz": top[:, 3],
            "ask_px": np.where(top[:, 4] < 0, np.nan, top[:, 4] / 2.0),
            "ask_sz": top[:, 5],
            "segment": top[:, 6],
        }
    )
    top_path = out / f"book_top_{day}.parquet"
    ev_path = out / f"trade_events_{day}.parquet"
    pq.write_table(pa.Table.from_pandas(top_df, preserve_index=False), top_path,
                   compression=PARQUET_COMPRESSION)
    pq.write_table(pa.Table.from_pandas(events, preserve_index=False), ev_path,
                   compression=PARQUET_COMPRESSION)

    snaps = rec.snapshots
    mid_day = [s for s in snaps if not s.initial]
    # Every mid-day snapshot agrees, or has a silence of at least GAP_US right before it.
    snapshot_failures = [
        s.local_timestamp
        for s in mid_day
        if not s.agrees and s.silence_before_us < GAP_US
    ]
    c = rec.counters
    reg = np.asarray(rec.regressions, dtype=np.int64)
    report = {
        "day": day,
        "symbol": SYMBOL,
        "created_at": datetime.now(timezone.utc).isoformat(),
        "raw_sha256": raw_hashes,
        "gap_threshold_us": GAP_US,
        "counters": (c.__dict__ | extra)
        | {"gaps_by_threshold_us": {str(k): v for k, v in c.gaps_by_threshold_us.items()}},
        "touch_rows": len(top),
        "snapshots": {
            "blocks": len(snaps),
            "mid_day": len(mid_day),
            "mid_day_agreeing": sum(s.agrees for s in mid_day),
            "mid_day_with_mismatch": sum(not s.agrees for s in mid_day),
            "mismatched_levels_total": sum(s.mismatched_levels for s in mid_day),
            "compared_levels_total": sum(s.compared_levels for s in mid_day),
            "detail": [s.__dict__ | {"agrees": s.agrees} for s in snaps],
        },
        "silences": [{"local_ts_us": a, "length_us": b} for a, b in rec.silences],
        "exchange_time_regressions": {
            "count": len(reg),
            "median_us": int(np.median(reg)) if len(reg) else 0,
            "max_us": int(reg.max()) if len(reg) else 0,
        },
        "trades": trade_checks(trades, events),
        "events_with_stale_touch": int(events["touch_stale"].sum()),
        "criteria": {
            "snapshot_agreement": not snapshot_failures,
            "failing_snapshots": snapshot_failures,
            "no_unflagged_crossed_group": c.crossed_groups_unflagged == 0,
            "trade_ids_strictly_increasing": bool(
                np.all(np.diff(trades["id"].to_numpy(dtype=np.int64)) > 0)
            ),
        },
        "outputs": {
            top_path.name: {"rows": len(top_df), "sha256": compute_file_sha256(top_path)},
            ev_path.name: {"rows": len(events), "sha256": compute_file_sha256(ev_path)},
        },
    }
    qpath = out / f"quality_{day}.json"
    qpath.write_text(json.dumps(report, indent=2, sort_keys=True), encoding="utf-8")
    return report


def write_manifests(out: Path, days: list[str], reports: dict[str, dict]) -> list[Path]:
    """One manifest per derived dataset (book_top, trade_events)."""
    written = []
    for name, key in (("book_top", "book_top"), ("trade_events", "trade_events")):
        files = {}
        inputs = {}
        for d in days:
            fname = f"{key}_{d}.parquet"
            files[fname] = reports[d]["outputs"][fname]
            inputs.update(reports[d]["raw_sha256"])
        m = {
            "dataset": f"deribit_btc-perpetual_{name}",
            "derived_from": "Tardis.dev first-of-month samples (research use; derived statistics only)",
            "event_order": "receive order (local_timestamp)",
            "files": files,
            "raw_inputs_sha256": inputs,
            "created_at": datetime.now(timezone.utc).isoformat(),
        }
        p = out / f"{name}.manifest.json"
        p.write_text(json.dumps(m, indent=2, sort_keys=True), encoding="utf-8")
        written.append(p)
    return written


def discover_days(raw: Path) -> list[str]:
    prefix, suffix = "incremental_book_L2_", f"_{SYMBOL}.csv.gz"
    return sorted(
        p.name[len(prefix):-len(suffix)] for p in raw.glob(f"{prefix}*{suffix}")
    )


def _worker(args):
    return process_day(*args)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--days", nargs="*", help="YYYY-MM-DD; default every day found")
    ap.add_argument("--workers", type=int, default=2)
    ap.add_argument("--skip-verify", action="store_true", help="do not re-hash the raw files")
    a = ap.parse_args(argv)
    days = a.days or discover_days(a.raw)
    jobs = [(d, str(a.raw), str(a.out), not a.skip_verify) for d in days]
    if a.workers > 1:
        with ProcessPoolExecutor(max_workers=a.workers) as ex:
            results = list(ex.map(_worker, jobs))
    else:
        results = [_worker(j) for j in jobs]
    reports = dict(zip(days, results))
    write_manifests(a.out, days, reports)
    for d in days:
        r = reports[d]
        s = r["snapshots"]
        print(
            f"{d} rows {r['counters']['rows']} touch {r['touch_rows']} events "
            f"{r['trades']['events']} snapshots mid-day {s['mid_day']} agreeing "
            f"{s['mid_day_agreeing']} snapshots-agree {r['criteria']['snapshot_agreement']} "
            f"no-crossed {r['criteria']['no_unflagged_crossed_group']}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
