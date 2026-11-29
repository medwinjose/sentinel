"""Plot the mean paired difference in adverse selection over the intensity grid.

Usage:
    python plot_phase_boundary.py <grid.csv> <output.png>

The input is written by `sentinel-sim phase-boundary --out <grid.csv>` (simulation).
Adverse selection is the market maker's loss from the mid moving against each
fill over the 5 s after it, summed over fills, in ticks times lots; it does not
contain the fill price, so a wider spread does not lower it by construction.
Each cell is the mean over seeds of `mod_as - base_as` (trust modifier on minus
the baseline s = 0), so a negative value means less adverse selection with the
modifier. The plot is descriptive and computes no test; any test over the 30
cells needs a correction for 30 comparisons.
"""
import argparse

import matplotlib.pyplot as plt
import numpy as np
import pandas as pd


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("input", help="CSV written by sentinel-sim phase-boundary")
    parser.add_argument("output", help="PNG file to write")
    args = parser.parse_args()

    df = pd.read_csv(args.input)
    df["difference"] = df["mod_as"] - df["base_as"]
    cells = df.groupby(["spoofer_lambda0", "noise_lambda0"])["difference"]
    means = cells.mean().unstack()
    counts = cells.count()
    low, high = counts.min(), counts.max()
    seeds = f"{low}" if low == high else f"{low}–{high}"

    # A scale symmetric about zero, so that the colour shows the sign.
    limit = float(np.nanmax(np.abs(means.values))) or 1.0
    fig, ax = plt.subplots(figsize=(8, 6))
    image = ax.imshow(
        means.values, cmap="RdBu_r", vmin=-limit, vmax=limit, origin="lower", aspect="auto"
    )
    ax.set_xticks(np.arange(len(means.columns)), labels=means.columns)
    ax.set_yticks(np.arange(len(means.index)), labels=means.index)
    ax.set_xlabel("Noise trader base intensity (λ₀)")
    ax.set_ylabel("Spoofer base intensity (λ₀)")
    ax.set_title(
        f"Simulation: adverse selection at 5 s, trust modifier minus baseline\n"
        f"mean over {seeds} seeds per cell",
        fontsize=11,
    )
    fig.colorbar(image, ax=ax, label="Mean difference (ticks × lots)")

    for (row, column), value in np.ndenumerate(means.values):
        colour = "white" if abs(value) > 0.6 * limit else "black"
        ax.text(column, row, f"{value:.0f}", ha="center", va="center", color=colour)

    fig.tight_layout()
    fig.savefig(args.output, dpi=150)
    print(f"Saved plot to {args.output}")


if __name__ == "__main__":
    main()
