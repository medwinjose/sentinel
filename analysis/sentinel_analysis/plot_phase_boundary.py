"""
Plot Phase Boundary from ablation results.

Usage:
    python plot_phase_boundary.py <input.csv> <output.png>
"""
import argparse
import pandas as pd
import numpy as np
import matplotlib.pyplot as plt
from scipy import stats

def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("csv")
    parser.add_argument("output")
    args = parser.parse_args()

    df = pd.read_csv(args.csv)
    # df has spoofer_lambda0,noise_lambda0,seed,base_as,mod_as
    df['as_diff'] = df['base_as'] - df['mod_as']
    
    grouped = df.groupby(['spoofer_lambda0', 'noise_lambda0'])
    summary = grouped['as_diff'].agg(['mean', 'count']).reset_index()
    
    # Calculate p-values for significance marking
    sig = []
    for (s0, n0), group in grouped:
        t, p = stats.ttest_rel(group['base_as'], group['mod_as'])
        sig.append({'spoofer_lambda0': s0, 'noise_lambda0': n0, 'p_val': p})
    sig_df = pd.DataFrame(sig)
    
    summary = summary.merge(sig_df, on=['spoofer_lambda0', 'noise_lambda0'])
    summary['significant'] = summary['p_val'] < 0.01

    pivot_mean = summary.pivot(index='spoofer_lambda0', columns='noise_lambda0', values='mean')
    pivot_sig = summary.pivot(index='spoofer_lambda0', columns='noise_lambda0', values='significant')

    fig, ax = plt.subplots(figsize=(8, 6))
    im = ax.imshow(pivot_mean.values, cmap='RdBu_r', origin='lower', aspect='auto')
    
    ax.set_xticks(np.arange(len(pivot_mean.columns)))
    ax.set_yticks(np.arange(len(pivot_mean.index)))
    ax.set_xticklabels(pivot_mean.columns)
    ax.set_yticklabels(pivot_mean.index)
    ax.set_xlabel('Noise Flow (λ₀)')
    ax.set_ylabel('Spoofer Activity (λ₀)')
    ax.set_title('Phase Boundary: Trust-Aware MM Advantage')
    
    fig.colorbar(im, ax=ax, label='Mean AS Cost Δ (Base - Mod)')

    # Add text and significance markers
    for i in range(len(pivot_mean.index)):
        for j in range(len(pivot_mean.columns)):
            val = pivot_mean.values[i, j]
            is_sig = pivot_sig.values[i, j]
            text = f"{val:.0f}"
            if is_sig:
                text += "*"
            ax.text(j, i, text, ha="center", va="center", color="black" if abs(val) < pivot_mean.values.max()*0.5 else "white")

    fig.tight_layout()
    # Disable timestamp for byte-stability
    fig.savefig(args.output, metadata={'Date': None, 'Creation Time': None})
    print(f"Saved plot to {args.output}")

if __name__ == "__main__":
    main()
