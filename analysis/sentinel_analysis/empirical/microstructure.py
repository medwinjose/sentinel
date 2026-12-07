"""Order-flow imbalance, price impact, book imbalance, fill intensity and the
intraday pattern of the Deribit BTC-PERPETUAL level-2 data.

Inputs are the Parquet files of ``sentinel_analysis.data.l2_pipeline``
(``book_top_<day>.parquet``, ``trade_events_<day>.parquet``). Receive time is
used throughout, and the book is trusted only inside a segment (a segment
starts at each snapshot): a clock interval counts only if it lies inside one
segment, from its first touch row to its last. Prices are in ticks (0.5 USD),
sizes in USD notional. Every estimate is reported whatever it shows; the
methods are checked on synthetic data with known answers in
``tests/test_microstructure.py``.

    python -m sentinel_analysis.empirical.microstructure \
        --processed data/processed/tardis/deribit --out results.json
"""

from __future__ import annotations

import argparse
import json
import math
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import stats

TICK = 0.5
US = 1_000_000
BLOCK_SECONDS = 1800
BOOTSTRAP_RESAMPLES = 1000
BOOTSTRAP_SEED = 28
NEXT_MOVE_HORIZON_S = 60
DISPERSION_BIN_S = 300

TRAIN_DAYS = [
    "2025-12-01",
    "2026-01-01",
    "2026-02-01",
    "2026-03-01",
    "2026-04-01",
    "2026-05-01",
]
TEST_DAYS = [
    "2026-06-01",
    "2026-07-01",
    "2026-08-01",
    "2026-09-01",
    "2026-10-01",
    "2026-11-01",
]


# ---------------------------------------------------------------------------
# Touch table, order-flow imbalance and valid intervals
# ---------------------------------------------------------------------------


@dataclass
class Touch:
    """Touch rows of one day in receive order, prices in ticks."""

    ts: np.ndarray  # receive time, µs
    bp: np.ndarray
    bq: np.ndarray
    ap: np.ndarray
    aq: np.ndarray
    seg: np.ndarray

    @classmethod
    def from_frame(cls, df: pd.DataFrame) -> Touch:
        return cls(
            df["local_ts_us"].to_numpy(np.int64),
            (df["bid_px"].to_numpy(np.float64) / TICK),
            df["bid_sz"].to_numpy(np.float64),
            (df["ask_px"].to_numpy(np.float64) / TICK),
            df["ask_sz"].to_numpy(np.float64),
            df["segment"].to_numpy(np.int64),
        )

    @property
    def mid(self) -> np.ndarray:
        return (self.bp + self.ap) / 2.0


def ofi_increments(t: Touch) -> np.ndarray:
    """e_n of Cont, Kukanov and Stoikov (2014) for each row; the first row,
    and the first row of each segment (a resynchronisation), contribute 0."""
    e = np.zeros(len(t.ts))
    if len(e) < 2:
        return e
    bp0, bp1 = t.bp[:-1], t.bp[1:]
    ap0, ap1 = t.ap[:-1], t.ap[1:]
    bq0, bq1 = t.bq[:-1], t.bq[1:]
    aq0, aq1 = t.aq[:-1], t.aq[1:]
    inc = (
        (bp1 >= bp0) * bq1
        - (bp1 <= bp0) * bq0
        - (ap1 <= ap0) * aq1
        + (ap1 >= ap0) * aq0
    )
    same = t.seg[1:] == t.seg[:-1]
    e[1:] = np.where(same, inc, 0.0)
    return e


def segment_bounds(t: Touch) -> pd.DataFrame:
    """First and last receive time of each segment."""
    df = pd.DataFrame({"seg": t.seg, "ts": t.ts})
    g = df.groupby("seg")["ts"]
    return pd.DataFrame({"first": g.min(), "last": g.max()})


def valid_starts(t: Touch, delta_s: int) -> np.ndarray:
    """Start times (µs, multiples of delta_s seconds) of the intervals
    [s, s + delta) that lie inside one segment: its first row strictly before
    s (so the state at s, the last row before s, is in the segment) and its
    last row at or after s + delta."""
    d = delta_s * US
    out = []
    for first, last in segment_bounds(t).itertuples(index=False):
        s0 = (first // d + 1) * d
        s1 = last - d
        if s1 >= s0:
            out.append(np.arange(s0, s1 + 1, d, dtype=np.int64))
    if not out:
        return np.zeros(0, dtype=np.int64)
    return np.unique(np.concatenate(out))


def state_index(t: Touch, times: np.ndarray) -> np.ndarray:
    """Index of the last touch row received strictly before each time."""
    return np.searchsorted(t.ts, times, side="left") - 1


def interval_table(t: Touch, delta_s: int) -> pd.DataFrame:
    """One row per valid interval: mid change (ticks), OFI (USD), and the
    state at the start: depth (USD), imbalance, spread (ticks)."""
    starts = valid_starts(t, delta_s)
    i0 = state_index(t, starts)
    i1 = state_index(t, starts + delta_s * US)
    c = np.cumsum(ofi_increments(t))
    mid = t.mid
    return pd.DataFrame(
        {
            "start_us": starts,
            "dp": mid[i1] - mid[i0],
            "ofi": c[i1] - c[i0],
            "depth": (t.bq[i0] + t.aq[i0]) / 2.0,
            "imbalance": (t.bq[i0] - t.aq[i0]) / (t.bq[i0] + t.aq[i0]),
            "spread": t.ap[i0] - t.bp[i0],
            "state": i0,
        }
    )


def next_mid_direction(t: Touch, starts: np.ndarray, horizon_s: int) -> np.ndarray:
    """1.0 if the first mid change after each start (same segment, within
    the horizon) is up, 0.0 if down, NaN if there is none."""
    mid = t.mid
    change = np.flatnonzero((np.diff(mid) != 0) & (t.seg[1:] == t.seg[:-1])) + 1
    i0 = state_index(t, starts)
    k = np.searchsorted(change, i0, side="right")
    out = np.full(len(starts), np.nan)
    ok = k < len(change)
    pos = (
        change[np.minimum(k, len(change) - 1)]
        if len(change)
        else np.zeros(len(starts), int)
    )
    if len(change):
        ok &= t.seg[pos] == t.seg[i0]
        ok &= t.ts[pos] <= starts + horizon_s * US
        up = mid[pos] > mid[i0]
        out[ok] = up[ok].astype(float)
    return out


# ---------------------------------------------------------------------------
# Estimators
# ---------------------------------------------------------------------------


def block_labels(start_us: np.ndarray, block_s: int = BLOCK_SECONDS) -> np.ndarray:
    """Consecutive-time blocks of block_s seconds (absolute time, so blocks of
    different days never merge)."""
    return (np.asarray(start_us) // (block_s * US)).astype(np.int64)


def _block_sums(labels: np.ndarray, cols: dict[str, np.ndarray]) -> pd.DataFrame:
    if "_block" in cols:
        raise ValueError("column name _block is reserved")
    df = pd.DataFrame({"_block": labels, **cols})
    return df.groupby("_block").sum()


def _resample_weights(n_blocks: int, rng: np.random.Generator, n: int) -> np.ndarray:
    """(n, n_blocks) counts of each block in n bootstrap resamples."""
    idx = rng.integers(0, n_blocks, size=(n, n_blocks))
    w = np.zeros((n, n_blocks))
    rows = np.repeat(np.arange(n), n_blocks)
    np.add.at(w, (rows, idx.ravel()), 1.0)
    return w


def _ci(samples: np.ndarray) -> list[float]:
    lo, hi = np.nanpercentile(samples, [2.5, 97.5])
    return [float(lo), float(hi)]


def ols_fit(x: np.ndarray, y: np.ndarray) -> tuple[float, float]:
    """Intercept and slope of y on x."""
    xm, ym = x.mean(), y.mean()
    sxx = ((x - xm) ** 2).sum()
    beta = float(((x - xm) * (y - ym)).sum() / sxx)
    return float(ym - beta * xm), beta


def r2(y: np.ndarray, yhat: np.ndarray, ybar: float) -> float:
    return float(1.0 - ((y - yhat) ** 2).sum() / ((y - ybar) ** 2).sum())


def ols_slope_ci(
    x, y, labels, n=BOOTSTRAP_RESAMPLES, seed=BOOTSTRAP_SEED
) -> list[float]:
    """Block-bootstrap CI of the OLS slope from per-block sufficient sums."""
    s = _block_sums(
        labels, {"n": np.ones(len(x)), "x": x, "y": y, "xx": x * x, "xy": x * y}
    )
    w = _resample_weights(len(s), np.random.default_rng(seed), n)
    N, X, Y, XX, XY = (w @ s[c].to_numpy() for c in ("n", "x", "y", "xx", "xy"))
    beta = (XY - X * Y / N) / (XX - X * X / N)
    return _ci(beta)


def oos_r2_ci(
    y, yhat, ybar, labels, n=BOOTSTRAP_RESAMPLES, seed=BOOTSTRAP_SEED
) -> list[float]:
    s = _block_sums(labels, {"sse": (y - yhat) ** 2, "sst": (y - ybar) ** 2})
    w = _resample_weights(len(s), np.random.default_rng(seed), n)
    return _ci(1.0 - (w @ s["sse"].to_numpy()) / (w @ s["sst"].to_numpy()))


def logistic_fit(
    x: np.ndarray, y: np.ndarray, iters: int = 50
) -> tuple[np.ndarray, np.ndarray]:
    """Maximum-likelihood (a, b) of P(y = 1) = σ(a + b·x) by Newton's method,
    with standard errors from the inverse Hessian."""
    X = np.column_stack([np.ones(len(x)), x])
    theta = np.zeros(2)
    for _ in range(iters):
        p = 1.0 / (1.0 + np.exp(-(X @ theta)))
        g = X.T @ (y - p)
        H = (X * (p * (1 - p))[:, None]).T @ X
        step = np.linalg.solve(H, g)
        theta = theta + step
        if np.max(np.abs(step)) < 1e-10:
            break
    p = 1.0 / (1.0 + np.exp(-(X @ theta)))
    H = (X * (p * (1 - p))[:, None]).T @ X
    return theta, np.sqrt(np.diag(np.linalg.inv(H)))


def log_loss_terms(y: np.ndarray, p: np.ndarray) -> np.ndarray:
    p = np.clip(p, 1e-12, 1 - 1e-12)
    return -(y * np.log(p) + (1 - y) * np.log(1 - p))


def weighted_auc(
    score: np.ndarray, y: np.ndarray, w: np.ndarray | None = None
) -> float:
    """Area under the ROC curve (ties count one half), with observation
    weights."""
    if w is None:
        w = np.ones(len(y))
    order = np.argsort(score, kind="mergesort")
    s, yy, ww = score[order], y[order], w[order]
    _, start = np.unique(s, return_index=True)
    neg = np.add.reduceat(ww * (1 - yy), start)
    pos = np.add.reduceat(ww * yy, start)
    below = np.cumsum(neg) - neg
    num = (pos * (below + 0.5 * neg)).sum()
    return float(num / (pos.sum() * neg.sum()))


def geometric_fit(k: np.ndarray) -> float:
    """MLE of p for P(K = k) = p·(1 − p)^k, k = 0, 1, …"""
    return float(1.0 / (1.0 + k.mean()))


def geometric_chi2(k: np.ndarray, p: float, top: int = 5) -> dict:
    """χ² goodness of fit at k = 0 … top − 1 and k ≥ top."""
    obs = np.array(
        [(k == j).sum() for j in range(top)] + [(k >= top).sum()], dtype=float
    )
    probs = np.array([p * (1 - p) ** j for j in range(top)] + [(1 - p) ** top])
    exp = probs * len(k)
    chi2 = float(((obs - exp) ** 2 / exp).sum())
    df = len(obs) - 2
    return {
        "observed": obs.astype(int).tolist(),
        "expected": exp.round(1).tolist(),
        "chi2": chi2,
        "df": df,
        "p_value": float(stats.chi2.sf(chi2, df)),
    }


def dispersion_test(counts: np.ndarray) -> dict:
    """Index-of-dispersion test against a homogeneous Poisson process:
    (n − 1)·s²/x̄ ~ χ²(n − 1), one-sided upper."""
    n = len(counts)
    mean = counts.mean()
    d = counts.var(ddof=1) / mean
    stat = (n - 1) * d
    return {
        "bins": n,
        "mean": float(mean),
        "dispersion": float(d),
        "p_value": float(stats.chi2.sf(stat, n - 1)),
    }


def holm(pvalues: list[float], alpha: float = 0.05) -> list[bool]:
    """Holm's step-down rejections, in the input order."""
    order = np.argsort(pvalues)
    reject = [False] * len(pvalues)
    for rank, i in enumerate(order):
        if pvalues[i] <= alpha / (len(pvalues) - rank):
            reject[i] = True
        else:
            break
    return reject


# ---------------------------------------------------------------------------
# Real-data analysis
# ---------------------------------------------------------------------------


def _load(processed: Path, day: str) -> tuple[Touch, pd.DataFrame]:
    touch = Touch.from_frame(pd.read_parquet(processed / f"book_top_{day}.parquet"))
    events = pd.read_parquet(processed / f"trade_events_{day}.parquet")
    return touch, events


def _impact(train: pd.DataFrame, test: pd.DataFrame) -> dict:
    out = {}
    for name, xcol in (("a1_ofi", "x_ofi"), ("a2_ofi_over_depth", "x_scaled")):
        a, b = ols_fit(train[xcol].to_numpy(), train["dp"].to_numpy())
        ybar = float(train["dp"].mean())
        lab_tr = block_labels(train["start_us"].to_numpy())
        lab_te = block_labels(test["start_us"].to_numpy())
        yhat_tr = a + b * train[xcol].to_numpy()
        yhat_te = a + b * test[xcol].to_numpy()
        per_day = {}
        for day, g in train.groupby("day"):
            per_day[day] = r2(
                g["dp"].to_numpy(), a + b * g[xcol].to_numpy(), float(g["dp"].mean())
            )
        out[name] = {
            "intercept": a,
            "slope": b,
            "slope_ci": ols_slope_ci(
                train[xcol].to_numpy(), train["dp"].to_numpy(), lab_tr
            ),
            "r2_train": r2(train["dp"].to_numpy(), yhat_tr, ybar),
            "r2_train_by_day_own_mean": per_day,
            "r2_oos": r2(test["dp"].to_numpy(), yhat_te, ybar),
            "r2_oos_ci": oos_r2_ci(test["dp"].to_numpy(), yhat_te, ybar, lab_te),
            "n_train": len(train),
            "n_test": len(test),
        }
    return out


def _imbalance(train: pd.DataFrame, test: pd.DataFrame) -> dict:
    tr = train.dropna(subset=["next_up"])
    te = test.dropna(subset=["next_up"])
    theta, se = logistic_fit(tr["imbalance"].to_numpy(), tr["next_up"].to_numpy())
    base = float(tr["next_up"].mean())
    x, y = te["imbalance"].to_numpy(), te["next_up"].to_numpy()
    p = 1.0 / (1.0 + np.exp(-(theta[0] + theta[1] * x)))
    ll_model, ll_base = log_loss_terms(y, p), log_loss_terms(y, np.full(len(y), base))
    correct = ((p > 0.5) == (y == 1)).astype(float)
    lab = block_labels(te["start_us"].to_numpy())
    s = _block_sums(
        lab, {"n": np.ones(len(y)), "m": ll_model, "b": ll_base, "c": correct}
    )
    rng = np.random.default_rng(BOOTSTRAP_SEED)
    w = _resample_weights(len(s), rng, BOOTSTRAP_RESAMPLES)
    N = w @ s["n"].to_numpy()
    diff = (w @ s["b"].to_numpy() - w @ s["m"].to_numpy()) / N
    acc = (w @ s["c"].to_numpy()) / N
    # AUC: observation weights from the block counts of each resample.
    codes = pd.factorize(lab, sort=True)[0]
    aucs = [weighted_auc(x, y, wi[codes]) for wi in w[:200]]
    edges = np.quantile(tr["imbalance"].to_numpy(), np.linspace(0, 1, 11))
    dec = np.clip(np.searchsorted(edges, x, side="right") - 1, 0, 9)
    by_decile = [
        {
            "decile": int(d),
            "n": int((dec == d).sum()),
            "p_up": float(y[dec == d].mean()) if (dec == d).any() else None,
        }
        for d in range(10)
    ]
    n_all_tr, n_all_te = len(train), len(test)
    return {
        "a": float(theta[0]),
        "b": float(theta[1]),
        "se": se.tolist(),
        "train_up_rate": base,
        "n_train": len(tr),
        "n_test": len(te),
        "dropped_share_train": float(1 - len(tr) / n_all_tr),
        "dropped_share_test": float(1 - len(te) / n_all_te),
        "test_logloss_model": float(ll_model.mean()),
        "test_logloss_base": float(ll_base.mean()),
        "test_logloss_improvement": float(ll_base.mean() - ll_model.mean()),
        "test_logloss_improvement_ci": _ci(diff),
        "test_accuracy": float(correct.mean()),
        "test_accuracy_ci": _ci(acc),
        "test_auc": weighted_auc(x, y),
        "test_auc_ci_200_resamples": _ci(np.array(aucs)),
        "test_p_up_by_train_decile": by_decile,
        "train_decile_edges": edges.tolist(),
    }


def reach_ticks(events: pd.DataFrame) -> pd.DataFrame:
    """Events with a one-tick spread before them and a usable touch, with
    their reach k in ticks beyond the touch."""
    e = events[
        ~events["touch_stale"]
        & events["pre_bid_px"].notna()
        & events["pre_ask_px"].notna()
    ]
    e = e[np.isclose(e["pre_ask_px"] - e["pre_bid_px"], TICK)]
    buy = e["side"] == "buy"
    k = np.where(
        buy,
        (e["last_price"] - e["pre_ask_px"]) / TICK,
        (e["pre_bid_px"] - e["last_price"]) / TICK,
    )
    return e.assign(k=np.round(k).astype(np.int64))


def _fill_intensity(
    train_ev: pd.DataFrame,
    test_ev: pd.DataFrame,
    valid_s_train: float,
    block_valid_s: pd.Series,
) -> dict:
    out = {}
    eligible_tr = train_ev
    neg_share = float((eligible_tr["k"] < 0).mean())
    for variant in ("exclude_negative", "negative_as_zero"):
        if variant == "exclude_negative":
            tr = train_ev[train_ev["k"] >= 0]
            te = test_ev[test_ev["k"] >= 0]
            ktr, kte = tr["k"].to_numpy(), te["k"].to_numpy()
        else:
            tr, te = train_ev, test_ev
            ktr, kte = np.maximum(tr["k"].to_numpy(), 0), np.maximum(
                te["k"].to_numpy(), 0
            )
        p = geometric_fit(ktr)
        kappa = -math.log(1 - p)
        lam0 = len(ktr) / 2.0 / valid_s_train
        lab = block_labels(tr["local_ts_us"].to_numpy())
        s = _block_sums(lab, {"n": np.ones(len(ktr)), "k": ktr.astype(float)})
        vs = block_valid_s.reindex(s.index).fillna(0.0).to_numpy()
        w = _resample_weights(
            len(s), np.random.default_rng(BOOTSTRAP_SEED), BOOTSTRAP_RESAMPLES
        )
        N, K, V = w @ s["n"].to_numpy(), w @ s["k"].to_numpy(), w @ vs
        p_b = N / (N + K)
        kappa_b = -np.log(1 - p_b)
        lam_b = N / 2.0 / V
        out[variant] = {
            "p": p,
            "kappa_per_tick": kappa,
            "kappa_per_tick_ci": _ci(kappa_b),
            "lambda0_per_side_per_s": lam0,
            "lambda0_ci": _ci(lam_b),
            "A_per_s": lam0 * math.exp(kappa / 2.0),
            "A_ci": _ci(lam_b * np.exp(kappa_b / 2.0)),
            "kappa_test_own_fit": -math.log(1 - geometric_fit(kte)),
            "gof_train": geometric_chi2(ktr, p),
            "gof_test_with_train_fit": geometric_chi2(kte, p),
            "n_train": len(ktr),
            "n_test": len(kte),
        }
    out["negative_reach_share_train"] = neg_share
    out["negative_reach_share_test"] = float((test_ev["k"] < 0).mean())
    return out


def analyse(processed: Path) -> dict:
    tables1, tables10, events_all, hourly_rows, dispersion = [], [], [], [], {}
    valid_seconds = {}
    block_valid = []
    for day in TRAIN_DAYS + TEST_DAYS:
        touch, events = _load(processed, day)
        t1 = interval_table(touch, 1)
        t1["next_up"] = next_mid_direction(
            touch, t1["start_us"].to_numpy(), NEXT_MOVE_HORIZON_S
        )
        t1["day"] = day
        t10 = interval_table(touch, 10)
        t10["day"] = day
        tables1.append(t1)
        tables10.append(t10)
        b = segment_bounds(touch)
        valid_seconds[day] = float(((b["last"] - b["first"]) / US).sum())
        bv = (
            pd.Series(1.0, index=block_labels(t1["start_us"].to_numpy()))
            .groupby(level=0)
            .sum()
        )
        block_valid.append(bv)
        ev = events.assign(day=day)
        events_all.append(ev)
        # Hourly profile from the 1 s grid.
        sec = t1["start_us"].to_numpy() // US
        valid_set = pd.Index(sec)
        ev_sec = ev["local_ts_us"].to_numpy() // US
        ev_in = ev_sec[valid_set.get_indexer(ev_sec) >= 0]
        hours = (sec % 86400) // 3600
        h = pd.DataFrame(
            {
                "hour": hours,
                "spread": t1["spread"],
                "depth": t1["depth"],
                "dp2": t1["dp"] ** 2,
            }
        ).groupby("hour")
        evh = pd.Series((ev_in % 86400) // 3600).value_counts()
        for hour, g in h:
            hourly_rows.append(
                {
                    "day": day,
                    "hour": int(hour),
                    "seconds": len(g),
                    "spread": float(g["spread"].mean()),
                    "depth": float(g["depth"].mean()),
                    "rv_per_s": float(g["dp2"].mean()),
                    "events_per_s": float(evh.get(hour, 0) / len(g)),
                }
            )
        # Dispersion test: 5-minute bins with all 300 seconds valid.
        bins = sec // DISPERSION_BIN_S
        full = pd.Series(bins).value_counts()
        full = full[full == DISPERSION_BIN_S].index
        cnt = (
            pd.Series(ev_in // DISPERSION_BIN_S)
            .value_counts()
            .reindex(full, fill_value=0)
        )
        dispersion[day] = dispersion_test(cnt.to_numpy(dtype=float))
    one = pd.concat(tables1, ignore_index=True)
    ten = pd.concat(tables10, ignore_index=True)
    for t in (one, ten):
        t["x_ofi"] = t["ofi"]
        t["x_scaled"] = t["ofi"] / t["depth"]
    is_tr1, is_tr10 = one["day"].isin(TRAIN_DAYS), ten["day"].isin(TRAIN_DAYS)
    ev = pd.concat(events_all, ignore_index=True)
    reach = reach_ticks(ev)
    block_valid_s = pd.concat(block_valid).groupby(level=0).sum()
    hourly = pd.DataFrame(hourly_rows)
    rng = np.random.default_rng(BOOTSTRAP_SEED)
    days = TRAIN_DAYS + TEST_DAYS
    hour_profile = []
    for hour, g in hourly.groupby("hour"):
        row = {"hour": int(hour), "days": len(g)}
        for col in ("spread", "depth", "rv_per_s", "events_per_s"):
            vals = g[col].to_numpy()
            boots = [
                rng.choice(vals, size=len(vals)).mean()
                for _ in range(BOOTSTRAP_RESAMPLES)
            ]
            row[col] = float(vals.mean())
            row[col + "_ci"] = _ci(np.array(boots))
        hour_profile.append(row)
    pv = [dispersion[d]["p_value"] for d in days]
    for d, rej in zip(days, holm(pv)):
        dispersion[d]["reject_holm_5pct"] = rej
    ev_events_tr = reach[reach["day"].isin(TRAIN_DAYS)]
    ev_events_te = reach[reach["day"].isin(TEST_DAYS)]
    eligible_share = float(len(reach) / len(ev))
    return {
        "data": {
            "train_days": TRAIN_DAYS,
            "test_days": TEST_DAYS,
            "valid_seconds": valid_seconds,
            "intervals_1s": len(one),
            "intervals_10s": len(ten),
            "events": len(ev),
        },
        "impact_1s": _impact(one[is_tr1], one[~is_tr1]),
        "impact_10s": _impact(ten[is_tr10], ten[~is_tr10]),
        "imbalance_next_move": _imbalance(one[is_tr1], one[~is_tr1]),
        "fill_intensity": {
            "eligible_share_of_events": eligible_share,
            **_fill_intensity(
                ev_events_tr,
                ev_events_te,
                sum(valid_seconds[d] for d in TRAIN_DAYS),
                block_valid_s,
            ),
        },
        "hourly_profile": hour_profile,
        "dispersion_5min": dispersion,
    }


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--processed", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    result = analyse(args.processed)
    args.out.write_text(
        json.dumps(result, indent=1, sort_keys=True) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
