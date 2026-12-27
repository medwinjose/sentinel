"""Depth weighted by what it foretold, on a real exchange's orders.

The depth weights of docs/depth-trust.md go by the chance that an order is cancelled, and on real
orders they made depth less informative (docs/order-level.md). Here the weight of each distance from
the best price is learned from what the price did next: a logistic regression of the direction of
the next price change on the log quantities bid less those offered at 0 to 5 ticks, fitted on the
three days before the day it is judged on. Data and replay as in `order_level`, whose looks the
`analyse` command also reads. The files stay local.

    cargo build --release -p sentinel-agents
    python -m sentinel_analysis.empirical.learned_depth replay --dir HOURLY_FILES --work FOLDER
    python -m sentinel_analysis.empirical.learned_depth analyse --work FOLDER --looks FOLDER \
        --out docs/evidence/learned-depth.json
"""

from __future__ import annotations

import argparse
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np
from scipy import stats

from ..confirmatory import write
from .microstructure import holm
from .order_level import direction_auc, find_binary, next_direction, over_days

DISTANCES = 6
# The method was settled on the days before these.
JUDGED = tuple(range(17, 32))
FITTED_ON = 3
PENALTY = 5.0
DATA = ("Hyperliquid BTC perpetual, accepted orders, December 2025; "
        "doi 10.5281/zenodo.18184441, CC BY 4.0")


def day_name(day: int) -> str:
    return f"2025-12-{day:02d}"


def replay(hours: Path, work: Path, day: int) -> Path:
    """The depth by distance at every look of a day; not made again if it is there."""
    out = work / f"distances-{day_name(day)}.looks"
    if not out.exists():
        part = out.with_suffix(".part")
        subprocess.run([str(find_binary()), "--day", day_name(day), "--dir", str(hours),
                        "--distances-out", str(part)], check=True, stdout=subprocess.DEVNULL)
        part.replace(out)
    return out


def features(looks: np.ndarray) -> np.ndarray:
    lots = np.log1p(looks[:, 2:])
    return lots[:, :DISTANCES] - lots[:, DISTANCES:]


def fit(x: np.ndarray, direction: np.ndarray, penalty: float = PENALTY) -> np.ndarray:
    """Weights of a logistic regression without a constant, by Newton's method."""
    moved = direction != 0
    x, up = x[moved], (direction[moved] > 0).astype(float)
    b = np.zeros(x.shape[1])
    for _ in range(50):
        p = 1 / (1 + np.exp(-np.clip(x @ b, -30, 30)))
        hessian = (x * (p * (1 - p))[:, None]).T @ x + penalty * np.eye(len(b))
        step = np.linalg.solve(hessian, x.T @ (up - p) - penalty * b)
        b += step
        if np.abs(step).max() < 1e-10:
            return b
    raise ArithmeticError("the regression did not converge")


def judge_day(work: Path, looks: Path, day: int) -> dict:
    """The rank statistic of each signal on one day, the weights from the days before it."""
    days = []
    for d in range(day - FITTED_ON, day + 1):
        rows = np.fromfile(work / f"distances-{day_name(d)}.looks", "<f8").reshape(
            -1, 2 + 2 * DISTANCES)
        days.append((features(rows), next_direction(rows[:, 1], rows[:, 0]), rows))
    *before, (x, y, rows) = days
    weights = fit(np.concatenate([a for a, _, _ in before]), np.concatenate([b for _, b, _ in before]))
    old = np.fromfile(looks / f"main-{day_name(day)}.looks", "<f8").reshape(-1, 8)
    if not np.array_equal(old[:, :2], rows[:, :2]):
        raise ValueError(f"{day_name(day)}: the two replays looked at different times")
    out = {"learned": direction_auc(x @ weights, y)}
    for name, column in (("full", 2), ("anonymous", 3)):
        out[name] = direction_auc(np.nan_to_num(old[:, column]), y)
    return {**out, "learned_less_full": out["learned"] - out["full"],
            "learned_less_anonymous": out["learned"] - out["anonymous"], "weights": weights.tolist()}


TESTS = ("learned_less_full", "learned_less_anonymous")


def analyse(work: Path, looks: Path) -> dict:
    with ThreadPoolExecutor(4) as pool:
        rows = list(pool.map(lambda d: judge_day(work, looks, d), JUDGED))
    rng = np.random.default_rng(84)
    days = {k: np.array([r[k] for r in rows]) for k in rows[0]}
    result: dict = {
        "data": DATA, "days": [day_name(d) for d in JUDGED], "fitted_on_days_before": FITTED_ON,
        "statistics": {k: over_days(v, rng) for k, v in days.items() if k != "weights"},
        "mean_weights_by_distance": days["weights"].mean(axis=0).tolist(),
        "by_day": {k: days[k].tolist() for k in (*TESTS, "learned", "full", "anonymous")},
        "tests": {}}
    p = [float(stats.ttest_1samp(days[k], 0.0).pvalue) for k in TESTS]
    for k, value, rejected in zip(TESTS, p, holm(p), strict=True):
        low, high = result["statistics"][k]["bootstrap"]
        result["tests"][k] = {
            "p": value, "days_above": int((days[k] > 0).sum()),
            "finding": ("higher" if rejected and low > 0 else "lower" if rejected and high < 0
                        else "no difference shown")}
    return result


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    r = sub.add_parser("replay", help="count the depth by distance")
    r.add_argument("--dir", type=Path, required=True)
    a = sub.add_parser("analyse", help="fit, judge and test")
    a.add_argument("--looks", type=Path, required=True)
    a.add_argument("--out", type=Path, required=True)
    for p in (r, a):
        p.add_argument("--work", type=Path, required=True)
    o = ap.parse_args(argv)
    if o.command == "replay":
        o.work.mkdir(parents=True, exist_ok=True)
        with ThreadPoolExecutor(4) as pool:
            list(pool.map(lambda d: replay(o.dir, o.work, d), range(JUDGED[0] - FITTED_ON, 32)))
    else:
        write(o.out, analyse(o.work, o.looks))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
