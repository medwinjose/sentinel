"""A quoter that learns its distances from trades, on the replay of twelve real days.

The market maker of `costly_evidence` in the setting of docs/quoting-strategies.md: Deribit
BTC-PERPETUAL, the twelve sample days, six to choose the settings and six to compare. It takes the
half-spread that would have earned most from the trades it saw and widens each side by the losses
of its own fills. It is compared with the Avellaneda-Stoikov quotes chosen there and with the same
quotes at a fixed greater distance. In a replay nobody attacks and nobody reacts to its orders, and
no result here says that a strategy is profitable.

    cargo build --release -p sentinel-backtest
    python -m sentinel_analysis.learning_quotes --raw RAW_FILES --out docs/evidence/learning-quotes.json
"""

from __future__ import annotations

import argparse
import itertools
import json
from pathlib import Path

import numpy as np
from scipy import stats

from .market_making import (EVIDENCE, MAIN, TEST_DAYS, TRAIN_DAYS, common, holm, pnl, quote_options,
                            run_grid, select)

# The quotes of docs/quoting-strategies.md that the others start from.
BASE = "S1"
EXTRA_TICKS = (0, 2, 4, 8, 16, 32, 64)
STEPS = ("0.1", "0.3", "1")
FADES = ("0.02", "0.1", "0.5")
TABLE = ["--table-memory", "300"]
SHOWN = ("equity_at_last_mid", "spread_capture", "adverse_selection", "inventory_revaluation",
         "maker_fills", "maker_qty", "max_abs_position")


def base_quotes(evidence: Path = EVIDENCE) -> tuple[float, float]:
    """Half-spread and skew per lot, in ticks."""
    chosen = json.loads((evidence / "market-making.json").read_text())["selected_options"][BASE]
    return float(chosen["--half-spread-ticks"]), float(chosen["--skew-ticks"])


def candidates(half: float, skew: float) -> dict[str, dict[str, list[str]]]:
    base = quote_options(half, skew, 0.0)
    return {"fixed": {f"fixed +{x}": quote_options(half + x, skew, 0.0) for x in EXTRA_TICKS},
            "rule": {f"rule step={s} fade={f}": [*base, *TABLE, *width_options(s, f)]
                     for s, f in itertools.product(STEPS, FADES)}}


def width_options(step: str, fade: str) -> list[str]:
    return ["--width-step", step, "--width-fade", fade]


def compare(x: np.ndarray, y: np.ndarray) -> dict:
    """Two-sided paired t test over days, with its 95 % interval."""
    d = x - y
    n = len(d)
    mean, se = float(d.mean()), float(d.std(ddof=1) / np.sqrt(n))
    half = float(stats.t.ppf(0.975, n - 1)) * se
    return {"mean": mean, "interval": [mean - half, mean + half], "days_better": int((d > 0).sum()),
            "days": n, "p": float(2 * stats.t.sf(abs(mean / se), n - 1))}


def shown(rows: list[dict], name: str, days: list[str]) -> dict:
    by_day = {r["day"]: r for r in rows if r["name"] == name}
    out: dict = {k: [by_day[d][k] for d in days] for k in SHOWN}
    out["mean"] = {k: float(np.mean(v)) for k, v in out.items()}
    # What was lost per USD traded, in basis points of its value.
    traded = sum(by_day[d]["maker_qty"] / by_day[d]["mid_usd"] for d in days)
    out["result_per_traded_bp"] = 1e4 * sum(out["equity_at_last_mid"]) / traded if traded else None
    return out


def analyse(raw: Path, workers: int) -> dict:
    half, skew = base_quotes()
    mids = json.loads((EVIDENCE / "market-making.json").read_text())["mean_mid_usd"]
    extra = common(MAIN["model"], str(MAIN["latency_us"]), 0.0)

    def run(options: dict, days: list[str]) -> list[dict]:
        return [r | {"mid_usd": mids[r["day"]]} for r in run_grid(raw, days, options, extra, workers)]

    grids = candidates(half, skew)
    train: list[dict] = []
    chosen, means = {}, {}
    for kind, options in grids.items():
        train += run(options, TRAIN_DAYS)
        best, means[kind] = select(train, list(options))
        chosen[kind] = options[best]
        means[kind]["chosen"] = best
    base = quote_options(half, skew, 0.0)
    width = chosen["rule"][-4:]
    compared = {"base": base, **chosen, "width alone": [*base, *width], "table alone": [*base, *TABLE]}
    test = run(compared, TEST_DAYS)
    results = {n: pnl(test, n, TEST_DAYS) for n in compared}
    tests = {f"rule less {o}": compare(results["rule"], results[o]) for o in ("base", "fixed")}
    for t, rejected in zip(tests.values(), holm([t["p"] for t in tests.values()])):
        t["finding"] = "no difference shown" if not rejected else "higher" if t["mean"] > 0 else "lower"
    return {
        "description": "A quoter that learns its distances from trades, on the level-2 replay of "
                       "Deribit BTC-PERPETUAL; settings chosen on the training days; a further look "
                       "at the test days; not a claim that any strategy is profitable",
        "base_quotes_ticks": {"half_spread": half, "skew_per_lot": skew},
        "main_setting": MAIN, "training_mean_result": means, "options": compared, "tests": tests,
        "train_days": TRAIN_DAYS, "test_days": TEST_DAYS,
        "test": {n: shown(test, n, TEST_DAYS) for n in compared},
        "units": {"results": "BTC per day", "maker_qty": "USD contracts",
                  "result_per_traded_bp": "basis points of the value traded"}}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=6)
    a = ap.parse_args(argv)
    a.out.write_text(json.dumps(analyse(a.raw, a.workers), indent=2, sort_keys=True) + "\n",
                     encoding="utf-8", newline="\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
