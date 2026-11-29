"""Plot the market maker's P&L against its inventory variance per regime.

Usage:
    python plot_ablation.py <sweep.csv> <output.png>

The input is written by `sentinel-sim sweep --out <sweep.csv>` (simulation).
P&L is cash plus inventory at the final mid, in ticks times lots; inventory
variance is time-weighted, in lots squared. Each seed is run with the trust
modifier off (baseline, s = 0) and on. The plot is descriptive and computes no
test.
"""
import argparse

import matplotlib.pyplot as plt
import pandas as pd

def plot_pareto(df, regime_name, ax):
    # Filter by regime
    regime_df = df[df['Regime'] == regime_name]
    
    # Calculate mean stats
    mean_base_pnl = regime_df['Base_PnL'].mean()
    mean_base_var = regime_df['Base_Inv_Var'].mean()
    mean_mod_pnl = regime_df['Mod_PnL'].mean()
    mean_mod_var = regime_df['Mod_Inv_Var'].mean()
    
    # Scatter all points for background
    ax.scatter(regime_df['Base_Inv_Var'], regime_df['Base_PnL'], alpha=0.1, color='blue', label='Baseline s = 0 (per seed)')
    ax.scatter(regime_df['Mod_Inv_Var'], regime_df['Mod_PnL'], alpha=0.1, color='orange', label='Trust modifier on (per seed)')
    
    # Plot means
    ax.scatter(mean_base_var, mean_base_pnl, color='darkblue', marker='X', s=200, label='Baseline (mean)')
    ax.scatter(mean_mod_var, mean_mod_pnl, color='darkred', marker='X', s=200, label='Trust modifier on (mean)')
    
    # Arrow showing movement
    ax.annotate('', xy=(mean_mod_var, mean_mod_pnl), xytext=(mean_base_var, mean_base_pnl),
                arrowprops=dict(facecolor='black', shrink=0.05, width=1, headwidth=8))
    
    ax.set_title(f'Regime: {regime_name}')
    ax.set_xlabel('Inventory variance, time-weighted (lots²)')
    ax.set_ylabel('P&L (ticks × lots)')
    ax.grid(True, alpha=0.3)
    ax.legend(loc='lower right')

def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("input", help="CSV written by sentinel-sim sweep")
    parser.add_argument("output", help="PNG file to write")
    args = parser.parse_args()

    df = pd.read_csv(args.input)
    regimes = df['Regime'].unique()

    fig, axes = plt.subplots(1, len(regimes), figsize=(6 * len(regimes), 6))
    if len(regimes) == 1:
        axes = [axes]

    for i, regime in enumerate(regimes):
        plot_pareto(df, regime, axes[i])

    fig.suptitle('Simulation: market maker P&L vs inventory variance')
    plt.tight_layout()
    plt.savefig(args.output, dpi=300)
    print(f"Plot saved to {args.output}")


if __name__ == '__main__':
    main()
