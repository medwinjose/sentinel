"""Volatility of the Deribit BTC-PERPETUAL mid-price under microstructure
noise: realised variance at several sampling intervals (signature plot), the
two-scales estimator, a realised kernel, pre-averaging and the noise variance.

Each 30-minute clock block is intersected with each segment of the rebuilt
book (the book is trusted only inside a segment); every estimator is computed
on the same pieces and pooled as a rate per valid second, in ticks² per second
(one tick is 0.5 USD). Observations are the mid at each change (mid-quote-change
sampling); calendar returns use the previous-tick mid on a one-second grid.
All estimates include jumps (quadratic variation). Intervals are by block
bootstrap with the 30-minute block as the unit.

Estimators, as defined in the sources:
- two-scales realised variance with the small-sample adjustment (Zhang,
  Mykland and Aït-Sahalia, 2005);
- pre-averaging with g(x) = min(x, 1 − x) and its finite-sample form
  (Hautsch and Podolskij, 2010, section 2.3);
- a flat-top realised kernel with the Tukey-Hanning₂ kernel and the bandwidth
  rule H = 5.74 ζ √n, as implemented in Hautsch and Podolskij (2010, appendix)
  after Barndorff-Nielsen, Hansen, Lunde and Shephard.

    python -m sentinel_analysis.empirical.volatility \
        --processed data/processed/tardis/deribit --out volatility.json
    python -m sentinel_analysis.empirical.volatility --recovery recovery.json
"""

from __future__ import annotations

import argparse
import json
import math
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd

from .microstructure import (
    BLOCK_SECONDS,
    BOOTSTRAP_RESAMPLES,
    TEST_DAYS,
    TICK,
    TRAIN_DAYS,
    US,
    Touch,
    _ci,
    _load,
    _resample_weights,
    segment_bounds,
)

DAYS = TRAIN_DAYS + TEST_DAYS
SIGNATURE_DELTAS = (1, 2, 5, 10, 15, 30, 60, 120, 300, 600)
IV_PROXY_DELTA = 300
MIN_PIECE_S = 300
MIN_CHANGES = 20
RK_C = 5.74
RK_SAMPLE_S = 120
THETA = 0.6
THETA_SENSITIVITY = (0.4, 0.8)
RK_H_SENSITIVITY = (2, 4)
WIDE_SPREAD_TICKS = 10.0
SEED = 62
SECONDS_PER_YEAR = 86_400 * 365


# ---------------------------------------------------------------------------
# Estimators (inputs: observed prices in tick time, or a one-second grid)
# ---------------------------------------------------------------------------


def autocov(r: np.ndarray, h: int) -> float:
    """h-th realised autocovariance Σ_j r_j r_{j−h}."""
    h = abs(h)
    if h >= len(r):
        return 0.0
    return float(np.dot(r[h:], r[: len(r) - h]))


def th2(x: np.ndarray | float) -> np.ndarray | float:
    """Tukey-Hanning₂ kernel, k(x) = sin²(π/2 · (1 − x)²) on [0, 1]."""
    return np.sin(np.pi / 2.0 * (1.0 - np.asarray(x)) ** 2) ** 2


def realised_kernel(r: np.ndarray, h_band: int) -> float:
    """Flat-top kernel γ0 + Σ_{h=1}^{H} k((h − 1)/H)(γh + γ−h)."""
    out = autocov(r, 0)
    for h in range(1, h_band + 1):
        out += float(th2((h - 1) / h_band)) * 2.0 * autocov(r, h)
    return out


def subsampled_noise(y: np.ndarray, q: int) -> float:
    """α̂² = mean over q offsets of RV_(i)/(2ñ_(i)), every q-th observation,
    ñ the number of non-zero returns (offsets without one are skipped)."""
    vals = []
    for i in range(q):
        r = np.diff(y[i::q])
        nz = int(np.count_nonzero(r))
        if nz:
            vals.append(float(np.dot(r, r)) / (2.0 * nz))
    return float(np.mean(vals)) if vals else 0.0


def rk_bandwidth(y: np.ndarray, seconds: float, iv_proxy: float) -> int:
    """H = ⌈5.74 ζ √n⌉, ζ² = α²/IV (σ constant within the piece), α² from
    observations about two minutes apart; 1 ≤ H ≤ n/2."""
    n = len(y) - 1
    q = max(1, round(n * RK_SAMPLE_S / seconds))
    alpha2 = subsampled_noise(y, q)
    if iv_proxy <= 0 or alpha2 <= 0:
        return 1
    zeta = math.sqrt(alpha2 / iv_proxy)
    return int(min(max(1, math.ceil(RK_C * zeta * math.sqrt(n))), max(1, n // 2)))


def tsrv(y: np.ndarray, k: int) -> float:
    """Two-scales realised variance with the small-sample adjustment:
    (1 − n̄/n)^−1 ([Y,Y]^(avg) − (n̄/n)[Y,Y]^(all)), n̄ = (n − K + 1)/K."""
    n = len(y) - 1
    if k < 2 or k > n:
        raise ValueError("TSRV needs 2 ≤ K ≤ n")
    all_ = float(np.sum(np.diff(y) ** 2))
    avg = float(np.sum((y[k:] - y[:-k]) ** 2)) / k
    nbar = (n - k + 1) / k
    return (avg - nbar / n * all_) / (1.0 - nbar / n)


def tsrv_k(y: np.ndarray, iv_proxy: float) -> int:
    """K = ⌈c* n^(2/3)⌉ with c* = (IV²/(12 (Eε²)²))^(−1/3), Eε² = RV/(2n)
    (σ constant within the piece), 2 ≤ K ≤ n/2."""
    n = len(y) - 1
    eps2 = float(np.sum(np.diff(y) ** 2)) / (2.0 * n)
    if iv_proxy <= 0 or eps2 <= 0:
        return 2
    c = (iv_proxy**2 / (12.0 * eps2**2)) ** (-1.0 / 3.0)
    return int(min(max(2, math.ceil(c * n ** (2.0 / 3.0))), max(2, n // 2)))


def g_weight(x: np.ndarray) -> np.ndarray:
    return np.minimum(x, 1.0 - x)


def psi_constants(kn: int) -> tuple[float, float]:
    """ψ1^kn = kn Σ_{j=1}^{kn} (g(j/kn) − g((j − 1)/kn))²,
    ψ2^kn = (1/kn) Σ_{j=1}^{kn−1} g(j/kn)²."""
    j = np.arange(0, kn + 1) / kn
    g = g_weight(j)
    psi1 = kn * float(np.sum(np.diff(g) ** 2))
    psi2 = float(np.sum(g[1:-1] ** 2)) / kn
    return psi1, psi2


def preaveraged(r: np.ndarray, theta: float) -> float:
    """Finite-sample pre-averaging estimator C_a (Δn = 1/n, kn = ⌈θ√n⌉, the
    θ in the formula is kn/√n so that kn √Δn = θ holds exactly). The window
    is at least 3: the factor ψ1/(2θ²ψ2 n) equals ψ1/(2 kn² ψ2), which is 1
    at kn = 2 and makes the estimator undefined."""
    n = len(r)
    kn = max(3, math.ceil(theta * math.sqrt(n)))
    if n < kn + 1:
        raise ValueError("too few returns for the pre-averaging window")
    th = kn / math.sqrt(n)
    psi1, psi2 = psi_constants(kn)
    w = g_weight(np.arange(1, kn) / kn)
    # Z̄_i = Σ_{j=1}^{kn−1} g(j/kn) r_{i+j}, i = 0 … n − kn + 1.
    zbar = np.convolve(r, w[::-1], mode="valid")
    v = float(np.dot(zbar, zbar))
    rv = float(np.dot(r, r))
    corr = psi1 / (2.0 * th**2 * psi2 * n)
    first = n / ((n - kn + 2) * math.sqrt(n) * th * psi2) * v
    return (first - corr * rv) / (1.0 - corr)


def calendar_rv(grid: np.ndarray, delta: int) -> tuple[float, int]:
    """Σ of squared overlapping returns over delta seconds on a one-second
    grid, and their number."""
    if len(grid) <= delta:
        return 0.0, 0
    d = grid[delta:] - grid[:-delta]
    return float(np.dot(d, d)), len(d)


def estimate_piece(y: np.ndarray, grid: np.ndarray, seconds: float) -> dict:
    """Every estimator on one piece: y the observed prices in tick time (the
    first is the price at the piece's start), grid the previous-tick price at
    each whole second from the start."""
    r = np.diff(y)
    out: dict = {"seconds": seconds, "n": len(r)}
    for d in SIGNATURE_DELTAS:
        s, c = calendar_rv(grid, d)
        out[f"rv_{d}_sum"] = s
        out[f"rv_{d}_count"] = c
    s, c = calendar_rv(grid, IV_PROXY_DELTA)
    iv_proxy = s / (IV_PROXY_DELTA * c) * seconds if c else 0.0
    out["rv_tick"] = float(np.dot(r, r))
    h = rk_bandwidth(y, seconds, iv_proxy)
    out["rk_h"] = h
    out["rk"] = realised_kernel(r, h)
    for m in RK_H_SENSITIVITY:
        out[f"rk_h{m}"] = realised_kernel(r, min(h * m, max(1, len(r) // 2)))
    k = tsrv_k(y, iv_proxy)
    out["tsrv_k"] = k
    out["tsrv"] = tsrv(y, k)
    out["pa"] = preaveraged(r, THETA)
    for th in THETA_SENSITIVITY:
        out[f"pa_{th}"] = preaveraged(r, th)
    out["lag1_sum"] = autocov(r, 1)
    out["lag1_n"] = max(0, len(r) - 1)
    out["sq_sum"] = float(np.dot(r, r))
    return out


# ---------------------------------------------------------------------------
# Pieces of the rebuilt book
# ---------------------------------------------------------------------------


@dataclass
class Piece:
    start_us: int
    end_us: int
    y: np.ndarray
    grid: np.ndarray
    median_spread: float

    @property
    def seconds(self) -> float:
        return (self.end_us - self.start_us) / US

    @property
    def block(self) -> int:
        return self.start_us // (BLOCK_SECONDS * US)


def pieces(t: Touch, block_s: int = BLOCK_SECONDS) -> tuple[list[Piece], float, float]:
    """The pieces of one day (block ∩ segment), and the valid seconds kept
    and dropped (shorter than MIN_PIECE_S or fewer than MIN_CHANGES changes)."""
    b_us = block_s * US
    mid = t.mid
    out: list[Piece] = []
    kept = dropped = 0.0
    for first, last in segment_bounds(t).itertuples(index=False):
        for b in range(first // b_us, last // b_us + 1):
            s, e = max(b * b_us, first), min((b + 1) * b_us, last)
            if e <= s:
                continue
            sec = (e - s) / US
            i0 = int(np.searchsorted(t.ts, s, side="right")) - 1
            i1 = int(np.searchsorted(t.ts, e, side="right")) - 1
            m = mid[i0 : i1 + 1]
            y = m[np.r_[True, np.diff(m) != 0]]
            if sec < MIN_PIECE_S or len(y) - 1 < MIN_CHANGES:
                dropped += sec
                continue
            times = s + np.arange(0, int(sec) + 1, dtype=np.int64) * US
            idx = np.searchsorted(t.ts, times, side="right") - 1
            spread = t.ap[idx] - t.bp[idx]
            out.append(Piece(s, e, y, mid[idx], float(np.median(spread))))
            kept += sec
    return out, kept, dropped


# ---------------------------------------------------------------------------
# Simulation with known integrated variance
# ---------------------------------------------------------------------------

CASES = {
    "A": {"sigma2": (80.0, 80.0), "rate": 0.5, "noise": "none", "rounding": False},
    "B": {"sigma2": (80.0, 80.0), "rate": 2.0, "noise": "iid", "rounding": True},
    "C": {"sigma2": (80.0, 80.0), "rate": 2.0, "noise": "stale", "rounding": True},
    "D": {"sigma2": (20.0, 200.0), "rate": 2.0, "noise": "iid", "rounding": True},
}
NOISE_VAR = 4.0
STALE_SPEED = 0.3
SIM_SECONDS = 1800


def simulate_piece(
    rng: np.random.Generator, case: dict, seconds: int = SIM_SECONDS
) -> dict:
    """One piece: X a Brownian motion with σ²(t) linear from σ²_0 to σ²_1
    (ticks²/s), observed at Poisson times (plus t = 0) as Y = X + noise,
    optionally rounded to half ticks; only changes of Y are kept, as on the
    data. Returns y, the one-second previous-tick grid, the integrated
    variance and the variance of Y − X at the observations."""
    s0, s1 = case["sigma2"]
    n_obs = rng.poisson(case["rate"] * seconds)
    t_obs = np.sort(rng.uniform(0.0, seconds, n_obs))
    t_obs = np.concatenate([[0.0], t_obs])
    t_grid = np.arange(0, seconds + 1, dtype=float)
    times = np.union1d(t_obs, t_grid)
    a, b = times[:-1], times[1:]
    var = s0 * (b - a) + (s1 - s0) * (b**2 - a**2) / (2.0 * seconds)
    x = np.concatenate([[0.0], np.cumsum(rng.normal(0.0, np.sqrt(var)))])
    x_obs = x[np.searchsorted(times, t_obs)]
    if case["noise"] == "iid":
        y_obs = x_obs + rng.normal(0.0, math.sqrt(NOISE_VAR), len(x_obs))
    elif case["noise"] == "stale":
        y_obs = np.empty(len(x_obs))
        y_obs[0] = x_obs[0]
        for i in range(1, len(x_obs)):
            y_obs[i] = y_obs[i - 1] + STALE_SPEED * (x_obs[i] - y_obs[i - 1])
    else:
        y_obs = x_obs.copy()
    if case["rounding"]:
        y_obs = np.round(y_obs * 2.0) / 2.0
    keep = np.r_[True, np.diff(y_obs) != 0]
    grid = y_obs[np.searchsorted(t_obs, t_grid, side="right") - 1]
    return {
        "y": y_obs[keep],
        "grid": grid,
        "iv": (s0 + s1) / 2.0 * seconds,
        "noise_var": float(np.var(y_obs - x_obs)),
    }


RECOVERY_KEYS = ("rk", "tsrv", "pa", "rv_tick", "rv_1")
RECOVERY_PIECES = 1600
RECOVERY_FIRST_SEED = 1000


def recovery(case: str, seeds: range, seconds: int = SIM_SECONDS) -> pd.DataFrame:
    """Relative errors (estimate/IV − 1) of each estimator, one row per
    piece, plus ω̂²_ac, the true noise variance and ρ̂1."""
    rows = []
    for seed in seeds:
        sim = simulate_piece(np.random.default_rng(seed), CASES[case], seconds)
        est = estimate_piece(sim["y"], sim["grid"], float(seconds))
        iv = sim["iv"]
        rv1 = est["rv_1_sum"] / est["rv_1_count"] * seconds
        r = np.diff(sim["y"])
        rows.append(
            {
                "seed": seed,
                "rk": est["rk"] / iv - 1.0,
                "tsrv": est["tsrv"] / iv - 1.0,
                "pa": est["pa"] / iv - 1.0,
                "rv_tick": est["rv_tick"] / iv - 1.0,
                "rv_1": rv1 / iv - 1.0,
                "omega2_ac": -est["lag1_sum"] / est["lag1_n"],
                "noise_var": sim["noise_var"],
                "rho1": est["lag1_sum"] / est["sq_sum"] * len(r) / max(1, len(r) - 1),
            }
        )
    return pd.DataFrame(rows)


# ---------------------------------------------------------------------------
# Real-data analysis
# ---------------------------------------------------------------------------

RATE_KEYS = (
    ("rk", "tsrv", "pa", "rv_tick")
    + tuple(f"rk_h{m}" for m in RK_H_SENSITIVITY)
    + tuple(f"pa_{th}" for th in THETA_SENSITIVITY)
)


def piece_table(processed: Path, days=DAYS) -> tuple[pd.DataFrame, dict]:
    rows, cover = [], {}
    for day in days:
        touch, _ = _load(processed, day)
        ps, kept, dropped = pieces(touch)
        cover[day] = {"pieces": len(ps), "kept_s": kept, "dropped_s": dropped}
        for p in ps:
            est = estimate_piece(p.y, p.grid, p.seconds)
            rows.append(
                {
                    "day": day,
                    "block": p.block,
                    "hour": int((p.start_us // US) % 86400 // 3600),
                    "median_spread": p.median_spread,
                    "mean_mid_usd": float(np.mean(p.grid)) * TICK,
                    **est,
                }
            )
    return pd.DataFrame(rows), cover


def _block_frame(df: pd.DataFrame) -> pd.DataFrame:
    cols = ["seconds", "n", "lag1_sum", "lag1_n", "sq_sum", *RATE_KEYS]
    cols += [f"rv_{d}_sum" for d in SIGNATURE_DELTAS]
    cols += [f"rv_{d}_count" for d in SIGNATURE_DELTAS]
    return df.groupby("block")[cols].sum()


def pooled(s: dict) -> dict:
    """Pooled rates (ticks²/s) and noise statistics from summed block columns
    (scalars for the estimate, arrays for bootstrap resamples)."""
    out = {k: s[k] / s["seconds"] for k in RATE_KEYS}
    for d in SIGNATURE_DELTAS:
        out[f"rv_{d}"] = s[f"rv_{d}_sum"] / (d * s[f"rv_{d}_count"])
    out["omega2_ac"] = -s["lag1_sum"] / s["lag1_n"]
    out["omega2_rv"] = s["sq_sum"] / (2.0 * s["n"])
    out["rho1"] = (s["lag1_sum"] / s["lag1_n"]) / (s["sq_sum"] / s["n"])
    out["sig_ratio_1_300"] = out["rv_1"] / out["rv_300"]
    return out


def bootstrap(b: pd.DataFrame, seed: int = SEED, n: int = BOOTSTRAP_RESAMPLES) -> dict:
    """Point estimates and percentile intervals, resampling blocks."""
    cols = {c: b[c].to_numpy(dtype=float) for c in b.columns}
    point = pooled({c: v.sum() for c, v in cols.items()})
    w = _resample_weights(len(b), np.random.default_rng(seed), n)
    boot = pooled({c: w @ v for c, v in cols.items()})
    return {
        k: {"value": float(v), "ci": _ci(np.asarray(boot[k], dtype=float))}
        for k, v in point.items()
    }


def annualised(rate: float, mid_usd: float) -> float:
    """Annualised volatility of the mid as a fraction of its level."""
    return math.sqrt(rate * SECONDS_PER_YEAR) * TICK / mid_usd


def analyse(processed: Path) -> dict:
    df, cover = piece_table(processed)
    all_b = _block_frame(df)
    res: dict = {
        "days": DAYS,
        "settings": {
            "block_seconds": BLOCK_SECONDS,
            "min_piece_seconds": MIN_PIECE_S,
            "min_changes": MIN_CHANGES,
            "signature_deltas": list(SIGNATURE_DELTAS),
            "rk_kernel": "Tukey-Hanning2, flat top",
            "rk_c": RK_C,
            "rk_sample_seconds": RK_SAMPLE_S,
            "theta": THETA,
            "bootstrap_resamples": BOOTSTRAP_RESAMPLES,
            "seed": SEED,
        },
        "coverage": cover,
        "pieces": len(df),
        "piece_seconds": float(df["seconds"].sum()),
        "changes": int(df["n"].sum()),
        "rk_bandwidth": {
            "median": float(df["rk_h"].median()),
            "max": int(df["rk_h"].max()),
        },
        "tsrv_k": {
            "median": float(df["tsrv_k"].median()),
            "max": int(df["tsrv_k"].max()),
        },
        "pooled": bootstrap(all_b),
    }
    mean_mid = float(np.average(df["mean_mid_usd"], weights=df["seconds"]))
    rk = res["pooled"]["rk"]
    res["mean_mid_usd"] = mean_mid
    res["rk_annualised"] = {
        "value": annualised(rk["value"], mean_mid),
        "ci": [annualised(x, mean_mid) for x in rk["ci"]],
    }
    res["simulator_sigma2_over_rk"] = 1.0 / rk["value"]
    robust = [res["pooled"][k]["value"] for k in ("rk", "tsrv", "pa")]
    res["robust_spread"] = (max(robust) - min(robust)) / rk["value"]
    wide = df["median_spread"] > WIDE_SPREAD_TICKS
    res["sensitivity_without_wide_spread"] = {
        "pieces_removed": int(wide.sum()),
        "seconds_removed": float(df.loc[wide, "seconds"].sum()),
        "pooled": {
            k: v
            for k, v in bootstrap(_block_frame(df[~wide])).items()
            if k in ("rk", "tsrv", "pa", "rv_1", "rv_300", "rho1", "omega2_ac")
        },
    }
    by_day = {}
    for day, g in df.groupby("day"):
        b = bootstrap(_block_frame(g))
        mid = float(np.average(g["mean_mid_usd"], weights=g["seconds"]))
        by_day[day] = {
            "seconds": float(g["seconds"].sum()),
            "mean_mid_usd": mid,
            "rk_annualised": annualised(b["rk"]["value"], mid),
            **{
                k: b[k]
                for k in ("rk", "tsrv", "pa", "rv_1", "rv_300", "rho1", "omega2_ac")
            },
        }
    res["by_day"] = by_day
    # Hourly profile: rate per day and hour, then mean over days with a
    # bootstrap over days (descriptive).
    rng = np.random.default_rng(SEED)
    hourly = []
    for hour, g in df.groupby("hour"):
        per_day = g.groupby("day")[
            ["rk", "rv_300_sum", "rv_300_count", "seconds"]
        ].sum()
        rk_rate = (per_day["rk"] / per_day["seconds"]).to_numpy()
        rv_rate = (per_day["rv_300_sum"] / (300 * per_day["rv_300_count"])).to_numpy()
        row = {"hour": int(hour), "days": len(per_day)}
        for name, vals in (("rk", rk_rate), ("rv_300", rv_rate)):
            boots = [
                rng.choice(vals, size=len(vals)).mean()
                for _ in range(BOOTSTRAP_RESAMPLES)
            ]
            row[name] = float(vals.mean())
            row[name + "_ci"] = _ci(np.array(boots))
        hourly.append(row)
    res["hourly"] = hourly
    return res


def recovery_summary(
    pieces_per_case: int = RECOVERY_PIECES, first_seed: int = RECOVERY_FIRST_SEED
) -> dict:
    """Mean relative error and its standard error of each estimator in each
    simulated case, plus the noise statistics."""
    seeds = range(first_seed, first_seed + pieces_per_case)
    out: dict = {
        "pieces_per_case": pieces_per_case,
        "first_seed": first_seed,
        "seconds": SIM_SECONDS,
        "cases": {},
    }
    for name, case in CASES.items():
        df = recovery(name, seeds)
        row: dict = {"setting": case}
        for k in RECOVERY_KEYS:
            row[k] = {
                "mean_relative_error": float(df[k].mean()),
                "se": float(df[k].std(ddof=1) / math.sqrt(len(df))),
            }
        row["omega2_ac_mean"] = float(df["omega2_ac"].mean())
        row["noise_var_mean"] = float(df["noise_var"].mean())
        row["rho1_mean"] = float(df["rho1"].mean())
        out["cases"][name] = row
    return out


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--processed", type=Path)
    ap.add_argument("--out", type=Path)
    ap.add_argument(
        "--recovery",
        type=Path,
        help="write the recovery check on simulated prices to this file",
    )
    args = ap.parse_args(argv)
    if args.recovery is None and (args.processed is None or args.out is None):
        ap.error("give --processed and --out, or --recovery")
    if args.processed is not None and args.out is not None:
        res = analyse(args.processed)
        args.out.write_text(
            json.dumps(res, indent=1, sort_keys=True) + "\n", encoding="utf-8"
        )
    if args.recovery is not None:
        args.recovery.write_text(
            json.dumps(recovery_summary(), indent=1, sort_keys=True) + "\n",
            encoding="utf-8",
        )


if __name__ == "__main__":
    main()
