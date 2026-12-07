"""Figure of the micro-price adjustment by imbalance bucket, drawn from the
derived statistics in ``docs/evidence/microprice.json``.

    python -m sentinel_analysis.empirical.plot_microprice \
        --json docs/evidence/microprice.json --out docs/figures/microprice.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt


def plot(result: dict, out: Path) -> None:
    plt.rcParams["svg.hashsalt"] = "sentinel"
    n = result["n_imb"]
    x = result["bucket_mean_imbalance"]
    g = result["g_star"]
    fig, ax = plt.subplots(figsize=(6.4, 4.2))
    for s, colour in ((1, "tab:blue"), (2, "tab:orange")):
        ax.plot(
            x,
            g[(s - 1) * n : s * n],
            marker="o",
            color=colour,
            label=f"micro-price, spread {s} tick{'s' if s > 1 else ''}",
        )
        ax.plot(
            x,
            [(v - 0.5) * s for v in x],
            linestyle="--",
            color=colour,
            label=f"weighted mid, spread {s} tick{'s' if s > 1 else ''}",
        )
    ax.axhline(0.0, color="grey", linewidth=0.8, label="mid")
    ax.set_xlabel("imbalance I = bid size / (bid size + ask size), bucket mean")
    ax.set_ylabel("adjustment to the mid (ticks of 0.5 USD)")
    ax.set_title("Deribit BTC-PERPETUAL, six training days (empirical)")
    ax.legend(fontsize=8, loc="upper left")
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
