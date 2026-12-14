"""Check the Rust backtester's replay against the Python pipeline's outputs.

For each day the `sentinel-backtest replay` program rebuilds the touch and the
aggressive-order events from the raw files; this script compares them row by row with
`book_top_<day>.parquet` and `trade_events_<day>.parquet` and the counts of
`quality_<day>.json`, and writes one JSON report.

    python -m sentinel_analysis.data.replay_check --raw data/raw/tardis/deribit \
        --processed data/processed/tardis/deribit --out docs/evidence/backtest-replay.json
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import tempfile
from pathlib import Path

import numpy as np
import pandas as pd

from sentinel_analysis.data.l2_pipeline import discover_days, l2_name, trades_name

TOP_COLUMNS = 7
# ts, local_ts, buy, n_trades, size, first_id, last_id, first and last price (hundredths),
# ids consecutive
EVENT_COLUMNS = 10


def find_binary() -> Path:
    """`SENTINEL_BACKTEST_BIN`, else the release or debug build of this repository."""
    env = os.environ.get("SENTINEL_BACKTEST_BIN")
    if env:
        return Path(env)
    exe = "sentinel-backtest.exe" if os.name == "nt" else "sentinel-backtest"
    target = Path(__file__).resolve().parents[3] / "engine" / "target"
    for profile in ("release", "debug"):
        p = target / profile / exe
        if p.exists():
            return p
    raise FileNotFoundError(f"{exe} not built; run cargo build --release -p sentinel-backtest")


def run_replay(binary: Path, l2: Path, trades: Path, workdir: Path,
               decompress: str | None = None) -> tuple[dict, np.ndarray, np.ndarray]:
    """Runs the replay; returns its counters and the top and event rows as int64 arrays."""
    top_path, ev_path = workdir / "top.bin", workdir / "events.bin"
    cmd = [str(binary), "replay", "--l2", str(l2), "--trades", str(trades),
           "--top-out", str(top_path), "--events-out", str(ev_path)]
    if decompress:
        cmd += ["--decompress", decompress]
    out = subprocess.run(cmd, check=True, capture_output=True, text=True).stdout
    counters = {}
    for item in out.split():
        k, v = item.split("=", 1)
        counters[k] = v if k.endswith("_fnv") else int(v)
    top = np.fromfile(top_path, dtype="<i8").reshape(-1, TOP_COLUMNS)
    ev = np.fromfile(ev_path, dtype="<i8").reshape(-1, EVENT_COLUMNS)
    return counters, top, ev


def python_top(df: pd.DataFrame) -> np.ndarray:
    """The pipeline's touch rows in the Rust layout (prices in half-units, -1 if empty)."""
    def px2(col: str) -> np.ndarray:
        v = df[col].to_numpy(dtype=np.float64)
        return np.where(np.isnan(v), -1, np.rint(v * 2.0)).astype(np.int64)

    return np.column_stack([
        df["local_ts_us"].to_numpy(np.int64), df["ts_us"].to_numpy(np.int64),
        px2("bid_px"), df["bid_sz"].to_numpy(np.int64),
        px2("ask_px"), df["ask_sz"].to_numpy(np.int64), df["segment"].to_numpy(np.int64),
    ]) if len(df) else np.empty((0, TOP_COLUMNS), dtype=np.int64)


def python_events(df: pd.DataFrame) -> np.ndarray:
    """The pipeline's events in the Rust layout, without the last id (not stored)."""
    if not len(df):
        return np.empty((0, EVENT_COLUMNS - 1), dtype=np.int64)
    size = df["size"].to_numpy(np.float64)
    if not np.all(size == np.rint(size)):
        raise ValueError("non-integer event size")
    return np.column_stack([
        df["ts_us"].to_numpy(np.int64), df["local_ts_us"].to_numpy(np.int64),
        (df["side"].to_numpy() == "buy").astype(np.int64), df["n_trades"].to_numpy(np.int64),
        size.astype(np.int64), df["first_id"].to_numpy(np.int64),
        np.rint(df["first_price"].to_numpy(np.float64) * 100).astype(np.int64),
        np.rint(df["last_price"].to_numpy(np.float64) * 100).astype(np.int64),
        df["ids_consecutive"].to_numpy(bool).astype(np.int64),
    ])


def rust_events_comparable(ev: np.ndarray) -> np.ndarray:
    """Drops the last-id column, which the pipeline does not store."""
    return np.delete(ev, 6, axis=1)


def first_difference(a: np.ndarray, b: np.ndarray) -> int | None:
    """Index of the first differing row, or the shorter length if one is a prefix."""
    n = min(len(a), len(b))
    diff = np.flatnonzero(np.any(a[:n] != b[:n], axis=1))
    if len(diff):
        return int(diff[0])
    return None if len(a) == len(b) else n


def check_day(binary: Path, raw: Path, processed: Path, day: str) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        counters, top, ev = run_replay(binary, raw / l2_name(day), raw / trades_name(day), Path(tmp))
    py_top = python_top(pd.read_parquet(processed / f"book_top_{day}.parquet"))
    py_ev = python_events(pd.read_parquet(processed / f"trade_events_{day}.parquet"))
    rs_ev = rust_events_comparable(ev)
    quality = json.loads((processed / f"quality_{day}.json").read_text(encoding="utf-8"))
    qc = quality["counters"]
    count_keys = ["rows", "groups", "crossed_groups", "off_grid_prices", "unknown_sides",
                  "negative_amounts", "deletes_of_absent_level"]
    counts_equal = {k: counters[k] == qc[k] for k in count_keys}
    counts_equal["trades"] = counters["trades"] == quality["trades"]["trades"]
    counts_equal["events"] = counters["events"] == quality["trades"]["events"]
    counts_equal["snapshot_blocks"] = counters["snapshot_blocks"] == quality["snapshots"]["blocks"]
    top_diff = first_difference(top, py_top)
    ev_diff = first_difference(rs_ev, py_ev)
    return {
        "day": day,
        "touch_rows": {"rust": len(top), "pipeline": len(py_top)},
        "events": {"rust": len(rs_ev), "pipeline": len(py_ev)},
        "trades": counters["trades"],
        "book_rows": counters["rows"],
        "touch_equal": top_diff is None,
        "touch_first_difference": top_diff,
        "events_equal": ev_diff is None,
        "events_first_difference": ev_diff,
        "counts_equal": counts_equal,
        "all_equal": top_diff is None and ev_diff is None and all(counts_equal.values()),
    }


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path, required=True)
    ap.add_argument("--processed", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--days", nargs="*")
    a = ap.parse_args(argv)
    binary = find_binary()
    days = a.days or discover_days(a.raw)
    results = []
    for day in days:
        r = check_day(binary, a.raw, a.processed, day)
        results.append(r)
        print(f"{day} touch {r['touch_rows']['rust']} equal {r['touch_equal']} events "
              f"{r['events']['rust']} equal {r['events_equal']} counts equal "
              f"{all(r['counts_equal'].values())}", flush=True)
    report = {
        "description": "Rust replay compared row by row with the Python pipeline's outputs",
        "days": results,
        "all_days_equal": all(r["all_equal"] for r in results),
    }
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"all days equal: {report['all_days_equal']}")
    return 0 if report["all_days_equal"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
