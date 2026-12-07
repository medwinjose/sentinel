"""Micro-price of the Deribit BTC-PERPETUAL touch and a comparison of
short-horizon predictors of the mid-price.

The micro-price follows the method of Stoikov's public notebook
(``sstoikov/microprice``): the state is the imbalance bucket and the spread;
each quote row is one step of a Markov chain; from the transitions in which the
mid does not move (Q), the mid changes (R1, over K = −1, −½, +½, +1 tick) and
the states reached by a mid change (R2), the expected mid change over the next
six moves is G* = Σ_{k=0}^{5} B^k G1, with G1 = (1 − Q)^−1 R1 K and
B = (1 − Q)^−1 R2. The data are symmetrised (mirror bucket, negated change).

Predictors of the mid change over h seconds, compared out of sample by mean
squared error: the mid (no change), the weighted mid, the micro-price and a
linear predictor on the order-flow imbalance of the preceding h seconds.
Estimates use the first six days, scores the last six. The book is trusted only
inside a segment. Prices are in ticks.

    python -m sentinel_analysis.empirical.microprice \
        --processed data/processed/tardis/deribit --out microprice.json
"""

from __future__ import annotations

import argparse
import json
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import stats

from .microstructure import (
    BLOCK_SECONDS,
    BOOTSTRAP_RESAMPLES,
    TEST_DAYS,
    TRAIN_DAYS,
    US,
    Touch,
    _block_sums,
    _ci,
    _load,
    _resample_weights,
    block_labels,
    holm,
    ofi_increments,
    ols_fit,
    segment_bounds,
    state_index,
)

N_IMB = 10
N_SPREAD = 2
K = np.array([-1.0, -0.5, 0.5, 1.0])
TERMS = 6
HORIZONS = (1, 10, 60)
SEED = 39
PREDICTORS = ("mid", "weighted_mid", "micro_price", "ofi")


# ---------------------------------------------------------------------------
# State space
# ---------------------------------------------------------------------------


def imbalance(t: Touch) -> np.ndarray:
    """I = Q_b / (Q_b + Q_a); ½ when both sizes are zero."""
    tot = t.bq + t.aq
    return np.divide(t.bq, tot, out=np.full(len(tot), 0.5), where=tot > 0)


def bucket_edges(values: np.ndarray, n_imb: int = N_IMB) -> np.ndarray:
    """Interior edges at the quantiles of the pooled values {I, 1 − I}, so
    the edges are symmetric about ½."""
    pooled = np.concatenate([values, 1.0 - values])
    return np.quantile(pooled, np.linspace(0.0, 1.0, n_imb + 1)[1:-1])


def buckets(values: np.ndarray, edges: np.ndarray) -> np.ndarray:
    return np.searchsorted(edges, values, side="right")


def spread_ticks(t: Touch) -> np.ndarray:
    return np.rint(t.ap - t.bp).astype(np.int64)


def states(t: Touch, edges: np.ndarray, n_spread: int = N_SPREAD) -> np.ndarray:
    """State index (spread − 1)·n_imb + bucket, or −1 outside the state
    space (spread below 1 or above n_spread ticks)."""
    n_imb = len(edges) + 1
    sp = spread_ticks(t)
    b = buckets(imbalance(t), edges)
    inside = (sp >= 1) & (sp <= n_spread)
    return np.where(inside, (sp - 1) * n_imb + b, -1)


@dataclass
class Transitions:
    x: np.ndarray  # state of the row
    x_next: np.ndarray  # state of the next row (−1 outside)
    dm: np.ndarray  # mid change, ticks
    n_rows_in_state: int  # transitions from a state inside the space
    n_dropped_large_move: int  # of those, |ΔM| > 1 tick, dropped


def transitions(t: Touch, edges: np.ndarray, n_spread: int = N_SPREAD) -> Transitions:
    """Row-to-next-row transitions inside one segment from a state inside the
    space; mid changes rounded to half ticks; |ΔM| > 1 tick dropped."""
    x = states(t, edges, n_spread)
    mid = t.mid
    dm = np.rint((mid[1:] - mid[:-1]) * 2.0) / 2.0
    ok = (t.seg[1:] == t.seg[:-1]) & (x[:-1] >= 0)
    small = np.abs(dm) <= 1.0
    keep = ok & small
    return Transitions(
        x[:-1][keep],
        x[1:][keep],
        dm[keep],
        int(ok.sum()),
        int((ok & ~small).sum()),
    )


# ---------------------------------------------------------------------------
# Estimator
# ---------------------------------------------------------------------------


@dataclass
class MicroPrice:
    n_imb: int
    n_spread: int
    g1: np.ndarray
    b: np.ndarray
    g_star: np.ndarray
    total: np.ndarray  # transitions per state, after symmetrisation

    def adjustment(self, x: np.ndarray) -> np.ndarray:
        """G* of each state; 0 outside the space or for an unseen state."""
        out = np.zeros(len(x))
        inside = x >= 0
        out[inside] = self.g_star[x[inside]]
        out[inside] = np.where(self.total[x[inside]] > 0, out[inside], 0.0)
        return out


def mirror(x: np.ndarray, n_imb: int) -> np.ndarray:
    """The state with the mirror imbalance bucket and the same spread."""
    s, b = np.divmod(x, n_imb)
    return np.where(x >= 0, s * n_imb + (n_imb - 1 - b), -1)


def estimate(
    x: np.ndarray,
    x_next: np.ndarray,
    dm: np.ndarray,
    n_imb: int,
    n_spread: int,
    symmetrise: bool = True,
    terms: int = TERMS,
) -> MicroPrice:
    """G1, B and G* from transitions (state, next state, mid change)."""
    if symmetrise:
        x = np.concatenate([x, mirror(x, n_imb)])
        x_next = np.concatenate([x_next, mirror(x_next, n_imb)])
        dm = np.concatenate([dm, -dm])
    n = n_imb * n_spread
    total = np.bincount(x, minlength=n).astype(float)
    stay = (dm == 0) & (x_next >= 0)
    q = np.zeros((n, n))
    np.add.at(q, (x[stay], x_next[stay]), 1.0)
    move = dm != 0
    k_idx = np.searchsorted(K, dm[move])
    if np.any(K[np.minimum(k_idx, len(K) - 1)] != dm[move]):
        raise ValueError("a mid change outside K")
    r1 = np.zeros((n, len(K)))
    np.add.at(r1, (x[move], k_idx), 1.0)
    jump = move & (x_next >= 0)
    r2 = np.zeros((n, n))
    np.add.at(r2, (x[jump], x_next[jump]), 1.0)
    denom = np.where(total > 0, total, 1.0)[:, None]
    q, r1, r2 = q / denom, r1 / denom, r2 / denom
    inv = np.linalg.inv(np.eye(n) - q)
    g1 = inv @ r1 @ K
    b = inv @ r2
    g = np.zeros(n)
    term = g1
    for _ in range(terms):
        g = g + term
        term = b @ term
    return MicroPrice(n_imb, n_spread, g1, b, g, total)


# ---------------------------------------------------------------------------
# Prediction comparison
# ---------------------------------------------------------------------------


def eval_starts(t: Touch, h: int) -> np.ndarray:
    """Whole-second start times s with [s − h, s + h] inside one segment: the
    segment's first row strictly before s − h and its last row at or after
    s + h."""
    hu = h * US
    out = []
    for first, last in segment_bounds(t).itertuples(index=False):
        s0 = ((first + hu) // US + 1) * US
        s1 = last - hu
        if s1 >= s0:
            out.append(np.arange(s0, s1 + 1, US, dtype=np.int64))
    if not out:
        return np.zeros(0, dtype=np.int64)
    return np.unique(np.concatenate(out))


def horizon_table(t: Touch, h: int, mp: MicroPrice, edges: np.ndarray) -> pd.DataFrame:
    """One row per start time: the mid change over h seconds and the inputs
    of each predictor, taken from the state at s (and the OFI of [s − h, s])."""
    s = eval_starts(t, h)
    i_lag = state_index(t, s - h * US)
    i0 = state_index(t, s)
    i1 = state_index(t, s + h * US)
    c = np.cumsum(ofi_increments(t))
    mid = t.mid
    x = states(t, edges, mp.n_spread)[i0]
    return pd.DataFrame(
        {
            "start_us": s,
            "dp": mid[i1] - mid[i0],
            "wm_adj": (imbalance(t)[i0] - 0.5) * (t.ap[i0] - t.bp[i0]),
            "micro_adj": mp.adjustment(x),
            "outside": x < 0,
            "ofi_lag": c[i0] - c[i_lag],
        }
    )


def forecasts(df: pd.DataFrame, a: float, b: float) -> dict[str, np.ndarray]:
    return {
        "mid": np.zeros(len(df)),
        "weighted_mid": df["wm_adj"].to_numpy(),
        "micro_price": df["micro_adj"].to_numpy(),
        "ofi": a + b * df["ofi_lag"].to_numpy(),
    }


def compare(
    train: pd.DataFrame,
    test: pd.DataFrame,
    n_boot: int = BOOTSTRAP_RESAMPLES,
    seed: int = SEED,
    block_s: int = BLOCK_SECONDS,
) -> dict:
    """Test MSE of each predictor, skill against the mid, and the paired
    differences micro-price − other with block-bootstrap intervals."""
    a, b = ols_fit(train["ofi_lag"].to_numpy(), train["dp"].to_numpy())
    y = test["dp"].to_numpy()
    f = forecasts(test, a, b)
    se = {k: (y - v) ** 2 for k, v in f.items()}
    lab = block_labels(test["start_us"].to_numpy(), block_s)
    sums = _block_sums(lab, {"n": np.ones(len(y)), **{k: v for k, v in se.items()}})
    w = _resample_weights(len(sums), np.random.default_rng(seed), n_boot)
    n_w = w @ sums["n"].to_numpy()
    mse_w = {k: (w @ sums[k].to_numpy()) / n_w for k in PREDICTORS}
    out: dict = {
        "ofi_intercept": a,
        "ofi_slope": b,
        "n_train": len(train),
        "n_test": len(test),
        "test_dp_var": float(y.var()),
        "share_outside_state_space": float(test["outside"].mean()),
        "mse": {k: float(se[k].mean()) for k in PREDICTORS},
        "skill": {},
        "skill_ci": {},
        "hit_rate": {},
        "diff": {},
    }
    for k in PREDICTORS:
        out["skill"][k] = float(1.0 - se[k].mean() / se["mid"].mean())
        out["skill_ci"][k] = _ci(1.0 - mse_w[k] / mse_w["mid"])
        m = (y != 0) & (f[k] != 0)
        out["hit_rate"][k] = {
            "n": int(m.sum()),
            "rate": (
                float((np.sign(f[k][m]) == np.sign(y[m])).mean()) if m.any() else None
            ),
        }
    for k in ("mid", "weighted_mid", "ofi"):
        d = se["micro_price"] - se[k]
        boot = mse_w["micro_price"] - mse_w[k]
        sd = float(boot.std(ddof=1))
        z = float(d.mean() / sd) if sd > 0 else float("nan")
        out["diff"][k] = {
            "mean": float(d.mean()),
            "ci": _ci(boot),
            "boot_se": sd,
            "z": z,
            "p_value": float(2.0 * stats.norm.sf(abs(z))) if sd > 0 else float("nan"),
        }
    return out


# ---------------------------------------------------------------------------
# Real-data analysis
# ---------------------------------------------------------------------------


def analyse(processed: Path) -> dict:
    train_t = [_load(processed, d)[0] for d in TRAIN_DAYS]
    vals = []
    for t in train_t:
        sp = spread_ticks(t)
        vals.append(imbalance(t)[(sp >= 1) & (sp <= N_SPREAD)])
    edges = bucket_edges(np.concatenate(vals))
    trs = [transitions(t, edges) for t in train_t]
    mp = estimate(
        np.concatenate([r.x for r in trs]),
        np.concatenate([r.x_next for r in trs]),
        np.concatenate([r.dm for r in trs]),
        N_IMB,
        N_SPREAD,
    )
    # Mean imbalance of each bucket on the training rows (for the figure).
    allv = np.concatenate(vals)
    b = buckets(allv, edges)
    centres = [float(allv[b == j].mean()) for j in range(N_IMB)]
    n_state = sum(r.n_rows_in_state for r in trs)
    n_drop = sum(r.n_dropped_large_move for r in trs)
    result: dict = {
        "method": "Stoikov micro-price (notebook sstoikov/microprice), own code",
        "train_days": TRAIN_DAYS,
        "test_days": TEST_DAYS,
        "n_imb": N_IMB,
        "n_spread": N_SPREAD,
        "terms": TERMS,
        "edges": edges.tolist(),
        "bucket_mean_imbalance": centres,
        "transitions_from_state_space": n_state,
        "dropped_large_move": n_drop,
        "dropped_share": n_drop / n_state,
        "transitions_used": int(sum(len(r.x) for r in trs)),
        "g1": mp.g1.tolist(),
        "g_star": mp.g_star.tolist(),
        "horizons": {},
    }
    test_t = [_load(processed, d)[0] for d in TEST_DAYS]
    pvals, keys = [], []
    for h in HORIZONS:
        tr = pd.concat(
            [horizon_table(t, h, mp, edges) for t in train_t], ignore_index=True
        )
        te = pd.concat(
            [horizon_table(t, h, mp, edges) for t in test_t], ignore_index=True
        )
        res = compare(tr, te)
        # Exploratory, chosen after the specified comparison was seen: the
        # same comparison on the intervals that start inside the state space
        # (spread of 1 or 2 ticks), where the weighted mid's adjustment is
        # bounded. Not part of the Holm family.
        res["post_hoc_spread_at_most_2_ticks"] = compare(
            tr[~tr["outside"]], te[~te["outside"]]
        )
        result["horizons"][str(h)] = res
        for k in ("mid", "weighted_mid", "ofi"):
            pvals.append(res["diff"][k]["p_value"])
            keys.append((str(h), k))
    rej = holm(pvals)
    for (h, k), r in zip(keys, rej):
        result["horizons"][h]["diff"][k]["holm_reject"] = bool(r)
    return result


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--processed", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    res = analyse(args.processed)
    args.out.write_text(
        json.dumps(res, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
