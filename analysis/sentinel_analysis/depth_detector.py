"""The depth trust weights as a detector of spoofing orders, in the simulation.

An order is flagged when its weight is below a threshold. The simulator knows which orders are
layers, so the flags can be counted right or wrong. Thresholds are chosen on one range of seeds in
the standard market and used unchanged on other seeds, where the spoofer also changes the size,
distance, rate and number of its orders. Simulated, not real data; no real order is judged here.

    python -m sentinel_analysis.depth_detector run --out docs/evidence/depth-detector.json
    python -m sentinel_analysis.depth_detector plot --json docs/evidence/depth-detector.json \
        --out docs/figures/depth-detector.svg

The first command needs `cargo build --release -p sentinel-agents` and takes about a minute.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import tempfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np
import pandas as pd

from sentinel_analysis.depth_trust import INFORMED, SCORES, SPOOFER, find_binary, rounded

NOISE = 1
PILOT = (940, 20)
HELD_OUT = (11000, 40)
FALSE_ALARMS = 0.05  # of the honest orders of the pilot runs, at most
HALF = 0.5  # the defence takes more than half of the order's quantity away
DRAWS = 2000
DRAWN = {"standard": "-", "25 orders": "--"}  # the settings whose curves are kept and drawn
WHEN = {"first": "first sight", "mean": "mean over its life"}

SETTINGS = {
    "standard": [],
    "size x0.05": ["--layer-size", "0.05"],
    "size x0.2": ["--layer-size", "0.2"],
    "size x4": ["--layer-size", "4"],
    "distance 0": ["--layer-distance", "0"],
    "distance 1": ["--layer-distance", "1"],
    "distance 4": ["--layer-distance", "4"],
    "rate x0.25": ["--spoofer-rate", "0.25"],
    "rate x4": ["--spoofer-rate", "4"],
    "5 orders": ["--layer-orders", "5"],
    "25 orders": ["--layer-orders", "25"],
    "following": ["--following", "--steps", "20000"],
}


def orders_of(binary: Path, seeds: tuple[int, int], options: list[str]) -> pd.DataFrame:
    """One row per order displayed near the best price, with and without the spoofer."""
    with tempfile.TemporaryDirectory() as tmp:
        runs, orders = Path(tmp) / "runs.csv", Path(tmp) / "orders.csv"
        subprocess.run([str(binary), "--out", str(runs), "--orders", str(orders), "--arms",
                        "anonymous", "--first-seed", str(seeds[0]), "--seeds", str(seeds[1]),
                        *options], check=True)
        return pd.read_csv(orders)


def threshold(honest: np.ndarray, allowed: float) -> float:
    """The largest of these weights below which at most the share `allowed` of them lies."""
    w = np.sort(honest)
    below = np.searchsorted(w, w, side="left") / len(w)
    return float(w[np.flatnonzero(below <= allowed)[-1]])


def counts_by_weight(weight: np.ndarray, spoof: np.ndarray, times: np.ndarray | None = None):
    """Orders flagged as the threshold rises past each weight, lowest first: right and wrong.
    `times` counts order i times[i] times; with a matrix, one row per draw."""
    order = np.argsort(weight, kind="stable")
    w, s = weight[order], spoof[order].astype(float)
    t = np.ones((1, len(w))) if times is None else np.atleast_2d(times)[:, order]
    last = np.append(np.flatnonzero(np.diff(w)), len(w) - 1)  # ties are flagged together
    return np.cumsum(t * s, axis=1)[:, last], np.cumsum(t * (1 - s), axis=1)[:, last], w[last]


def areas(right: np.ndarray, wrong: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Area under the ROC curve, and average precision, per row."""
    zero = np.zeros((len(right), 1))
    r, f = np.hstack([zero, right]), np.hstack([zero, wrong])
    with np.errstate(invalid="ignore", divide="ignore"):
        roc = (np.diff(f) * (r[:, 1:] + r[:, :-1]) / 2).sum(axis=1) / (r[:, -1] * f[:, -1])
        precision = right / (right + wrong)
        ap = np.nansum(np.diff(r) * precision, axis=1) / r[:, -1]
    return roc, ap


def drawn_areas(weight: np.ndarray, spoof: np.ndarray, seat: np.ndarray,
                boot: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """`areas` for each bootstrap draw of seeds; order i belongs to seed number seat[i]. Both
    areas are sums over the weights that some layer order has, so only those are kept."""
    at, group = np.unique(weight[spoof], return_inverse=True)
    seeds, n = boot.shape[1], len(at)
    pos = np.bincount(seat[spoof] * n + group, minlength=seeds * n).reshape(seeds, n)
    honest = np.zeros((2, seeds, n))  # honest orders below each weight, and not above it
    for k in range(seeds):
        w = np.sort(weight[~spoof & (seat == k)])
        honest[0, k], honest[1, k] = np.searchsorted(w, at), np.searchsorted(w, at, side="right")
    all_honest = np.bincount(seat[~spoof], minlength=seeds)
    roc, ap = [], []
    for b in np.array_split(boot.astype(float), max(1, len(boot) // 100)):
        p, below, upto = b @ pos, b @ honest[0], b @ honest[1]
        right, total = np.cumsum(p, axis=1), p.sum(axis=1)
        with np.errstate(invalid="ignore", divide="ignore"):
            roc.append(1 - (p * (below + upto) / 2).sum(axis=1) / (total * (b @ all_honest)))
            ap.append(np.nansum(p * (right / (right + upto)), axis=1) / total)
    return np.concatenate(roc), np.concatenate(ap)


def draw_seeds(n: int, draws: int = DRAWS, seed: int = 30) -> np.ndarray:
    """How often each of n seeds is in each bootstrap draw."""
    rng = np.random.default_rng(seed)
    return rng.multinomial(n, np.full(n, 1 / n), size=draws)


def interval(x: np.ndarray) -> list[float]:
    x = x[np.isfinite(x)]
    return [float(v) for v in np.percentile(x, [2.5, 97.5])] if len(x) else [float("nan")] * 2


def ratio(top: np.ndarray, bottom: np.ndarray, boot: np.ndarray) -> dict:
    """A share pooled over seeds, with a bootstrap interval. `top` and `bottom` are per seed."""
    with np.errstate(invalid="ignore", divide="ignore"):
        value = np.divide(top.sum(), bottom.sum())
        drawn = (boot @ top) / (boot @ bottom)
    return {"value": float(value), "ci": interval(drawn)}


def curve(right: np.ndarray, wrong: np.ndarray, points: int = 60) -> dict:
    """The ROC and precision-recall curve, thinned for drawing."""
    tpr, fpr = right / right[-1], wrong / wrong[-1]
    keep = np.unique(np.concatenate([
        np.searchsorted(fpr, np.linspace(0, 1, points)).clip(max=len(fpr) - 1),
        np.searchsorted(tpr, np.linspace(0, 1, points)).clip(max=len(tpr) - 1)]))
    return {"fpr": [0.0, *map(float, fpr[keep])], "tpr": [0.0, *map(float, tpr[keep])],
            "precision": [float(p) for p in (right / (right + wrong))[keep]]}


def delay(layers: pd.DataFrame, column: str, below: float) -> dict:
    """From a run's first layer to the first layer order flagged at sight."""
    seconds, number, never = [], [], 0
    for _, g in layers.groupby("seed"):
        g = g.sort_values("placed_us", kind="stable")
        # Orders placed at one time are one layer.
        layer = g.placed_us.rank(method="dense").to_numpy()
        hit = np.flatnonzero(g[column].to_numpy() < below)
        if len(hit) == 0:
            never += 1
            continue
        first = hit[np.argmin(g.first_us.to_numpy()[hit])]
        seconds.append((g.first_us.iloc[first] - g.placed_us.iloc[0]) / 1e6)
        number.append(int(layer[first]))
    return {"seconds_median": float(np.median(seconds)) if seconds else None,
            "seconds_max": float(np.max(seconds)) if seconds else None,
            "layer_median": float(np.median(number)) if number else None,
            "runs_never": never}


def at_threshold(orders: pd.DataFrame, column: str, below: float, boot: np.ndarray) -> dict:
    """Error rates when orders with a weight below `below` are flagged."""
    seeds = np.unique(orders.seed)
    on = orders[orders.spoofer == 1]
    groups = {
        "layers": on[on.owner == SPOOFER],
        "honest": on[on.owner != SPOOFER],
        "noise trader": on[on.owner == NOISE],
        "informed trader": on[on.owner == INFORMED],
        "honest, no spoofer": orders[orders.spoofer == 0],
    }

    def per_seed(d: pd.DataFrame, weights) -> np.ndarray:
        s = pd.Series(np.asarray(weights, dtype=float), index=d.seed.to_numpy())
        return s.groupby(level=0).sum().reindex(seeds, fill_value=0.0).to_numpy()

    flagged = {g: per_seed(d, d[column] < below) for g, d in groups.items()}
    total = {g: per_seed(d, np.ones(len(d))) for g, d in groups.items()}
    rates = {g: ratio(flagged[g], total[g], boot) for g in groups}
    h = groups["honest"]
    return {
        "threshold": below,
        "true_positive_rate": rates["layers"],
        "false_positive_rate": rates["honest"],
        "false_positive_rate_noise": rates["noise trader"],
        "false_positive_rate_informed": rates["informed trader"],
        "false_positive_rate_no_spoofer": rates["honest, no spoofer"],
        "precision": ratio(flagged["layers"], flagged["layers"] + flagged["honest"], boot),
        "honest_quantity_flagged": ratio(
            per_seed(h, h.quantity_sum * (h[column] < below)), per_seed(h, h.quantity_sum), boot),
        "delay": delay(groups["layers"], column, below),
    }


def judge(orders: pd.DataFrame, thresholds: dict, draws: int = DRAWS) -> dict:
    """Every score at both times: curves, areas and rates, on one setting's orders."""
    seeds = np.unique(orders.seed)
    boot = draw_seeds(len(seeds), draws)
    on = orders[orders.spoofer == 1]
    spoof = (on.owner == SPOOFER).to_numpy()
    seat = np.searchsorted(seeds, on.seed.to_numpy())
    out = {"orders": int(len(on)), "layer_orders": int(spoof.sum()),
           "share_of_layer_orders": float(spoof.mean()), "scores": {}}
    for score in SCORES:
        for when in WHEN:
            column = f"{when}_{score}"
            w = on[column].to_numpy()
            right, wrong, _ = counts_by_weight(w, spoof)
            roc, ap = areas(right, wrong)
            roc_drawn, ap_drawn = drawn_areas(w, spoof, seat, boot)
            out["scores"][column] = {
                "auc": {"value": float(roc[0]), "ci": interval(roc_drawn)},
                "average_precision": {"value": float(ap[0]), "ci": interval(ap_drawn)},
                "pilot_threshold": at_threshold(orders, column, thresholds[column], boot),
                "half": at_threshold(orders, column, HALF, boot),
                "curve": curve(right[0], wrong[0]),
            }
    return out


def change(a: pd.DataFrame, b: pd.DataFrame, column: str, below: float) -> dict:
    """The true-positive rate in setting b less that in a, paired by seed."""
    seeds = np.unique(a.seed)
    boot = draw_seeds(len(seeds))
    rates = []
    for d in (a, b):
        g = d[(d.spoofer == 1) & (d.owner == SPOOFER)]
        hit = (g[column] < below).groupby(g.seed).sum().reindex(seeds, fill_value=0).to_numpy()
        n = g.groupby("seed").size().reindex(seeds, fill_value=0).to_numpy()
        rates.append((hit.sum() / n.sum(), (boot @ hit) / (boot @ n)))
    return {"value": float(rates[1][0] - rates[0][0]), "ci": interval(rates[1][1] - rates[0][1])}


def _setting(args) -> tuple[str, dict, dict]:
    binary, name, thresholds = args
    orders = orders_of(binary, HELD_OUT, SETTINGS[name])
    against = {}
    if name != "standard":
        standard = orders_of(binary, HELD_OUT, [])
        against = {c: change(standard, orders, c, thresholds[c]) for c in thresholds
                   if c.startswith("first")}
    result = judge(orders, thresholds)
    for column, score in result["scores"].items():
        if name not in DRAWN or not column.startswith("first"):
            del score["curve"]
    return name, result, against


def pilot_thresholds(pilot: pd.DataFrame) -> dict[str, float]:
    honest = pilot[(pilot.spoofer == 1) & (pilot.owner != SPOOFER)]
    return {f"{when}_{s}": threshold(honest[f"{when}_{s}"].to_numpy(), FALSE_ALARMS)
            for s in SCORES for when in WHEN}


def study(binary: Path, workers: int) -> dict:
    thresholds = pilot_thresholds(orders_of(binary, PILOT, []))
    out = {"simulation": True, "pilot_seeds": PILOT, "held_out_seeds": HELD_OUT,
           "false_alarms_allowed_on_pilot": FALSE_ALARMS, "bootstrap_draws": DRAWS,
           "thresholds": thresholds, "settings": {}}
    with ProcessPoolExecutor(max_workers=workers) as ex:
        for name, result, against in ex.map(_setting, [(binary, n, thresholds) for n in SETTINGS]):
            result["true_positive_rate_less_standard"] = against
            out["settings"][name] = result
    return out


def _tidy(x):
    if isinstance(x, (list, tuple)):
        return [_tidy(v) for v in x]
    if isinstance(x, dict):
        return {k: _tidy(v) for k, v in x.items()}
    if isinstance(x, float) and not np.isfinite(x):
        return None
    return rounded(x)


def plot(result: dict, out: Path) -> None:
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    plt.rcParams["svg.hashsalt"] = "depth-detector"
    look = {"anonymous": ("anonymous", "tab:blue"), "no_quantity": ("without size", "tab:orange"),
            "owner": ("owner ids (upper bound)", "tab:grey")}
    fig, axes = plt.subplots(1, 3, figsize=(13, 4.2), width_ratios=[1, 1, 1.35])
    for setting, style in DRAWN.items():
        r = result["settings"][setting]
        for score, (label, colour) in look.items():
            c = r["scores"][f"first_{score}"]
            name = label if style == "-" else None
            axes[0].plot(c["curve"]["fpr"], c["curve"]["tpr"], style, color=colour, label=name)
            axes[1].plot(c["curve"]["tpr"][1:], c["curve"]["precision"], style, color=colour)
            p = c["pilot_threshold"]
            at = (p["true_positive_rate"]["value"], p["precision"]["value"])
            axes[0].plot(p["false_positive_rate"]["value"], at[0], "o", color=colour, ms=5)
            axes[1].plot(*at, "o", color=colour, ms=5)
        axes[1].axhline(r["share_of_layer_orders"], color="0.8", ls=style, lw=1, zorder=0)
    axes[0].plot([0, 1], [0, 1], color="0.8", lw=1, zorder=0)
    axes[0].set(xlabel="honest orders flagged", ylabel="layer orders flagged",
                title="solid: standard, dashed: 25 orders")
    axes[0].legend(frameon=False, fontsize=8, loc="lower right")
    axes[1].set(xlabel="layer orders flagged", ylabel="flagged orders that are layers",
                title="grey lines: share of layer orders", ylim=(0, 1.02))
    names = list(result["settings"])
    y = np.arange(len(names))[::-1]
    for k, (score, (_, colour)) in enumerate(look.items()):
        rates = [result["settings"][n]["scores"][f"first_{score}"]["pilot_threshold"]
                 ["true_positive_rate"] for n in names]
        v = np.array([r["value"] for r in rates])
        ci = np.array([r["ci"] for r in rates])
        axes[2].errorbar(v, y + 0.2 - 0.2 * k, xerr=[v - ci[:, 0], ci[:, 1] - v], fmt="o",
                         color=colour, ms=4, lw=1)
    axes[2].set_yticks(y, names)
    axes[2].set(xlabel="layer orders flagged at the pilot threshold", xlim=(-0.02, 1.02),
                title="95 % intervals over seeds")
    for ax in axes:
        ax.spines[["top", "right"]].set_visible(False)
    fig.suptitle("Flagging spoofing orders when they first appear (simulation)")
    fig.tight_layout()
    fig.savefig(out, metadata={"Date": None})


def main(argv: list[str] | None = None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--out", type=Path, required=True)
    r.add_argument("--workers", type=int, default=4)
    p = sub.add_parser("plot")
    p.add_argument("--json", type=Path, required=True)
    p.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    if args.cmd == "run":
        text = json.dumps(_tidy(study(find_binary(), args.workers)), indent=1)
        args.out.write_text(text + "\n", encoding="utf-8", newline="\n")
    else:
        plot(json.loads(args.json.read_text(encoding="utf-8")), args.out)


if __name__ == "__main__":
    main()
