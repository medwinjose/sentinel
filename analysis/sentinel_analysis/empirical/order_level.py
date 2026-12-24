"""What the depth weights do to a real exchange's orders.

The simulation's defence gives each resting order the weight at which it can be believed. This
module reads what the engine's ``order-log`` command counted on real orders, one day at a time:
"An Open Book: Level 4 Order Book Data from the Hyperliquid Exchange" (Albers, Cucuringu, Howison
and Shestopaloff, Zenodo, 10.5281/zenodo.18184441, CC BY 4.0), BTC perpetual, December 2025. The
files stay local. Owners are numbers in them and appear in no output; no order is called
manipulative, because nothing in the data says so.

    cargo build --release -p sentinel-agents
    python -m sentinel_analysis.empirical.order_level replay --dir HOURLY_FILES --work FOLDER
    python -m sentinel_analysis.empirical.order_level analyse --work FOLDER \
        --out docs/evidence/order-level.json
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np
from scipy import stats

from .. import depth_trust
from .microstructure import holm

# The first day of the month served to write the code and is left out.
DAYS = tuple(f"2025-12-{d:02d}" for d in range(2, 32))
# The published settings, and what else is shown beside them.
VARIANTS = {
    "main": [],
    "lot_0.0001": ["--lots-per-coin", "10000"],
    "lot_0.01": ["--lots-per-coin", "100"],
    "horizon_1s": ["--horizon", "1"],
}
SCORES = ("anonymous", "owner")
ENDS = ("filled", "cancelled", "stayed")
LOTS_PER_COIN = 1_000
WEIGHT_BINS = 1_025
JOINT_BINS = 65
PER_DECADE = 50
# The detector's threshold of docs/depth-trust.md, chosen on simulated orders.
FLAGGED_BELOW = 0.1175
RESAMPLES = 10_000
# The simulator's markets, on the pilot seeds of docs/depth-trust.md.
SIMULATED = {"standard": [], "following": ["--following", "--steps", "20000"]}
SEEDS = (900, 20)


def find_binary() -> Path:
    """`SENTINEL_ORDER_LOG_BIN`, else the release build of this repository."""
    env = os.environ.get("SENTINEL_ORDER_LOG_BIN")
    if env:
        return Path(env)
    base = Path(__file__).resolve().parents[3] / "engine" / "target" / "release" / "order-log"
    for p in (base, base.with_suffix(".exe")):
        if p.exists():
            return p
    raise FileNotFoundError("order-log is not built: cargo build --release -p sentinel-agents")


def replay(hours: Path, work: Path, variant: str, day: str) -> Path:
    """Counts one day unless that is done. A file appears only when it is complete."""
    out = work / f"{variant}-{day}.json"
    looks = out.with_suffix(".looks")
    if out.exists() and looks.exists():
        return out
    part = out.with_suffix(".part")
    with part.open("w") as f:
        subprocess.run([str(find_binary()), "--day", day, "--dir", str(hours), "--looks-out",
                        str(looks), *VARIANTS[variant]], stdout=f, check=True)
    part.replace(out)
    return out


def ranked_below(low: np.ndarray, high: np.ndarray) -> float:
    """From counts by bin: the share of pairs in which the first is in the lower bin, ties half."""
    n, m = float(low.sum()), float(high.sum())
    if n == 0 or m == 0:
        return float("nan")
    above = m - np.cumsum(high)
    return float((low * (above + 0.5 * high)).sum() / (n * m))


def quantile(counts: np.ndarray, q: float) -> int:
    """The first bin at which a share q of the counts is reached."""
    c = np.cumsum(counts)
    return int(np.searchsorted(c, q * c[-1]))


def rank_correlation(joint: np.ndarray) -> float:
    """Spearman's correlation of two binned variables, ties at their mean rank."""
    n = joint.sum()
    a, b = joint.sum(axis=1), joint.sum(axis=0)
    ra, rb = (np.cumsum(x) - x / 2 - n / 2 for x in (a, b))
    spread = np.sqrt((a * ra**2).sum() * (b * rb**2).sum())
    return float(ra @ joint @ rb / spread) if spread > 0 else float("nan")


def next_direction(mid2: np.ndarray, seconds: np.ndarray) -> np.ndarray:
    """For each look the sign of the next change of the mid, 0 where none follows. Looks are one
    second apart; nothing is said across a longer pause, after which the book began anew."""
    out = np.zeros(len(mid2))
    step = np.sign(np.diff(mid2))
    pause = np.diff(seconds) > 1.5
    ahead = 0.0
    for i in range(len(mid2) - 2, -1, -1):
        if pause[i]:
            ahead = 0.0
        elif step[i] != 0:
            ahead = step[i]
        out[i] = ahead
    return out


def direction_auc(signal: np.ndarray, direction: np.ndarray) -> float:
    """Share of (up, down) pairs in which the signal is higher before the rise."""
    up, down = signal[direction > 0], signal[direction < 0]
    if len(up) == 0 or len(down) == 0:
        return float("nan")
    ranks = stats.rankdata(np.concatenate([up, down]))[: len(up)].sum()
    return float((ranks - len(up) * (len(up) + 1) / 2) / (len(up) * len(down)))


def life_of_bin(b: int) -> float:
    """Seconds at the middle of a bin of lives."""
    return 10 ** ((b + 0.5) / PER_DECADE) / 1_000


def day_statistics(d: dict, looks: np.ndarray) -> dict:
    """The statistics of one day, each a number."""
    out: dict[str, float] = {}
    ends = np.array(d["ends"], float)
    out["ends_explained"] = ends[:2].sum() / ends.sum()
    out["judged_hours"] = d["looks"] / 3_600
    out["silences"] = len(d["silences_us"])
    out["silent_hours"] = sum(d["silences_us"]) / 3.6e9
    out["crossed_share"] = (d["crossed"] + d["one_sided"]) / d["looks"]
    for where, group in zip(("near", "far"), d["lives"], strict=True):
        by_end = np.array([g["orders"] for g in group], float)
        lots = np.array([g["lots"] for g in group], float)
        life, by_lots = by_end.sum(axis=0), lots.sum(axis=0)
        out[f"{where}_orders"] = life.sum()
        for q in (10, 25, 50, 75, 90):
            out[f"{where}_life_q{q}_s"] = life_of_bin(quantile(life, q / 100))
        out[f"{where}_life_median_by_quantity_s"] = life_of_bin(quantile(by_lots, 0.5))
        for name, n, q in zip(ENDS, by_end.sum(axis=1), lots.sum(axis=1), strict=True):
            out[f"{where}_{name}"] = n / life.sum()
            out[f"{where}_{name}_by_quantity"] = q / by_lots.sum()
        size = np.array(d["sizes"][0 if where == "near" else 1]["orders"], float)
        for q in (10, 50, 90):
            lot = 10 ** ((quantile(size, q / 100) + 0.5) / PER_DECADE)
            out[f"{where}_size_q{q}_lots"] = lot
    at = np.array(d["distances"][0]["orders"], float)
    at_lots = np.array(d["distances"][0]["lots"], float)
    for name, x in (("", at), ("_by_quantity", at_lots)):
        out[f"placed_at_best{name}"] = x[0] / x.sum()
        out[f"placed_within_5{name}"] = x[:6].sum() / x.sum()
    out["never_displayed"] = d["unseen"] / (d["unseen"] + out["near_orders"] + out["far_orders"])
    imbalance, lots = looks[:, 2:5], looks[:, 5:8]
    out["depth_lots"] = lots[:, 0].mean()
    # What a look without any weighted depth says of the direction is "nothing".
    imbalance = np.where(np.isfinite(imbalance), imbalance, 0.0)
    ahead = next_direction(looks[:, 1], looks[:, 0])
    out["auc_direction_full"] = direction_auc(imbalance[:, 0], ahead)
    for i, score in enumerate(SCORES):
        first = d["first"][i]
        orders = np.array([f["orders"] for f in first], float)
        w = np.arange(WEIGHT_BINS)
        every = orders.sum(axis=0)
        out[f"{score}_discount"] = 1 - lots[:, i + 1].sum() / lots[:, 0].sum()
        out[f"{score}_first_below_half"] = every[w < 512].sum() / every.sum()
        flagged = w < int(FLAGGED_BELOW * (WEIGHT_BINS - 1))
        out[f"{score}_first_flagged"] = every[flagged].sum() / every.sum()
        for j, name in enumerate(ENDS[:2]):
            out[f"{score}_first_flagged_{name}"] = orders[j][flagged].sum() / orders[j].sum()
            out[f"{score}_first_mean_{name}"] = (orders[j] * w).sum() / orders[j].sum() / 1_024
        kept, cancelled = (np.array(x, float) for x in d["foretold"][i])
        out[f"{score}_auc_cancel"] = ranked_below(cancelled, kept)
        out[f"{score}_auc_direction"] = direction_auc(imbalance[:, i + 1], ahead)
        out[f"{score}_auc_direction_less_full"] = (
            out[f"{score}_auc_direction"] - out["auc_direction_full"])
        # Added after the tests had been read: the imbalance of the quantity the weights remove.
        gone = lots[:, 0] - lots[:, i + 1]
        signed = imbalance[:, 0] * lots[:, 0] - imbalance[:, i + 1] * lots[:, i + 1]
        removed = np.divide(signed, gone, out=np.zeros(len(gone)), where=gone > 0)
        out[f"{score}_auc_direction_removed"] = direction_auc(removed, ahead)
    out["cancelled_within_5s"] = cancelled.sum() / (cancelled.sum() + kept.sum())
    joint = np.array(d["joint"], float).reshape(JOINT_BINS, JOINT_BINS)
    out["rank_correlation"] = rank_correlation(joint)
    return {k: float(v) for k, v in out.items()}


def over_days(values: np.ndarray, rng: np.random.Generator) -> dict:
    """Mean over days with a t interval and one from a bootstrap of the days."""
    n = len(values)
    mean, se = values.mean(), values.std(ddof=1) / np.sqrt(n)
    half = stats.t.ppf(0.975, n - 1) * se
    drawn = values[rng.integers(0, n, (RESAMPLES, n))].mean(axis=1)
    return {"mean": float(mean), "interval": [float(mean - half), float(mean + half)],
            "bootstrap": [float(x) for x in np.quantile(drawn, [0.025, 0.975])],
            "lowest_day": float(values.min()), "highest_day": float(values.max())}


# The four tests: the statistic, and its value if the score were of no use.
TESTS = {
    "anonymous_foretells_cancels": ("anonymous_auc_cancel", 0.5),
    "owner_foretells_cancels": ("owner_auc_cancel", 0.5),
    "anonymous_makes_depth_more_informative": ("anonymous_auc_direction_less_full", 0.0),
    "owner_makes_depth_more_informative": ("owner_auc_direction_less_full", 0.0),
}


def run_tests(days: dict[str, list[float]]) -> dict:
    """Two-sided t tests over days, Holm over the four."""
    p = [float(stats.ttest_1samp(days[key], null).pvalue) for key, null in TESTS.values()]
    out = {}
    for (name, (key, null)), pv, rejected in zip(TESTS.items(), p, holm(p), strict=True):
        above = int((np.array(days[key]) > null).sum())
        out[name] = {"statistic": key, "null": null, "p": pv, "found": bool(rejected),
                     "days_above": above, "days": len(days[key])}
    return out


def load(work: Path, variant: str, day: str) -> dict:
    path = work / f"{variant}-{day}.json"
    looks = np.fromfile(path.with_suffix(".looks"), "<f8").reshape(-1, 8)
    return day_statistics(json.loads(path.read_text()), looks)


def simulated(folder: Path) -> dict:
    """The same statistics of the simulator's honest traders, in runs without a spoofer."""
    out = {}
    for name, options in SIMULATED.items():
        _, orders = depth_trust.simulate(depth_trust.find_binary(), folder, f"sim-{name}", *SEEDS,
                                         options)
        # With the seed book, as in docs/depth-trust.md.
        o = orders[orders["spoofer"] == 0]
        w = {s: o[f"first_{s}"] for s in SCORES}
        entry: dict[str, float] = {"orders": len(o)}
        for s in SCORES:
            entry[f"{s}_discount"] = 1 - depth_trust.mean_weight(o, s)
            entry[f"{s}_first_below_half"] = float((w[s] < 0.5).mean())
            entry[f"{s}_first_flagged"] = float((w[s] < FLAGGED_BELOW).mean())
        entry["placed_at_best"] = float((o["distance"] <= 0).mean())
        out[name] = entry
    return out


def life_curve(work: Path) -> dict:
    """The share of the orders placed within 5 ticks that had left after a time, all days."""
    counts = np.zeros(0)
    for day in DAYS:
        lives = json.loads((work / f"main-{day}.json").read_text())["lives"][0]
        ended = np.sum([lives[k]["orders"] for k in (0, 1)], axis=0, dtype=float)
        counts = ended if len(counts) == 0 else counts + ended
    # Upper ends of the bins, five to a factor of ten, up to 1000 s.
    at = np.arange(PER_DECADE, 6 * PER_DECADE + 1, 5)
    share = np.cumsum(counts)[at - 1] / counts.sum()
    return {"seconds": [round(10 ** (a / PER_DECADE) / 1_000, 4) for a in at],
            "left": [round(float(s), 5) for s in share]}


def analyse(work: Path) -> dict:
    result: dict = {
        "data": "Hyperliquid BTC perpetual, accepted orders, 2025-12-02 to 2025-12-31; "
                "doi 10.5281/zenodo.18184441, CC BY 4.0",
        "days": list(DAYS), "lot_coins": 1 / LOTS_PER_COIN, "flagged_below": FLAGGED_BELOW,
        "variants": {},
    }
    for variant in VARIANTS:
        with ThreadPoolExecutor(4) as pool:
            rows = list(pool.map(lambda d, v=variant: load(work, v, d), DAYS))
        days = {k: [r[k] for r in rows] for k in rows[0]}
        rng = np.random.default_rng(20251224)
        every = {k: over_days(np.array(v), rng) for k, v in days.items()}
        entry = {"statistics": every}
        if variant == "main":
            entry["tests"] = run_tests(days)
            shown = [key for key, _ in TESTS.values()] + ["auc_direction_full", *(
                f"{s}_{k}" for s in SCORES for k in ("auc_direction", "auc_direction_removed", "discount"))]
            entry["by_day"] = {key: days[key] for key in shown}
            entry["life_curve"] = life_curve(work)
            entry["limits"] = {
                "crossed_or_one_sided_at_most_0.01": max(days["crossed_share"]) <= 0.01,
                "ends_explained_at_least_0.99": min(days["ends_explained"]) >= 0.99,
            }
        result["variants"][variant] = entry
    result["simulator"] = {"first_seed": SEEDS[0], "seeds": SEEDS[1], **simulated(work)}
    return result


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="command", required=True)
    r = sub.add_parser("replay")
    r.add_argument("--dir", type=Path, required=True)
    r.add_argument("--variants", default=",".join(VARIANTS))
    r.add_argument("--workers", type=int, default=6)
    a = sub.add_parser("analyse")
    a.add_argument("--out", type=Path, required=True)
    for p in (r, a):
        p.add_argument("--work", type=Path, required=True)
    args = ap.parse_args()
    if args.command == "replay":
        args.work.mkdir(parents=True, exist_ok=True)
        jobs = [(v, d) for v in args.variants.split(",") for d in DAYS]
        with ThreadPoolExecutor(args.workers) as pool:
            for path in pool.map(lambda j: replay(args.dir, args.work, *j), jobs):
                print(path.name, flush=True)
        return
    args.out.write_text(json.dumps(analyse(args.work), indent=1) + "\n", newline="\n")


if __name__ == "__main__":
    main()
