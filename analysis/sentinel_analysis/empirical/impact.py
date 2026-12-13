"""Trade impact and its decay on Deribit BTC-PERPETUAL aggressive orders.

In event time (one step per aggressive order, within a book segment): the
autocorrelation of order signs C(l), the response of the mid R(l), the
response by order size, and a propagator (transient impact) model of mid
changes fitted by least squares on log-binned sums of past signs, compared
out of sample with a model in which every order moves the mid permanently.

Definitions follow Bouchaud, Gefen, Potters and Wyart (2004), Lillo and
Farmer (2004) and Taranto, Bormetti, Bouchaud, Lillo and Toth (2016); see
docs/empirical-microstructure.md. Only derived statistics are written.

    python -m sentinel_analysis.empirical.impact \
        --processed data/processed/tardis/deribit --out docs/evidence/impact.json
    python -m sentinel_analysis.empirical.impact --recovery \
        --out docs/evidence/impact-recovery.json
"""

from __future__ import annotations

import argparse
import json
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd
from scipy.signal import fftconvolve

from sentinel_analysis.empirical.microstructure import (
    BLOCK_SECONDS,
    BOOTSTRAP_RESAMPLES,
    TEST_DAYS,
    TICK,
    TRAIN_DAYS,
    US,
    holm,
)

SEED = 41
LAGS = [1, 2, 3, 5, 7, 10, 15, 20, 30, 50, 70, 100, 150, 200, 300, 500, 700, 1000]
FIT_RANGE = (10, 1000)
# Bins of past lags k (inclusive): the propagator's increment Gcal(k) is
# constant within each; bin 0 is the order's own sign (G(1)).
BINS = [
    (0, 0),
    (1, 1),
    (2, 2),
    (3, 4),
    (5, 7),
    (8, 11),
    (12, 19),
    (20, 31),
    (32, 49),
    (50, 79),
    (80, 127),
    (128, 199),
    (200, 319),
    (320, 511),
    (512, 999),
]
HORIZONS = [1, 10, 100]
SIZE_GROUPS = 5


# ---------------------------------------------------------------------------
# Event sequences
# ---------------------------------------------------------------------------


@dataclass
class Events:
    """Aggressive orders in event time. Runs of equal `run` are one book
    segment: lags never cross a run boundary."""

    sign: np.ndarray  # +1 buy, -1 sell
    mid: np.ndarray  # mid before the order, ticks
    size: np.ndarray
    run: np.ndarray  # run id, non-decreasing
    piece: np.ndarray  # bootstrap block id

    def __len__(self) -> int:
        return len(self.sign)


def events_from_frame(df: pd.DataFrame, run_offset: int = 0) -> Events:
    """One day's event table. A stale touch ends the run (the event is
    dropped), so lags never pass through a resynchronisation."""
    stale = df["touch_stale"].to_numpy(dtype=bool)
    seg = df["segment"].to_numpy(dtype=np.int64)
    ok = ~stale & (seg >= 0)
    ok &= np.isfinite(df["pre_bid_px"].to_numpy()) & np.isfinite(
        df["pre_ask_px"].to_numpy()
    )
    # A new run starts at each segment change or after a dropped event.
    brk = np.ones(len(df), dtype=bool)
    brk[1:] = (seg[1:] != seg[:-1]) | ~ok[:-1]
    run = np.cumsum(brk) + run_offset
    side = df["side"].to_numpy()
    sign = np.where(side == "buy", 1, -1).astype(np.int8)
    mid = (df["pre_bid_px"].to_numpy() + df["pre_ask_px"].to_numpy()) / (2 * TICK)
    piece = df["local_ts_us"].to_numpy(dtype=np.int64) // (BLOCK_SECONDS * US)
    return Events(
        sign=sign[ok],
        mid=mid[ok],
        size=df["size"].to_numpy(dtype=np.float64)[ok],
        run=run[ok],
        piece=piece[ok],
    )


def concat(parts: list[Events]) -> Events:
    return Events(
        *(
            np.concatenate([getattr(p, f) for p in parts])
            for f in Events.__annotations__
        )
    )


def load(processed: Path, days: list[str]) -> Events:
    parts, offset = [], 0
    for day in days:
        df = pd.read_parquet(processed / f"trade_events_{day}.parquet")
        e = events_from_frame(df, offset)
        if len(e):
            offset = int(e.run.max()) + 1
        parts.append(e)
    return concat(parts)


def lag_pairs(ev: Events, lag: int) -> np.ndarray:
    """Indices n with n + lag in the same run."""
    n = np.arange(len(ev) - lag)
    return n[ev.run[n] == ev.run[n + lag]]


def _piece_index(ev: Events) -> tuple[np.ndarray, np.ndarray]:
    keys, idx = np.unique(ev.piece, return_inverse=True)
    return keys, idx


def _bincount(idx: np.ndarray, w: np.ndarray, n: int) -> np.ndarray:
    return np.bincount(idx, weights=w, minlength=n)


def resample_weights(n_pieces: int, n: int, seed: int) -> np.ndarray:
    """(n, n_pieces) multiplicities of each piece in n bootstrap resamples."""
    rng = np.random.default_rng(seed)
    idx = rng.integers(0, n_pieces, size=(n, n_pieces))
    w = np.zeros((n, n_pieces))
    np.add.at(w, (np.repeat(np.arange(n), n_pieces), idx.ravel()), 1.0)
    return w


def _ci(x: np.ndarray) -> list[float]:
    lo, hi = np.nanpercentile(x, [2.5, 97.5])
    return [float(lo), float(hi)]


# ---------------------------------------------------------------------------
# Sign autocorrelation and response, with per-piece sums for the bootstrap
# ---------------------------------------------------------------------------


@dataclass
class LagSums:
    """Per-piece sums: events and signs (for the mean), and per lag the
    number of pairs, the sum of sign products and of signed mid changes."""

    n: np.ndarray  # (P,)
    s: np.ndarray  # (P,)
    pairs: np.ndarray  # (L, P)
    ss: np.ndarray  # (L, P)
    dm: np.ndarray  # (L, P)


def lag_sums(ev: Events, lags=LAGS) -> LagSums:
    _, idx = _piece_index(ev)
    p = int(idx.max()) + 1 if len(idx) else 0
    sign = ev.sign.astype(np.float64)
    pairs, ss, dm = [], [], []
    for lag in lags:
        n = lag_pairs(ev, lag)
        pairs.append(_bincount(idx[n], np.ones(len(n)), p))
        ss.append(_bincount(idx[n], sign[n] * sign[n + lag], p))
        dm.append(_bincount(idx[n], (ev.mid[n + lag] - ev.mid[n]) * sign[n], p))
    return LagSums(
        n=_bincount(idx, np.ones(len(ev)), p),
        s=_bincount(idx, sign, p),
        pairs=np.array(pairs),
        ss=np.array(ss),
        dm=np.array(dm),
    )


def corr_response(ls: LagSums, w: np.ndarray | None = None):
    """C(l) and R(l) for piece weights w ((B, P) or None for the sample).
    Returns arrays (B, L) or (L,)."""
    if w is None:
        mean = ls.s.sum() / ls.n.sum()
        npairs = ls.pairs.sum(axis=1)
        c = ls.ss.sum(axis=1) / npairs - mean**2
        r = ls.dm.sum(axis=1) / npairs
        return c, r
    mean = (w @ ls.s) / (w @ ls.n)
    npairs = w @ ls.pairs.T
    c = (w @ ls.ss.T) / npairs - mean[:, None] ** 2
    r = (w @ ls.dm.T) / npairs
    return c, r


def power_exponent(lags, values, lo=FIT_RANGE[0], hi=FIT_RANGE[1]) -> tuple[float, int]:
    """Exponent g of values ~ lag^-g by OLS of log values on log lag over
    [lo, hi], using positive values only; returns (g, points used)."""
    lags = np.asarray(lags, dtype=np.float64)
    values = np.asarray(values, dtype=np.float64)
    m = (lags >= lo) & (lags <= hi) & (values > 0) & np.isfinite(values)
    if m.sum() < 3:
        return float("nan"), int(m.sum())
    x, y = np.log(lags[m]), np.log(values[m])
    slope = ((x - x.mean()) * (y - y.mean())).sum() / ((x - x.mean()) ** 2).sum()
    return float(-slope), int(m.sum())


# ---------------------------------------------------------------------------
# Propagator model
# ---------------------------------------------------------------------------


def binned_signs(ev: Events, bins=BINS) -> np.ndarray:
    """(N, len(bins)) sums of the signs k orders back, k in each bin, within
    the run (signs before the run count as 0)."""
    n = len(ev)
    sign = ev.sign.astype(np.float64)
    # Index of the first event of each event's run.
    start = np.zeros(n, dtype=np.int64)
    if n:
        new = np.ones(n, dtype=bool)
        new[1:] = ev.run[1:] != ev.run[:-1]
        start = np.maximum.accumulate(np.where(new, np.arange(n), 0))
    cs = np.concatenate([[0.0], np.cumsum(sign)])  # cs[i] = sum of sign[:i]
    i = np.arange(n)
    out = np.empty((n, len(bins)))
    for j, (a, b) in enumerate(bins):
        hi = i - a + 1  # exclusive end: index n - a
        lo = np.maximum(i - b, start)
        out[:, j] = np.where(hi > lo, cs[np.maximum(hi, 0)] - cs[lo], 0.0)
    return out


def step_returns(ev: Events) -> tuple[np.ndarray, np.ndarray]:
    """Indices n with n + 1 in the same run, and r_n = m_{n+1} - m_n."""
    n = lag_pairs(ev, 1)
    return n, ev.mid[n + 1] - ev.mid[n]


@dataclass
class NormalSums:
    """Per-piece X'X and X'y of the propagator regression."""

    xx: np.ndarray  # (P, K, K)
    xy: np.ndarray  # (P, K)
    pieces: np.ndarray  # piece keys


def normal_sums(ev: Events, bins=BINS) -> NormalSums:
    keys, idx = _piece_index(ev)
    n, y = step_returns(ev)
    x = binned_signs(ev, bins)[n]
    p = len(keys)
    k = x.shape[1]
    xx = np.zeros((p, k, k))
    xy = np.zeros((p, k))
    pid = idx[n]
    order = np.argsort(pid, kind="stable")
    bounds = np.searchsorted(pid[order], np.arange(p + 1))
    for q in range(p):
        rows = order[bounds[q] : bounds[q + 1]]
        if len(rows):
            xq = x[rows]
            xx[q] = np.einsum("ni,nj->ij", xq, xq)
            xy[q] = np.einsum("ni,n->i", xq, y[rows])
    return NormalSums(xx=xx, xy=xy, pieces=keys)


def solve(ns: NormalSums, w: np.ndarray | None = None) -> np.ndarray:
    """Least-squares coefficients for piece weights w ((B, P)) or the sample."""
    if w is None:
        return np.linalg.solve(ns.xx.sum(axis=0), ns.xy.sum(axis=0))
    a = np.einsum("bp,pij->bij", w, ns.xx)
    b = np.einsum("bp,pi->bi", w, ns.xy)
    return np.linalg.solve(a, b[..., None])[..., 0]


def kernel(coef: np.ndarray, bins=BINS, lags=LAGS) -> np.ndarray:
    """G(l) = G(1) + sum_{k=1}^{l-1} Gcal(k) on the lag grid, from binned
    coefficients (bin 0 is G(1)). coef may be (K,) or (B, K)."""
    coef = np.atleast_2d(coef)
    per_lag = np.zeros((coef.shape[0], max(lags)))  # Gcal(k), k = 0 .. max-1
    for j, (a, b) in enumerate(bins):
        hi = min(b, max(lags) - 1)
        if a <= hi:
            per_lag[:, a : hi + 1] = coef[:, [j]]
    cum = np.cumsum(per_lag, axis=1)  # cum[:, l-1] = G(1) + sum_{k=1}^{l-1}
    g = cum[:, np.array(lags) - 1]
    return g[0] if g.shape[0] == 1 else g


def horizon_sums(ev: Events, coef_tim: np.ndarray, g1: float, horizons=HORIZONS):
    """Per-piece sums for the out-of-sample R^2 of mid changes over h orders:
    SSE of the propagator, SSE of the no-decay model, and the total sum of
    squares about zero. Predictions take the realised signs as input."""
    keys, idx = _piece_index(ev)
    p = len(keys)
    x = binned_signs(ev)
    rhat_tim = x @ coef_tim
    rhat_nd = g1 * ev.sign.astype(np.float64)
    out = {}
    cs_tim = np.concatenate([[0.0], np.cumsum(rhat_tim)])
    cs_nd = np.concatenate([[0.0], np.cumsum(rhat_nd)])
    for h in horizons:
        n = lag_pairs(ev, h)
        y = ev.mid[n + h] - ev.mid[n]
        e_tim = y - (cs_tim[n + h] - cs_tim[n])
        e_nd = y - (cs_nd[n + h] - cs_nd[n])
        out[h] = (
            _bincount(idx[n], e_tim**2, p),
            _bincount(idx[n], e_nd**2, p),
            _bincount(idx[n], y**2, p),
        )
    return out


def rsq_difference(sums, w: np.ndarray | None = None):
    """R^2 of the propagator minus R^2 of the no-decay model (about zero)."""
    sse_t, sse_n, sst = sums
    if w is None:
        return float((sse_n.sum() - sse_t.sum()) / sst.sum())
    return (w @ sse_n - w @ sse_t) / (w @ sst)


@dataclass
class HorizonMoments:
    """Per-piece moments of the h-step regression on the test sample: with
    S the sum of the binned signs over the h steps and y the mid change,
    S'S (P, K, K), S'y (P, K) and y'y (P,). Column 0 of S is the sum of the
    orders' own signs, the no-decay model's regressor, so both models' sums
    of squared errors follow for any coefficients."""

    ss: np.ndarray
    sy: np.ndarray
    yy: np.ndarray


def horizon_moments(ev: Events, horizons=HORIZONS, bins=BINS) -> dict:
    keys, idx = _piece_index(ev)
    p = len(keys)
    x = binned_signs(ev, bins)
    cx = np.vstack([np.zeros((1, x.shape[1])), np.cumsum(x, axis=0)])
    out = {}
    for h in horizons:
        n = lag_pairs(ev, h)
        y = ev.mid[n + h] - ev.mid[n]
        sm = cx[n + h] - cx[n]
        pid = idx[n]
        k = sm.shape[1]
        ss = np.zeros((p, k, k))
        sy = np.zeros((p, k))
        order = np.argsort(pid, kind="stable")
        bounds = np.searchsorted(pid[order], np.arange(p + 1))
        for q in range(p):
            rows = order[bounds[q] : bounds[q + 1]]
            if len(rows):
                ss[q] = np.einsum("ni,nj->ij", sm[rows], sm[rows])
                sy[q] = np.einsum("ni,n->i", sm[rows], y[rows])
        out[h] = HorizonMoments(ss=ss, sy=sy, yy=_bincount(pid, y * y, p))
    return out


def rsq_difference_moments(hm: HorizonMoments, coef, g1, w=None):
    """R^2 (about zero) of the propagator with coefficients coef minus that of
    the no-decay model with G(1) = g1, on test pieces weighted by w. For one
    set of coefficients pass coef (K,), g1 float and w None or (P,); for B
    resamples pass coef (B, K), g1 (B,) and w (B, P)."""
    if w is None:
        w = np.ones(len(hm.yy))
    coef = np.asarray(coef, dtype=np.float64)
    g1 = np.asarray(g1, dtype=np.float64)
    a = np.einsum("...p,pij->...ij", w, hm.ss)
    b = np.einsum("...p,pi->...i", w, hm.sy)
    c = w @ hm.yy
    sse_t = (
        c
        - 2 * np.einsum("...i,...i->...", coef, b)
        + np.einsum("...i,...ij,...j->...", coef, a, coef)
    )
    sse_n = c - 2 * g1 * b[..., 0] + g1 * g1 * a[..., 0, 0]
    return (sse_n - sse_t) / c


def no_decay_from_sums(ns: NormalSums, w=None):
    """G(1) of the no-decay model from the propagator's normal sums (its
    regressor is bin 0), for the sample or for resample weights (B, P)."""
    if w is None:
        return float(ns.xy[:, 0].sum() / ns.xx[:, 0, 0].sum())
    return (w @ ns.xy[:, 0]) / (w @ ns.xx[:, 0, 0])


def decide(pvalues: list[float], differences: list[float]) -> list[tuple[bool, bool]]:
    """Per horizon: (rejected by Holm at 5 %, supported = rejected and the
    propagator better)."""
    return [(bool(r), bool(r and d > 0)) for r, d in zip(holm(pvalues), differences)]


def fit_no_decay(ev: Events) -> float:
    """G(1) of the model r_n = G(1) eps_n + noise, by least squares."""
    n, y = step_returns(ev)
    s = ev.sign[n].astype(np.float64)
    return float((s * y).sum() / (s * s).sum())


def bootstrap_p_two_sided(samples: np.ndarray) -> float:
    """Two-sided bootstrap p-value of zero for a statistic."""
    s = np.asarray(samples, dtype=np.float64)
    s = s[np.isfinite(s)]
    return float(min(1.0, 2 * min((s <= 0).mean(), (s >= 0).mean())))


# ---------------------------------------------------------------------------
# Impact by size
# ---------------------------------------------------------------------------


def size_response(ev: Events, edges: np.ndarray):
    """Per group of order size (edges between groups): mean size and per
    piece sums of R(1) numerator and count."""
    _, idx = _piece_index(ev)
    p = int(idx.max()) + 1
    n = lag_pairs(ev, 1)
    g = np.searchsorted(edges, ev.size[n], side="right")
    dm = (ev.mid[n + 1] - ev.mid[n]) * ev.sign[n]
    k = len(edges) + 1
    num = np.zeros((k, p))
    cnt = np.zeros((k, p))
    vol = np.zeros((k, p))
    for q in range(k):
        m = g == q
        num[q] = _bincount(idx[n][m], dm[m], p)
        cnt[q] = _bincount(idx[n][m], np.ones(m.sum()), p)
        vol[q] = _bincount(idx[n][m], ev.size[n][m], p)
    return num, cnt, vol


def size_exponent(num, cnt, vol, w=None):
    """delta of R(1|V) ~ c V^delta by OLS of log R on log mean size over the
    groups (groups with R <= 0 left out); also R per group and mean sizes."""

    def one(nu, cn, vo):
        r = nu / cn
        v = vo / cn
        m = r > 0
        if m.sum() < 3:
            return float("nan"), r, v
        x, y = np.log(v[m]), np.log(r[m])
        d = ((x - x.mean()) * (y - y.mean())).sum() / ((x - x.mean()) ** 2).sum()
        return float(d), r, v

    if w is None:
        return one(num.sum(axis=1), cnt.sum(axis=1), vol.sum(axis=1))
    return np.array([one(num @ wb, cnt @ wb, vol @ wb)[0] for wb in w])


# ---------------------------------------------------------------------------
# Analysis
# ---------------------------------------------------------------------------


def _round(x, d=6):
    if isinstance(x, dict):
        return {k: _round(v, d) for k, v in x.items()}
    if isinstance(x, (list, tuple, np.ndarray)):
        return [_round(v, d) for v in x]
    if isinstance(x, (bool, np.bool_)):
        return bool(x)
    if isinstance(x, (float, np.floating)):
        return None if not np.isfinite(x) else round(float(x), d)
    if isinstance(x, (np.integer,)):
        return int(x)
    return x


def correlation_block(ev: Events, n_boot: int, seed: int) -> dict:
    ls = lag_sums(ev)
    c, r = corr_response(ls)
    w = resample_weights(len(ls.n), n_boot, seed)
    cb, rb = corr_response(ls, w)
    gamma, used = power_exponent(LAGS, c)
    gb = np.array([power_exponent(LAGS, row)[0] for row in cb])
    return {
        "events": int(ls.n.sum()),
        "pieces": len(ls.n),
        "mean_sign": float(ls.s.sum() / ls.n.sum()),
        "lags": LAGS,
        "C": c,
        "C_ci": [_ci(cb[:, i]) for i in range(len(LAGS))],
        "R_ticks": r,
        "R_ci": [_ci(rb[:, i]) for i in range(len(LAGS))],
        "gamma": gamma,
        "gamma_ci": _ci(gb),
        "gamma_points": used,
    }


def analyse(processed: Path, n_boot: int = BOOTSTRAP_RESAMPLES, log=print) -> dict:
    train = load(processed, TRAIN_DAYS)
    test = load(processed, TEST_DAYS)
    log(f"train {len(train)} events, test {len(test)} events")
    out: dict = {
        "data": "Deribit BTC-PERPETUAL aggressive orders, 12 first-of-month days",
        "train_days": TRAIN_DAYS,
        "test_days": TEST_DAYS,
        "tick_usd": TICK,
        "bootstrap": {"resamples": n_boot, "block_seconds": BLOCK_SECONDS},
        "fit_range": list(FIT_RANGE),
    }
    out["train"] = correlation_block(train, n_boot, SEED)
    out["test"] = correlation_block(test, n_boot, SEED + 1)
    log("correlations done")

    # Persistence of signs on the test days.
    t = out["test"]
    i100 = LAGS.index(100)
    out["sign_persistence"] = {
        "gamma_test": t["gamma"],
        "gamma_test_ci": t["gamma_ci"],
        "C_lag100_test": t["C"][i100],
        "C_lag100_test_ci": t["C_ci"][i100],
        "supported": bool(t["gamma_ci"][1] < 1 and t["C_ci"][i100][0] > 0),
    }

    # Impact by order size, training days.
    edges = np.quantile(train.size, np.linspace(0, 1, SIZE_GROUPS + 1)[1:-1])
    num, cnt, vol = size_response(train, edges)
    delta, r_g, v_g = size_exponent(num, cnt, vol)
    w = resample_weights(num.shape[1], n_boot, SEED + 2)
    db = size_exponent(num, cnt, vol, w)
    lv = np.log(v_g)
    b = float(
        ((lv - lv.mean()) * (r_g - r_g.mean())).sum() / ((lv - lv.mean()) ** 2).sum()
    )
    out["size"] = {
        "group_edges": edges,
        "mean_size": v_g,
        "response_lag1_ticks": r_g,
        "delta": delta,
        "delta_ci": _ci(db),
        "log_fit": {"a": float(r_g.mean() - b * lv.mean()), "b": b},
        "supported": bool(np.nanpercentile(db, 97.5) < 1),
    }
    log("size done")

    # Propagator against the model without decay.
    ns = normal_sums(train)
    coef = solve(ns)
    wtr = resample_weights(len(ns.pieces), n_boot, SEED + 3)
    coef_b = solve(ns, wtr)
    g = kernel(coef)
    gb = kernel(coef_b)
    beta, beta_pts = power_exponent(LAGS, g)
    g1_nd = fit_no_decay(train)
    out["propagator"] = {
        "bins": [list(b_) for b_ in BINS],
        "coef_ticks": coef,
        "coef_ci": [_ci(coef_b[:, j]) for j in range(len(BINS))],
        "G_ticks": g,
        "G_ci": [_ci(gb[:, i]) for i in range(len(LAGS))],
        "beta": beta,
        "beta_points": beta_pts,
        "beta_ci": _ci(np.array([power_exponent(LAGS, row)[0] for row in gb])),
        "two_beta_plus_gamma": 2 * beta + out["train"]["gamma"],
        "no_decay_G1_ticks": g1_nd,
    }
    hs = horizon_sums(test, coef, g1_nd)
    keys = np.unique(test.piece)
    wte = resample_weights(len(keys), n_boot, SEED + 4)
    # Also reported, not a criterion: the interval with the training pieces
    # resampled as well, so that it includes the coefficients' error.
    hm = horizon_moments(test)
    g1_b = no_decay_from_sums(ns, wtr)
    res = {}
    pvals = []
    for h in HORIZONS:
        d = rsq_difference(hs[h])
        db_ = rsq_difference(hs[h], wte)
        sse_t, sse_n, sst = hs[h]
        res[str(h)] = {
            "rsq_propagator": float(1 - sse_t.sum() / sst.sum()),
            "rsq_no_decay": float(1 - sse_n.sum() / sst.sum()),
            "difference": d,
            "difference_ci": _ci(db_),
            "p_two_sided": bootstrap_p_two_sided(db_),
            "difference_ci_train_also_resampled": _ci(
                rsq_difference_moments(hm[h], coef_b, g1_b, wte)
            ),
        }
        pvals.append(res[str(h)]["p_two_sided"])
    for h, (r_, ok) in zip(
        HORIZONS, decide(pvals, [res[str(h)]["difference"] for h in HORIZONS])
    ):
        res[str(h)]["holm_reject"] = r_
        res[str(h)]["supported"] = ok
    out["out_of_sample"] = res

    # Response on the test days predicted from the train kernel and the test
    # signs' correlation: R(l) = sum_{0<n<=l} G(n) C(l-n) + sum_{n>0}
    # [G(n+l) - G(n)] C(n) (Taranto et al. Sec 2.1), on the integer lags.
    out["response_predicted_test"] = predicted_response(coef, test)
    log("propagator done")

    ev_all = test
    dvar = []
    for lag in LAGS:
        n = lag_pairs(ev_all, lag)
        d = ev_all.mid[n + lag] - ev_all.mid[n]
        dvar.append(float(d.var() / lag))
    out["diffusion_test"] = {"lags": LAGS, "variance_per_order_ticks2": dvar}
    return _round(out)


def predicted_response(coef: np.ndarray, ev: Events, max_lag: int = 1000) -> list:
    """R(l) on the LAGS grid from the binned kernel and C of `ev` at every
    lag up to 2 * max_lag."""
    full = list(range(1, 2 * max_lag + 1))
    gfull = kernel(coef, lags=list(range(1, 2 * max_lag + 1)))
    ls = lag_sums(ev, lags=full)
    c, _ = corr_response(ls)
    cz = np.concatenate(
        [[1.0 - (ls.s.sum() / ls.n.sum()) ** 2], c]
    )  # C(0) .. C(2 max_lag)
    gz = np.concatenate([[0.0], gfull])  # G(0) = 0 .. G(2 max_lag)
    out = []
    for lag in LAGS:
        first = sum(gz[n] * cz[lag - n] for n in range(1, lag + 1))
        second = sum((gz[n + lag] - gz[n]) * cz[n] for n in range(1, max_lag + 1))
        out.append(float(first + second))
    return out


# ---------------------------------------------------------------------------
# Simulation (method checks)
# ---------------------------------------------------------------------------


def simulate_signs(
    n: int, rng: np.random.Generator, alpha: float = 1.5, active: int = 10
):
    """Signs from a splitting model: `active` meta-orders at a time, each of
    Pareto(alpha) length and one sign; each step one of them, chosen at
    random, sends an order. The sign autocorrelation decays as l^-(alpha-1)."""
    signs = np.empty(n, dtype=np.int8)
    pick = rng.integers(0, active, size=n)
    for j in range(active):
        at = np.flatnonzero(pick == j)
        # The slot's orders: meta-orders one after another, each of a
        # Pareto length (at least 1) and a random sign.
        lengths = np.floor(rng.random(len(at) + 1) ** (-1.0 / alpha)).astype(np.int64)
        lengths = np.maximum(lengths, 1)
        k = int(np.searchsorted(np.cumsum(lengths), len(at))) + 1
        meta = rng.choice(np.array([-1, 1], dtype=np.int8), size=k)
        signs[at] = np.repeat(meta, lengths[:k])[: len(at)]
    return signs


def true_kernel(max_lag: int, gamma0: float, l0: float, beta: float) -> np.ndarray:
    """G0(l) for l = 0 .. max_lag (G0(0) = 0), Bouchaud et al. Eq 22; beta = 0
    gives G0 = gamma0 for every l >= 1 (no decay)."""
    l_ = np.arange(max_lag + 1, dtype=np.float64)
    g = (
        gamma0 * (l0**beta) / (l0 + l_) ** beta
        if beta > 0
        else np.full(max_lag + 1, gamma0)
    )
    g[0] = 0.0
    return g


def simulate_events(
    n_runs: int,
    run_len: int,
    piece_len: int,
    rng: np.random.Generator,
    beta: float = 0.25,
    gamma0: float = 0.6,
    l0: float = 20.0,
    noise: float = 0.5,
    max_lag: int = 5000,
) -> Events:
    """Events from the propagator model, run by run (history starts empty
    at each run, as in the data): m_n = sum_{k<n} G0(n-k) eps_k + noise."""
    g = true_kernel(max_lag, gamma0, l0, beta)
    dg = np.diff(g)  # dg[k] = G0(k+1) - G0(k): weight of eps_{n-k} in r_n
    parts = []
    for run in range(n_runs):
        eps = simulate_signs(run_len, rng).astype(np.float64)
        r = fftconvolve(eps, dg[: min(max_lag, run_len)])[:run_len]
        r += noise * rng.standard_normal(run_len)
        mid = np.concatenate([[0.0], np.cumsum(r)[:-1]])
        parts.append(
            Events(
                sign=eps.astype(np.int8),
                mid=mid,
                size=np.ones(run_len),
                run=np.full(run_len, run, dtype=np.int64),
                piece=(run * run_len + np.arange(run_len)) // piece_len,
            )
        )
    return concat(parts)


def reference_fit(rng, run_len: int, piece: int, chunks: int = 20, runs: int = 10):
    """Least-squares coefficients and C(l) on a long sample (chunks x runs
    runs of the default process), accumulated chunk by chunk."""
    xx = xy = None
    n = s = 0.0
    pairs = ss = 0.0
    for _ in range(chunks):
        ev = simulate_events(runs, run_len, piece, rng)
        ns = normal_sums(ev)
        a, b = ns.xx.sum(axis=0), ns.xy.sum(axis=0)
        xx = a if xx is None else xx + a
        xy = b if xy is None else xy + b
        ls = lag_sums(ev)
        n += ls.n.sum()
        s += ls.s.sum()
        pairs = pairs + ls.pairs.sum(axis=1)
        ss = ss + ls.ss.sum(axis=1)
    return np.linalg.solve(xx, xy), ss / pairs - (s / n) ** 2


def recovery(replications: int = 100, n_boot: int = 300, log=print) -> dict:
    """The method checks written before the real-data run."""
    rng = np.random.default_rng(SEED)
    run_len, n_runs, piece = 50_000, 6, 1_000
    # Reference: the binned projection of the true kernel and the long-sample
    # gamma, from long samples of the same processes.
    ref_coef, long_c = reference_fit(np.random.default_rng(SEED + 100), run_len, piece)
    ref_g = kernel(ref_coef)
    ref_gamma, _ = power_exponent(LAGS, long_c)
    log(f"reference: gamma {ref_gamma:.4f}, G(1) {ref_g[0]:.4f}")
    coefs, gammas, diffs, diffs0, cover, control = [], [], [], [], [], []
    i1, i100 = 0, LAGS.index(100)
    for rep in range(replications):
        tr = simulate_events(n_runs, run_len, piece, rng)
        te = simulate_events(n_runs, run_len, piece, rng)
        ns = normal_sums(tr)
        coef = solve(ns)
        coefs.append(coef)
        c, _ = corr_response(lag_sums(tr))
        gammas.append(power_exponent(LAGS, c)[0])
        hs = horizon_sums(te, coef, fit_no_decay(tr), horizons=[10])
        diffs.append(rsq_difference(hs[10]))
        w = resample_weights(len(ns.pieces), n_boot, SEED + 1000 + rep)
        gb = kernel(solve(ns, w))
        cover.append(
            [
                _ci(gb[:, i1])[0] <= ref_g[i1] <= _ci(gb[:, i1])[1],
                _ci(gb[:, i100])[0] <= ref_g[i100] <= _ci(gb[:, i100])[1],
            ]
        )
        # No-decay control.
        tr0 = simulate_events(n_runs, run_len, piece, rng, beta=0.0)
        te0 = simulate_events(n_runs, run_len, piece, rng, beta=0.0)
        ns0 = normal_sums(tr0)
        c0 = solve(ns0)
        hs0 = horizon_sums(te0, c0, fit_no_decay(tr0), horizons=[10])
        w0 = resample_weights(len(np.unique(te0.piece)), n_boot, SEED + 5000 + rep)
        ci0 = _ci(rsq_difference(hs0[10], w0))
        diffs0.append(ci0[0] <= 0 <= ci0[1])
        # Trace of the control: the point difference, and the interval with
        # the training pieces resampled as well.
        w0tr = resample_weights(len(ns0.pieces), n_boot, SEED + 7000 + rep)
        ci0b = _ci(
            rsq_difference_moments(
                horizon_moments(te0, horizons=[10])[10],
                solve(ns0, w0tr),
                no_decay_from_sums(ns0, w0tr),
                w0,
            )
        )
        control.append((rsq_difference(hs0[10]), *ci0, *ci0b))
        if rep % 10 == 9:
            log(f"replication {rep + 1}")
    coefs = np.array(coefs)
    mean, sd = coefs.mean(axis=0), coefs.std(axis=0, ddof=1)
    bias_ok = np.abs(mean - ref_coef) < 3 * sd / np.sqrt(replications)
    cover = np.array(cover)
    out = {
        "replications": replications,
        "events_per_sample": n_runs * run_len,
        "true": {"gamma0": 0.6, "l0": 20.0, "beta": 0.25, "noise": 0.5, "alpha": 1.5},
        "reference_coef": ref_coef,
        "mean_coef": mean,
        "sd_coef": sd,
        "unbiased_bins": bias_ok,
        "unbiased_all": bool(bias_ok.all()),
        "reference_gamma": ref_gamma,
        "mean_gamma": float(np.mean(gammas)),
        "gamma_within_0_10": bool(abs(np.mean(gammas) - ref_gamma) < 0.10),
        "rsq_difference_positive_h10": int(np.sum(np.array(diffs) > 0)),
        "no_decay_interval_contains_0": int(np.sum(diffs0)),
        "no_decay_control_trace": control_trace(np.array(control)),
        "coverage_G1": int(cover[:, 0].sum()),
        "coverage_G100": int(cover[:, 1].sum()),
    }
    return _round(out)


def control_trace(c: np.ndarray) -> dict:
    """Columns: point difference, test-only interval, interval with both
    samples resampled. Counts of the intervals above, containing and below 0."""

    def counts(lo, hi):
        return {
            "above_0": int((lo > 0).sum()),
            "contains_0": int(((lo <= 0) & (hi >= 0)).sum()),
            "below_0": int((hi < 0).sum()),
        }

    return {
        "mean_difference": float(c[:, 0].mean()),
        "sd_difference": float(c[:, 0].std(ddof=1)),
        "negative_differences": int((c[:, 0] < 0).sum()),
        "test_only_interval": counts(c[:, 1], c[:, 2]),
        "train_also_resampled_interval": counts(c[:, 3], c[:, 4]),
    }


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument(
        "--processed", type=Path, default=Path("data/processed/tardis/deribit")
    )
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--recovery", action="store_true")
    ap.add_argument("--replications", type=int, default=100)
    args = ap.parse_args(argv)
    res = recovery(args.replications) if args.recovery else analyse(args.processed)
    print(json.dumps(res, sort_keys=True))
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(
        json.dumps(res, indent=2, sort_keys=True) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
