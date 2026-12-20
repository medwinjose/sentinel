"""Run the Rust backtester's example quoting strategy over every day and collect the results.

Each day is one pass of `sentinel-backtest run` over the raw files, with one simulated
exchange per cancel model and latency. The output is derived statistics only (counts, fills,
position, cash, the P&L attribution and the markout curve), as the data licence allows.

    python -m sentinel_analysis.backtest --raw data/raw/tardis/deribit \
        --out docs/evidence/backtest-attribution.json
"""

from __future__ import annotations

import argparse
import json
import subprocess
from pathlib import Path

from sentinel_analysis.data.l2_pipeline import discover_days, l2_name, trades_name
from sentinel_analysis.data.replay_check import find_binary

TEXT_KEYS = {"strategy", "model", "touch_fnv"}

# Fields of a `curve_<horizon>us` value, in order (see `metric_fields` in the backtester).
CURVE_FIELDS = ("fills", "qty", "realised_spread", "adverse_selection", "price_markout",
                "price_markout_maker", "price_markout_taker", "adverse_selection_maker",
                "adverse_selection_taker", "censored")


def parse_curve(v: str) -> dict:
    """One markout-curve value: colon-separated numbers named by CURVE_FIELDS."""
    parts = v.split(":")
    if len(parts) != len(CURVE_FIELDS):
        raise ValueError(f"curve value with {len(parts)} fields: {v!r}")
    return {k: (int(x) if k in ("fills", "qty", "censored") else float(x))
            for k, x in zip(CURVE_FIELDS, parts)}


def parse_line(line: str) -> dict:
    """One `key=value` output line; numbers become int or float, `none` becomes None, and
    the markout curve is collected under `curve`, keyed by the horizon in microseconds."""
    out: dict = {}
    for item in line.split():
        k, v = item.split("=", 1)
        if k.startswith("curve_") and k.endswith("us"):
            out.setdefault("curve", {})[k[len("curve_"):-len("us")]] = parse_curve(v)
        elif k in TEXT_KEYS:
            out[k] = v
        elif v == "none":
            out[k] = None
        else:
            try:
                out[k] = int(v)
            except ValueError:
                out[k] = float(v)
    return out


def run_day(binary: Path, raw: Path, day: str, options: list[str]) -> list[dict]:
    cmd = [str(binary), "run", "--l2", str(raw / l2_name(day)),
           "--trades", str(raw / trades_name(day)), *options]
    out = subprocess.run(cmd, check=True, capture_output=True, text=True).stdout
    return [parse_line(line) | {"day": day} for line in out.splitlines() if line.strip()]


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--days", nargs="*")
    ap.add_argument("--models", default="back,proportional,front")
    ap.add_argument("--latencies-us", default="0,10000")
    ap.add_argument("--qty", type=int, default=100)
    ap.add_argument("--max-position", type=int, default=1000)
    ap.add_argument("--maker-fee-bp", type=float, default=0.0)
    ap.add_argument("--taker-fee-bp", type=float, default=0.0)
    ap.add_argument("--horizons-us", default="100000,1000000,5000000,10000000,60000000")
    ap.add_argument("--attribution-horizon-us", default="1000000")
    a = ap.parse_args(argv)
    options = ["--models", a.models, "--latencies-us", a.latencies_us, "--qty", str(a.qty),
               "--max-position", str(a.max_position), "--maker-fee-bp", str(a.maker_fee_bp),
               "--taker-fee-bp", str(a.taker_fee_bp), "--contract", "inverse",
               "--horizons-us", a.horizons_us,
               "--attribution-horizon-us", a.attribution_horizon_us]
    binary = find_binary()
    rows = []
    for day in a.days or discover_days(a.raw):
        day_rows = run_day(binary, a.raw, day, options)
        rows.extend(day_rows)
        for r in day_rows:
            print(f"{day} {r['model']:>12} latency {r['latency_us']:>6} us maker fills "
                  f"{r['maker_fills']:>7} qty {r['maker_qty']:>9} position {r['position']:>6} "
                  f"equity {r['equity_at_last_mid']}", flush=True)
    report = {
        "description": "Example quoting strategy (join the touch, post-only) on the backtester; "
                       "a description of the fill model under stated assumptions, not a "
                       "strategy result",
        "units": {"qty": "USD contracts", "cash": "BTC", "fees": "BTC",
                  "equity_at_last_mid": "BTC, position marked at the day's last mid",
                  "spread_capture, adverse_selection, inventory_revaluation, "
                  "attributed_fees, attributed_total": "BTC; total = spread capture "
                  "- adverse selection + revaluation - fees, exactly",
                  "curve realised_spread, adverse_selection": "BTC, matured fills",
                  "curve price_markout": "USD per USD contract, quantity weighted: mean "
                  "move of the mid from the fill price, signed by the fill's side",
                  "position_mean, position_variance": "USD contracts, time-weighted"},
        "options": options,
        "runs": rows,
    }
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
