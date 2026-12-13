"""Test-day skill and AUC of the mid-price predictors, drawn from the derived
statistics in ``docs/evidence/prediction.json`` and, if given,
``docs/evidence/prediction-nonlinear.json`` (gradient-boosted trees and the
network; in the AUC panel, their classifiers).

    python -m sentinel_analysis.empirical.plot_prediction \
        --json docs/evidence/prediction.json \
        --nonlinear docs/evidence/prediction-nonlinear.json \
        --out docs/figures/prediction-skill.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

MODELS = (
    ("micro_price", "micro-price", "tab:blue"),
    ("micro_price_all_moves", "micro-price, all moves", "tab:cyan"),
    ("weighted_mid", "weighted mid", "tab:grey"),
    ("ofi", "order-flow imbalance", "tab:green"),
    ("ridge", "ridge regression", "tab:orange"),
    ("logistic", "logistic regression", "tab:red"),
    ("tree", "gradient-boosted trees", "tab:purple"),
    ("network", "network, one hidden layer", "tab:brown"),
)


def merge(result: dict, nonlinear: dict) -> dict:
    """Adds the trees' and the network's test statistics to the linear
    results; in the AUC panel each family is shown by its classifier."""
    for h, r in result["horizons"].items():
        n = nonlinear["horizons"][h]
        for fam in ("tree", "network"):
            r["skill"][fam] = n["skill"][fam]
            r["skill_ci"][fam] = n["skill_ci"][fam]
            r["auc"][fam] = n["auc"][f"{fam}_classifier"]
            r["auc_ci"][fam] = n["auc_ci"][f"{fam}_classifier"]
    return result


def _panel(ax, result, metric, ci_key, keys, title, ylabel, clip=None):
    horizons = list(result["horizons"])
    keys = [
        k for k in keys if any(k[0] in r[metric] for r in result["horizons"].values())
    ]
    width = 0.8 / len(keys)
    for j, (key, label, colour) in enumerate(keys):
        xs, ys, lo, hi = [], [], [], []
        for i, h in enumerate(horizons):
            r = result["horizons"][h]
            if key not in r[metric]:
                continue
            v, (a, b) = r[metric][key], r[ci_key][key]
            if clip is not None:
                v, a, b = (min(max(u, clip[0]), clip[1]) for u in (v, a, b))
            xs.append(i + (j - (len(keys) - 1) / 2) * width)
            ys.append(v)
            lo.append(v - a)
            hi.append(b - v)
        ax.errorbar(
            xs, ys, yerr=[lo, hi], fmt="o", color=colour, markersize=4, label=label
        )
    ax.set_xticks(range(len(horizons)))
    ax.set_xticklabels([f"{h} s" for h in horizons])
    ax.set_xlabel("horizon")
    ax.set_ylabel(ylabel)
    ax.set_title(title, fontsize=10)


def plot(result: dict, out: Path) -> None:
    plt.rcParams["svg.hashsalt"] = "sentinel"
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.0, 4.4))
    skill_models = [m for m in MODELS if m[0] != "logistic"]
    _panel(
        ax1,
        result,
        "skill",
        "skill_ci",
        skill_models,
        "MSE skill against no change (axis clipped to −0.05 … 0.05)",
        "1 − MSE / MSE(no change)",
        clip=(-0.05, 0.05),
    )
    ax1.axhline(0.0, color="black", linewidth=0.6)
    ax1.set_ylim(-0.052, 0.052)
    _panel(
        ax2,
        result,
        "auc",
        "auc_ci",
        MODELS,
        "direction of the mid change: AUC",
        "AUC",
    )
    ax2.axhline(0.5, color="black", linewidth=0.6)
    ax2.legend(fontsize=7, loc="upper right")
    fig.suptitle(
        "Mid-price predictors on the test days, Deribit BTC-PERPETUAL (empirical);"
        " bars: 95 % block-bootstrap CI",
        fontsize=10,
    )
    fig.tight_layout()
    out.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out, format="svg", metadata={"Date": None})
    plt.close(fig)


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--json", type=Path, required=True)
    ap.add_argument("--nonlinear", type=Path)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    result = json.loads(args.json.read_text(encoding="utf-8"))
    if args.nonlinear is not None:
        result = merge(result, json.loads(args.nonlinear.read_text(encoding="utf-8")))
    plot(result, args.out)


if __name__ == "__main__":
    main()
