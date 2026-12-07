"""Signature plot of the mid-price's realised variance, with the
noise-robust estimates, drawn from the derived statistics in
``docs/evidence/volatility.json``.

    python -m sentinel_analysis.empirical.plot_volatility \
        --json docs/evidence/volatility.json --out docs/figures/volatility-signature.svg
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
    p = result["pooled"]
    deltas = result["settings"]["signature_deltas"]
    rv = [p[f"rv_{d}"]["value"] for d in deltas]
    lo = [p[f"rv_{d}"]["ci"][0] for d in deltas]
    hi = [p[f"rv_{d}"]["ci"][1] for d in deltas]
    fig, ax = plt.subplots(figsize=(6.4, 4.2))
    ax.fill_between(deltas, lo, hi, color="#c6dbef", linewidth=0)
    ax.plot(
        deltas, rv, marker="o", color="tab:blue", label="realised variance", zorder=3
    )
    styles = (
        ("rk", "realised kernel", "tab:red", "-"),
        ("pa", "pre-averaging", "tab:green", "--"),
        ("tsrv", "two-scales", "tab:grey", ":"),
        ("rv_tick", "every mid change", "black", "-."),
    )
    for key, label, colour, ls in styles:
        ax.axhline(
            p[key]["value"], color=colour, linestyle=ls, linewidth=1.2, label=label
        )
    ax.set_xscale("log")
    ax.set_xticks(deltas)
    ax.set_xticklabels([str(d) for d in deltas])
    ax.set_ylim(bottom=0)
    ax.set_xlabel("sampling interval (s)")
    ax.set_ylabel("variance rate of the mid (ticks² per second)")
    ax.set_title("Deribit BTC-PERPETUAL, 12 days (empirical); band: 95 % CI")
    ax.legend(fontsize=8, loc="lower right")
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
