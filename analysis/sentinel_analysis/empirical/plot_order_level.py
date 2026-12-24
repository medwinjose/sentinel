"""The depth weights on real orders, drawn from the statistics in
``docs/evidence/order-level.json``.

    python -m sentinel_analysis.empirical.plot_order_level \
        --json docs/evidence/order-level.json --out docs/figures/order-level.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np

BLUE, ORANGE, GREEN = "#257de0", "#f47230", "#00b894"
# Mean lives of the simulator's resting orders in its two markets, in seconds.
SIMULATED = ((5.0, "simulator, standard market", "-"), (0.59, "simulator, following market", "--"))


def plot(result: dict, out: Path) -> None:
    plt.rcParams.update(
        {
            "svg.hashsalt": "order-level",
            "text.color": "#191919",
            "axes.labelcolor": "#666666",
            "xtick.color": "#666666",
            "ytick.color": "#666666",
            "axes.edgecolor": "#cccccc",
        }
    )
    main = result["variants"]["main"]
    fig, (left, right) = plt.subplots(1, 2, figsize=(10.0, 4.2))
    curve = main["life_curve"]
    t = np.array(curve["seconds"])
    left.plot(t, 100 * np.array(curve["left"]), color=BLUE, lw=2, label="real orders")
    for mean, name, style in SIMULATED:
        left.plot(t, 100 * (1 - np.exp(-t / mean)), style, color="#999999", lw=1.5, label=name)
    left.set_xscale("log")
    left.set_xlim(0.03, 100)
    left.set_xlabel("seconds since the order was shown")
    left.set_ylabel("orders gone (%)")
    left.set_title("How long orders near the best price stay", loc="left", fontsize=10)
    left.legend(frameon=False, fontsize=9, loc="lower right")
    days = main["by_day"]
    x = [int(d[-2:]) for d in result["days"]]
    for key, name, colour in (
        ("auc_direction_full", "depth in full", BLUE),
        ("anonymous_auc_direction", "anonymous weights", ORANGE),
        ("owner_auc_direction", "owner weights", GREEN),
    ):
        right.plot(x, days[key], "o-", color=colour, ms=5, lw=1, label=name)
    right.axhline(0.5, color="#999999", lw=1, zorder=0)
    right.set_ylim(0.48, 0.86)
    right.set_xlabel("day of December 2025")
    right.set_ylabel("AUC (0.5: says nothing)")
    right.set_title("What depth says about the next price change", loc="left", fontsize=10)
    right.legend(frameon=False, fontsize=9, loc="lower left", bbox_to_anchor=(0, 0.06))
    for ax in (left, right):
        ax.spines[["top", "right"]].set_visible(False)
    fig.tight_layout()
    fig.savefig(out, format="svg", metadata={"Date": None})
    plt.close(fig)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--json", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args()
    plot(json.loads(a.json.read_text()), a.out)


if __name__ == "__main__":
    main()
