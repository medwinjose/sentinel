"""Branching ratio of the aggressive-order Hawkes model by day and by baseline, drawn from
the derived statistics in ``docs/evidence/hawkes.json``.

    python -m sentinel_analysis.empirical.plot_hawkes \
        --json docs/evidence/hawkes.json --out docs/figures/hawkes-branching.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

RUNG_LABELS = {
    "B0": "rate per day",
    "B1": "day × hour shape",
    "B2": "rate per day and hour",
}


def plot(result: dict, out: Path) -> None:
    plt.rcParams["svg.hashsalt"] = "sentinel"
    fig, (ax1, ax2) = plt.subplots(
        1, 2, figsize=(9.6, 4.2), gridspec_kw={"width_ratios": [2.2, 1]}
    )
    days = list(result["by_day_M2_B2"])
    train = set(result["days"]["train"])
    for x, day in enumerate(days):
        r = result["by_day_M2_B2"][day]
        lo, hi = r["ci"]["rho"]
        colour = "tab:blue" if day in train else "tab:orange"
        ax1.errorbar(
            x,
            r["rho"],
            yerr=[[r["rho"] - lo], [hi - r["rho"]]],
            fmt="o",
            color=colour,
            capsize=3,
        )
    ax1.set_xticks(range(len(days)))
    ax1.set_xticklabels([d[2:7] for d in days], rotation=45, fontsize=8)
    ax1.set_ylabel("branching ratio (spectral radius of N)")
    ax1.set_title("by day, baseline per day and hour", fontsize=10)
    ax1.plot([], [], "o", color="tab:blue", label="training day")
    ax1.plot([], [], "o", color="tab:orange", label="test day")
    ax1.legend(fontsize=8, loc="lower left")
    rungs = ("B0", "B1", "B2")
    for x, rung in enumerate(rungs):
        r = result["train_M2_by_rung"][rung]
        lo, hi = r["ci"]["rho"]
        ax2.errorbar(
            x,
            r["rho"],
            yerr=[[r["rho"] - lo], [hi - r["rho"]]],
            fmt="s",
            color="tab:blue",
            capsize=3,
        )
    ax2.set_xticks(range(len(rungs)))
    ax2.set_xticklabels([RUNG_LABELS[r] for r in rungs], rotation=20, fontsize=8)
    ax2.set_title("training days, by baseline", fontsize=10)
    # the critical value 1 stays in view; the lower limit follows the data
    lo = min(ax1.get_ylim()[0], ax2.get_ylim()[0])
    for ax in (ax1, ax2):
        ax.set_ylim(lo, 1.0)
        ax.axhline(1.0, color="grey", linewidth=0.8, linestyle=":")
    fig.suptitle(
        "Aggressive orders, Deribit BTC-PERPETUAL (empirical); bars: 95 % CI",
        fontsize=10,
    )
    fig.tight_layout()
    out.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out, format="svg", metadata={"Date": None})
    plt.close(fig)


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--json", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    plot(json.loads(args.json.read_text(encoding="utf-8")), args.out)


if __name__ == "__main__":
    main()
