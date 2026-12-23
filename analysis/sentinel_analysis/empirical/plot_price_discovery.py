"""Lead and lag between the venues' trade prices, drawn from the statistics in
``docs/evidence/price-discovery.json``.

    python -m sentinel_analysis.empirical.plot_price_discovery \
        --json docs/evidence/price-discovery.json --out docs/figures/price-discovery.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt

from .price_discovery import DAYS, SHIFTS

NAMES = {"binance-futures": "Binance", "bybit": "Bybit", "okex-swap": "OKX"}
COLOURS = ("#257de0", "#f47230", "#00b894")
SHOWN_MS = 100


def label(pair: str) -> str:
    return " and ".join(NAMES[v] for v in pair.split("/"))


def plot(result: dict, out: Path) -> None:
    plt.rcParams.update(
        {
            "svg.hashsalt": "price-discovery",
            "text.color": "#191919",
            "axes.labelcolor": "#666666",
            "xtick.color": "#666666",
            "ytick.color": "#666666",
            "axes.edgecolor": "#cccccc",
        }
    )
    fig, (left, right) = plt.subplots(1, 2, figsize=(10.0, 4.2))
    keep = abs(SHIFTS) <= SHOWN_MS
    for (name, pair), colour in zip(result["pairs"].items(), COLOURS, strict=True):
        e = pair["exchange"]
        rho = [r for r, k in zip(e["correlation"], keep, strict=True) if k]
        left.plot(SHIFTS[keep], rho, color=colour, lw=2, label=label(name))
        left.plot(e["lag_ms"]["value"], max(rho), "o", color=colour, ms=7)
        ratios = [e["ratio_by_day"][d] for d in DAYS]
        right.plot(range(len(DAYS)), ratios, "o-", color=colour, ms=7, lw=1)
    left.axvline(0, color="#999999", lw=1, zorder=0)
    left.set_xlabel("second venue later than the first by (ms)")
    left.set_ylim(bottom=0)
    left.set_ylabel("correlation of price changes")
    left.set_title(
        "All days; dot: the lag, where the correlation is highest",
        loc="left",
        fontsize=10,
    )
    left.legend(frameon=False, fontsize=9)
    right.axhline(1, color="#999999", lw=1, zorder=0)
    right.set_yscale("log", base=2)
    right.set_yticks([0.5, 0.7, 1, 1.4, 2], ["0.5", "0.7", "1", "1.4", "2"])
    right.set_ylim(0.45, 2.2)
    for y, text in ((2.1, "first venue leads"), (0.47, "second venue leads")):
        right.text(0, y, text, fontsize=8, color="#666666", va="center")
    right.set_xticks(range(len(DAYS)), [d[2:7] for d in DAYS], rotation=45)
    right.set_ylabel("lead-lag ratio")
    right.set_title("By day (first of each month)", loc="left", fontsize=10)
    for ax in (left, right):
        ax.spines[["top", "right"]].set_visible(False)
        ax.grid(axis="y", color="#eeeeee")
        ax.set_axisbelow(True)
    fig.suptitle(
        "Bitcoin perpetuals against USDT: trade prices on the exchanges' own clocks",
        x=0.01,
        ha="left",
        fontsize=11,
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
