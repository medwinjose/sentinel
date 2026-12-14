"""Touch intensities of the queue-reactive model and its held-out validation, drawn from the
derived statistics in ``docs/evidence/queue-reactive.json``.

    python -m sentinel_analysis.empirical.plot_queue_reactive \
        --json docs/evidence/queue-reactive.json --out docs/figures/queue-reactive.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

TYPES = (("insertion", "tab:blue"), ("cancellation", "tab:orange"), ("market", "tab:red"))
STATS = (
    ("wide_spread_share", "time with spread ≥ 2 ticks"),
    ("ofi_r2_1s", "OFI R² at 1 s"),
    ("rv_1s", "variance at 1 s"),
    ("rv_60s", "variance at 60 s"),
    ("response_1", "response R(1)"),
)


def plot(result: dict, out: Path) -> None:
    plt.rcParams["svg.hashsalt"] = "sentinel"
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.0, 4.2))
    cells = [
        c
        for c in result["model"]["cells"]
        if c["spread"] == "one_tick" and c["opposite_regime"] == "usual"
    ]
    cells.sort(key=lambda c: c["units"])
    n = [c["units"] for c in cells]
    for name, colour in TYPES:
        ax1.plot(n, [c[name]["rate"] for c in cells], "o-", color=colour, markersize=3, label=name)
        ax1.fill_between(
            n,
            [c[name]["interval"][0] for c in cells],
            [c[name]["interval"][1] for c in cells],
            color=colour,
            alpha=0.2,
            linewidth=0,
        )
    ax1.set_xlabel("touch size (average event sizes)")
    ax1.set_ylabel("events per second")
    ax1.set_title("training days, spread one tick, opposite touch usual", fontsize=10)
    ax1.legend(fontsize=8)

    test = result["data"]["test"]
    x = range(len(STATS))
    width = 0.38
    for k, (size_model, colour) in enumerate((("unit", "tab:green"), ("empirical", "tab:purple"))):
        m = result["models"][size_model]["test"]
        ratios = [m[key] / test[key] if test[key] else float("nan") for key, _ in STATS]
        ax2.bar([i + (k - 0.5) * width for i in x], ratios, width, color=colour, label=f"{size_model} jumps")
    ax2.axhline(1.0, color="black", linewidth=0.8)
    ax2.set_yscale("log")
    ax2.set_xticks(list(x))
    ax2.set_xticklabels([label for _, label in STATS], rotation=20, ha="right", fontsize=8)
    ax2.set_ylabel("model / data, test days")
    ax2.set_title("simulation against the held-out days (1 = equal)", fontsize=10)
    ax2.legend(fontsize=8)
    fig.suptitle("Deribit BTC-PERPETUAL touch, queue-reactive model (simulation and data)", fontsize=11)
    fig.tight_layout()
    out.parent.mkdir(parents=True, exist_ok=True)
    fig.savefig(out, metadata={"Date": None})
    plt.close(fig)


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--json", type=Path, default=Path("docs/evidence/queue-reactive.json"))
    ap.add_argument("--out", type=Path, default=Path("docs/figures/queue-reactive.svg"))
    a = ap.parse_args(argv)
    plot(json.loads(a.json.read_text(encoding="utf-8")), a.out)


if __name__ == "__main__":
    main()
