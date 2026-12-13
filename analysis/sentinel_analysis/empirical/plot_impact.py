"""Sign autocorrelation, response and propagator of Deribit aggressive orders, drawn from the
derived statistics in ``docs/evidence/impact.json``.

    python -m sentinel_analysis.empirical.plot_impact \
        --json docs/evidence/impact.json --out docs/figures/impact-response.svg
"""

from __future__ import annotations

import argparse
import json
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt


def _band(ax, x, ci, colour):
    lo = [c[0] for c in ci]
    hi = [c[1] for c in ci]
    ax.fill_between(x, lo, hi, color=colour, alpha=0.2, linewidth=0)


def plot(result: dict, out: Path) -> None:
    plt.rcParams["svg.hashsalt"] = "sentinel"
    fig, (ax1, ax2, ax3) = plt.subplots(1, 3, figsize=(12.0, 4.0))
    lags = result["train"]["lags"]

    for key, colour, label in (
        ("train", "tab:blue", "training days"),
        ("test", "tab:orange", "test days"),
    ):
        r = result[key]
        pos = [(lag, c) for lag, c in zip(lags, r["C"]) if c is not None and c > 0]
        ax1.loglog(
            [p[0] for p in pos],
            [p[1] for p in pos],
            "o-",
            color=colour,
            markersize=3,
            label=label,
        )
    ax1.set_xlabel("lag (aggressive orders)")
    ax1.set_ylabel("sign autocorrelation C(lag)")
    ax1.set_title(f"C, test days: exponent {result['test']['gamma']:.2f}", fontsize=10)
    ax1.legend(fontsize=8)

    for key, colour, label in (
        ("train", "tab:blue", "training days"),
        ("test", "tab:orange", "test days"),
    ):
        r = result[key]
        ax2.semilogx(lags, r["R_ticks"], "o-", color=colour, markersize=3, label=label)
        _band(ax2, lags, r["R_ci"], colour)
    ax2.semilogx(
        lags,
        result["response_predicted_test"],
        "--",
        color="black",
        linewidth=1,
        label="test, predicted from the training kernel",
    )
    ax2.set_xlabel("lag (aggressive orders)")
    ax2.set_ylabel("response R(lag), ticks")
    ax2.set_title("mid change after an order, signed", fontsize=10)
    ax2.legend(fontsize=7)

    g = result["propagator"]
    ax3.semilogx(
        lags, g["G_ticks"], "o-", color="tab:blue", markersize=3, label="propagator G"
    )
    _band(ax3, lags, g["G_ci"], "tab:blue")
    ax3.axhline(
        g["no_decay_G1_ticks"], color="grey", linestyle=":", label="no-decay model"
    )
    ax3.set_xlabel("lag (aggressive orders)")
    ax3.set_ylabel("G(lag), ticks")
    ax3.set_title("impact kernel, training days", fontsize=10)
    ax3.legend(fontsize=8)

    fig.suptitle(
        "Aggressive orders, Deribit BTC-PERPETUAL (empirical); bands: 95 % CI",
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
