"""How well trust weights tell a spoofer's layers from honest depth, and what they do for the
market maker, in the simulation.

Runs the engine's `depth-trust` binary (`cargo build --release -p sentinel-agents`) on one range
of seeds in three settings: the standard market, the same with each layer split into 25 orders of
honest size, and the market whose noise trader follows the price. Simulated, not real data; the
numbers describe pilot seeds and carry no test.

    python -m sentinel_analysis.depth_trust --out docs/evidence/depth-trust.json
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
from scipy.stats import rankdata

SCORES = ("anonymous", "no_quantity", "owner")
ARMS = ("anonymous", "ignore", "unweighted", "widening", "no-quantity", "owner")
SPOOFER, INFORMED = 3, 2
# A layer counts as recognised when it is first displayed at less than this weight.
RECOGNISED = 0.1

SETTINGS = {
    "standard": [],
    "split_layer": ["--layer-orders", "25"],
    "following": ["--following", "--steps", "20000"],
}


def find_binary() -> Path:
    """`SENTINEL_DEPTH_TRUST_BIN`, else the release build of this repository."""
    env = os.environ.get("SENTINEL_DEPTH_TRUST_BIN")
    if env:
        return Path(env)
    base = Path(__file__).resolve().parents[2] / "engine" / "target" / "release" / "depth-trust"
    for p in (base, base.with_suffix(".exe")):
        if p.exists():
            return p
    raise FileNotFoundError("depth-trust is not built: cargo build --release -p sentinel-agents")


def simulate(binary: Path, folder: Path, name: str, first_seed: int, seeds: int,
             options: list[str]) -> tuple[pd.DataFrame, pd.DataFrame]:
    """The runs and the orders of one setting. The orders are those of the runs in which the
    market maker used the anonymous weights."""
    runs, orders = folder / f"{name}-runs.csv", folder / f"{name}-orders.csv"
    subprocess.run([str(binary), "--out", str(runs), "--orders", str(orders), "--arms",
                    ",".join(ARMS), "--first-seed", str(first_seed), "--seeds", str(seeds),
                    *options], check=True)
    return pd.read_csv(runs), pd.read_csv(orders)


def ranked_apart(layer: np.ndarray, honest: np.ndarray) -> float:
    """Share of (layer, honest) pairs in which the layer has the lower weight; ties count half."""
    n, m = len(layer), len(honest)
    if n == 0 or m == 0:
        return float("nan")
    r = rankdata(np.concatenate([layer, honest]))[:n].sum()
    return float(1.0 - (r - n * (n + 1) / 2) / (n * m))


def mean_weight(orders: pd.DataFrame, score: str) -> float:
    """Mean weight of displayed depth, by quantity and time."""
    q = orders["quantity_sum"].sum()
    return float(orders[f"weighted_{score}"].sum() / q) if q > 0 else float("nan")


def separation(orders: pd.DataFrame, score: str) -> dict:
    on, off = orders[orders.spoofer == 1], orders[orders.spoofer == 0]
    layer, honest = on[on.owner == SPOOFER], on[on.owner != SPOOFER]
    by_seed = [ranked_apart(g.loc[g.owner == SPOOFER, f"mean_{score}"].to_numpy(),
                            g.loc[g.owner != SPOOFER, f"mean_{score}"].to_numpy())
               for _, g in on.groupby("seed")]
    return {
        "honest_weight": mean_weight(honest, score),
        "layer_weight": mean_weight(layer, score),
        "informed_weight": mean_weight(honest[honest.owner == INFORMED], score),
        "honest_weight_without_spoofer": mean_weight(off, score),
        "auc": ranked_apart(layer[f"mean_{score}"].to_numpy(), honest[f"mean_{score}"].to_numpy()),
        "auc_lowest_seed": float(np.min(by_seed)),
        **learning(layer, score),
    }


def learning(layer: pd.DataFrame, score: str) -> dict:
    """Seconds from a run's first layer to the first one recognised at sight, and the share
    recognised at sight among layers placed after the first minute."""
    seconds, late = [], []
    for _, g in layer.groupby("seed"):
        g = g.sort_values("placed_us")
        known = g[g[f"first_{score}"] < RECOGNISED]
        if len(known):
            seconds.append((known.first_us.iloc[0] - g.placed_us.iloc[0]) / 1e6)
        after = g[g.placed_us > 60_000_000]
        if len(after):
            late.append(float((after[f"first_{score}"] < RECOGNISED).mean()))
    return {
        "seconds_to_recognise_median": float(np.median(seconds)) if seconds else None,
        "seconds_to_recognise_max": float(np.max(seconds)) if seconds else None,
        "runs_never_recognised": int(layer.seed.nunique() - len(seconds)),
        "recognised_after_a_minute": float(np.mean(late)) if late else None,
    }


def arms(runs: pd.DataFrame) -> dict:
    """Mean adverse selection and P&L of the market maker per arm (ticks × lots a run), and the
    difference in adverse selection from reading depth in full, paired by seed."""
    out = {}
    for spoofer, name in ((1, "spoofer"), (0, "no_spoofer")):
        r = runs[runs.spoofer == spoofer]
        loss = r.pivot(index="seed", columns="arm", values="adverse_selection")
        pnl = r.pivot(index="seed", columns="arm", values="pnl")
        out[name] = {}
        for arm in ARMS:
            d = loss[arm] - loss["unweighted"]
            out[name][arm] = {
                "adverse_selection": float(loss[arm].mean()),
                "pnl": float(pnl[arm].mean()),
                "difference_from_unweighted": float(d.mean()),
                "difference_sd": float(d.std(ddof=1)),
                "seeds_lower": int((d < 0).sum()),
            }
    return out


def rounded(x):
    if isinstance(x, dict):
        return {k: rounded(v) for k, v in x.items()}
    return round(x, 4) if isinstance(x, float) else x


def study(binary: Path, first_seed: int, seeds: int) -> dict:
    out: dict = {"simulation": True, "first_seed": first_seed, "seeds": seeds,
                 "recognised_below_weight": RECOGNISED}
    with tempfile.TemporaryDirectory() as tmp:
        for name, options in SETTINGS.items():
            runs, orders = simulate(binary, Path(tmp), name, first_seed, seeds, options)
            out[name] = {"scores": {s: separation(orders, s) for s in SCORES}, "arms": arms(runs)}
    return rounded(out)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--first-seed", type=int, default=900)
    ap.add_argument("--seeds", type=int, default=20)
    a = ap.parse_args(argv)
    result = study(find_binary(), a.first_seed, a.seeds)
    a.out.write_text(json.dumps(result, indent=1, sort_keys=True) + "\n", encoding="utf-8",
                     newline="\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
