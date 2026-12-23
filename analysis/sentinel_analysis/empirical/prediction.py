"""Out-of-sample benchmark of predictors of the Deribit BTC-PERPETUAL mid.

At whole-second start times s, the mid change over the next h seconds
(h = 1, 10, 60) is predicted from features of the touch received before s:
the imbalance, the spread, the weighted-mid and micro-price adjustments (the
micro-price of the micro-price module, and a variant that keeps every mid
change instead of dropping changes of more than one tick), the order-flow
imbalance over the last 1, 10 and 60 seconds, the touch sizes, the squared mid
changes over the last 60 seconds, the last mid change and the time since it.

Sets are ordered in time: the first four days fit the models, the next two
choose the penalty, and the last six (the test days of the other analyses)
score them once, after the chosen model is refitted on the first six days.
Models: the mid (no change), the weighted mid, both micro-prices, a linear
forecast on the order-flow imbalance, a ridge regression of the mid change,
and a ridge-penalised logistic regression of its direction. Intervals by block
bootstrap over 30-minute blocks of the test days; the comparisons of the two
regressions with the micro-price are corrected by Holm's method.

    python -m sentinel_analysis.empirical.prediction \
        --processed data/processed/tardis/deribit --out prediction.json
    python -m sentinel_analysis.empirical.prediction --recovery --out rec.json
"""

from __future__ import annotations

import argparse
import json
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import optimize, stats

from .microprice import (
    N_IMB,
    N_SPREAD,
    TERMS,
    MicroPrice,
    bucket_edges,
    estimate,
    imbalance,
    mirror,
    spread_ticks,
    states,
    transitions,
)
from .microstructure import (
    BLOCK_SECONDS,
    BOOTSTRAP_RESAMPLES,
    TEST_DAYS,
    TRAIN_DAYS,
    US,
    Touch,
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

FIT_DAYS = TRAIN_DAYS[:4]
VALIDATION_DAYS = TRAIN_DAYS[4:]
HORIZONS = (1, 10, 60)
LOOKBACK_S = 60
SEED = 64
LAMBDAS = (0.0, 1e-3, 1e-2, 1e-1, 1.0, 10.0, 1e2, 1e3)
FEATURES = (
    "imbalance",
    "spread_ticks",
    "weighted_mid_adj",
    "micro_adj",
    "micro_all_moves_adj",
    "ofi_1s",
    "ofi_10s",
    "ofi_60s",
    "log_bid_size",
    "log_ask_size",
    "mid_var_60s",
    "last_mid_change",
    "log_time_since_change",
)
BASELINES = ("mid", "weighted_mid", "micro_price", "micro_price_all_moves", "ofi")


# ---------------------------------------------------------------------------
# Micro-price without the one-tick drop rule
# ---------------------------------------------------------------------------


def transitions_all_moves(
    t: Touch, edges: np.ndarray, n_spread: int = N_SPREAD
) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Row-to-next-row transitions inside one segment from a state inside the
    space, every mid change kept (rounded to half ticks)."""
    x = states(t, edges, n_spread)
    mid = t.mid
    dm = np.rint((mid[1:] - mid[:-1]) * 2.0) / 2.0
    ok = (t.seg[1:] == t.seg[:-1]) & (x[:-1] >= 0)
    return x[:-1][ok], x[1:][ok], dm[ok]


def estimate_all_moves(
    x: np.ndarray,
    x_next: np.ndarray,
    dm: np.ndarray,
    n_imb: int,
    n_spread: int,
    terms: int = TERMS,
) -> MicroPrice:
    """The micro-price recursion with the per-state mean mid change over all
    transitions in place of R1·K: G1 = (1 − Q)^−1 m, B = (1 − Q)^−1 R2, where
    m is the mean change per transition and R2 counts every move that ends
    inside the state space. Symmetrised as the original estimator."""
    x = np.concatenate([x, mirror(x, n_imb)])
    x_next = np.concatenate([x_next, mirror(x_next, n_imb)])
    dm = np.concatenate([dm, -dm])
    n = n_imb * n_spread
    total = np.bincount(x, minlength=n).astype(float)
    stay = (dm == 0) & (x_next >= 0)
    q = np.zeros((n, n))
    np.add.at(q, (x[stay], x_next[stay]), 1.0)
    move = dm != 0
    mean_change = np.bincount(x[move], weights=dm[move], minlength=n)
    jump = move & (x_next >= 0)
    r2 = np.zeros((n, n))
    np.add.at(r2, (x[jump], x_next[jump]), 1.0)
    denom = np.where(total > 0, total, 1.0)
    q, r2 = q / denom[:, None], r2 / denom[:, None]
    mean_change = mean_change / denom
    inv = np.linalg.inv(np.eye(n) - q)
    g1 = inv @ mean_change
    b = inv @ r2
    g = np.zeros(n)
    term = g1
    for _ in range(terms):
        g = g + term
        term = b @ term
    return MicroPrice(n_imb, n_spread, g1, b, g, total)


@dataclass
class Fitted:
    """What the features need from the training days."""

    edges: np.ndarray
    micro: MicroPrice
    micro_all: MicroPrice


def fit_micro(train: list[Touch]) -> Fitted:
    vals = []
    for t in train:
        sp = spread_ticks(t)
        vals.append(imbalance(t)[(sp >= 1) & (sp <= N_SPREAD)])
    edges = bucket_edges(np.concatenate(vals))
    trs = [transitions(t, edges) for t in train]
    micro = estimate(
        np.concatenate([r.x for r in trs]),
        np.concatenate([r.x_next for r in trs]),
        np.concatenate([r.dm for r in trs]),
        N_IMB,
        N_SPREAD,
    )
    alls = [transitions_all_moves(t, edges) for t in train]
    micro_all = estimate_all_moves(
        np.concatenate([a[0] for a in alls]),
        np.concatenate([a[1] for a in alls]),
        np.concatenate([a[2] for a in alls]),
        N_IMB,
        N_SPREAD,
    )
    return Fitted(edges, micro, micro_all)


# ---------------------------------------------------------------------------
# Features and target
# ---------------------------------------------------------------------------


def start_times(t: Touch, h: int, lookback_s: int = LOOKBACK_S) -> np.ndarray:
    """Whole-second times s with [s − lookback, s + h] inside one segment: the
    segment's first row strictly before s − lookback and its last row at or
    after s + h."""
    out = []
    for first, last in segment_bounds(t).itertuples(index=False):
        s0 = ((first + lookback_s * US) // US + 1) * US
        s1 = last - h * US
        if s1 >= s0:
            out.append(np.arange(s0, s1 + 1, US, dtype=np.int64))
    if not out:
        return np.zeros(0, dtype=np.int64)
    return np.unique(np.concatenate(out))


@dataclass
class RowState:
    """Per-row arrays of one day, computed once."""

    mid: np.ndarray
    ofi_cum: np.ndarray
    var_cum: np.ndarray  # cumulative squared mid changes within segments
    last_change_row: np.ndarray  # latest row ≤ i with a mid change or a segment start
    change: np.ndarray  # mid change at the row (0 at a segment start)
    x: np.ndarray  # micro-price state


def row_state(t: Touch, fitted: Fitted) -> RowState:
    mid = t.mid
    n = len(mid)
    d = np.zeros(n)
    d[1:] = mid[1:] - mid[:-1]
    new_seg = np.ones(n, dtype=bool)
    new_seg[1:] = t.seg[1:] != t.seg[:-1]
    d[new_seg] = 0.0
    idx = np.arange(n)
    last = np.maximum.accumulate(np.where((d != 0) | new_seg, idx, 0))
    return RowState(
        mid,
        np.cumsum(ofi_increments(t)),
        np.cumsum(d * d),
        last,
        d,
        states(t, fitted.edges, N_SPREAD),
    )


def feature_table(t: Touch, rs: RowState, fitted: Fitted, h: int) -> pd.DataFrame:
    """One row per start time s: the features, each from rows received
    strictly before s, and the mid change over [s, s + h) in ticks."""
    s = start_times(t, h)
    i0 = state_index(t, s)
    i1 = state_index(t, s - US)
    i10 = state_index(t, s - 10 * US)
    i60 = state_index(t, s - 60 * US)
    ih = state_index(t, s + h * US)
    imb = imbalance(t)[i0]
    spread = t.ap[i0] - t.bp[i0]
    x = rs.x[i0]
    last = rs.last_change_row[i0]
    return pd.DataFrame(
        {
            "start_us": s,
            "dp": rs.mid[ih] - rs.mid[i0],
            "imbalance": imb,
            "spread_ticks": spread,
            "weighted_mid_adj": (imb - 0.5) * spread,
            "micro_adj": fitted.micro.adjustment(x),
            "micro_all_moves_adj": fitted.micro_all.adjustment(x),
            "ofi_1s": rs.ofi_cum[i0] - rs.ofi_cum[i1],
            "ofi_10s": rs.ofi_cum[i0] - rs.ofi_cum[i10],
            "ofi_60s": rs.ofi_cum[i0] - rs.ofi_cum[i60],
            "log_bid_size": np.log1p(t.bq[i0]),
            "log_ask_size": np.log1p(t.aq[i0]),
            "mid_var_60s": rs.var_cum[i0] - rs.var_cum[i60],
            "last_mid_change": rs.change[last],
            "log_time_since_change": np.log1p((s - t.ts[last]) / US),
            "outside": x < 0,
        }
    )


# ---------------------------------------------------------------------------
# Models
# ---------------------------------------------------------------------------


@dataclass
class Linear:
    mean: np.ndarray
    sd: np.ndarray
    intercept: float
    coef: np.ndarray  # per standardised feature

    def standardise(self, X: np.ndarray) -> np.ndarray:
        return (X - self.mean) / self.sd

    def predict(self, X: np.ndarray) -> np.ndarray:
        return self.intercept + self.standardise(X) @ self.coef

    def raw_coef(self) -> np.ndarray:
        return self.coef / self.sd


def _scales(X: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    m = X.mean(axis=0)
    sd = X.std(axis=0)
    return m, np.where(sd > 0, sd, 1.0)


def ridge_fit(X: np.ndarray, y: np.ndarray, lam: float) -> Linear:
    """Minimises mean (y − a − Z b)² + λ‖b‖² on features Z standardised on
    the fitting rows; the intercept is not penalised."""
    m, sd = _scales(X)
    z = (X - m) / sd
    n, p = z.shape
    ybar = float(y.mean())
    a = z.T @ z / n + lam * np.eye(p)
    b = np.linalg.solve(a, z.T @ (y - ybar) / n)
    return Linear(m, sd, ybar, b)


def _sigmoid(x: np.ndarray) -> np.ndarray:
    return np.exp(-np.logaddexp(0.0, -x))


def logistic_fit(X: np.ndarray, up: np.ndarray, lam: float) -> Linear:
    """Minimises the mean log-loss of P(up) = σ(a + Z b) plus λ‖b‖², on
    features standardised on the fitting rows."""
    m, sd = _scales(X)
    z = (X - m) / sd
    n, p = z.shape
    yv = up.astype(float)
    sign = 2.0 * yv - 1.0

    def f(w):
        eta = w[0] + z @ w[1:]
        loss = np.logaddexp(0.0, -sign * eta).mean() + lam * (w[1:] @ w[1:])
        r = _sigmoid(eta) - yv
        g = np.empty(p + 1)
        g[0] = r.mean()
        g[1:] = z.T @ r / n + 2.0 * lam * w[1:]
        return loss, g

    res = optimize.minimize(
        f,
        np.zeros(p + 1),
        jac=True,
        method="L-BFGS-B",
        options={"maxiter": 5000, "gtol": 1e-10, "ftol": 1e-15},
    )
    return Linear(m, sd, float(res.x[0]), res.x[1:])


def log_loss(up: np.ndarray, prob: np.ndarray) -> float:
    prob = np.clip(prob, 1e-15, 1.0 - 1e-15)
    return float(-(up * np.log(prob) + (1 - up) * np.log(1 - prob)).mean())


def _matrix(df: pd.DataFrame) -> np.ndarray:
    return df[list(FEATURES)].to_numpy(np.float64)


def choose_ridge(fit: pd.DataFrame, val: pd.DataFrame) -> tuple[float, list[float]]:
    """The penalty with the smallest validation MSE (ties to the larger)."""
    xf, yf, xv, yv = _matrix(fit), fit["dp"].to_numpy(), _matrix(val), val["dp"]
    curve = [
        float(((yv.to_numpy() - ridge_fit(xf, yf, lam).predict(xv)) ** 2).mean())
        for lam in LAMBDAS
    ]
    best = max(i for i, c in enumerate(curve) if c == min(curve))
    return LAMBDAS[best], curve


def choose_logistic(fit: pd.DataFrame, val: pd.DataFrame) -> tuple[float, list[float]]:
    """The penalty with the smallest validation log-loss (ties to the larger),
    on rows whose mid changed."""
    f = fit[fit["dp"] != 0]
    v = val[val["dp"] != 0]
    xf, uf = _matrix(f), (f["dp"] > 0).to_numpy()
    xv, uv = _matrix(v), (v["dp"] > 0).to_numpy()
    curve = [
        log_loss(uv, _sigmoid(logistic_fit(xf, uf, lam).predict(xv))) for lam in LAMBDAS
    ]
    best = max(i for i, c in enumerate(curve) if c == min(curve))
    return LAMBDAS[best], curve


# ---------------------------------------------------------------------------
# Scoring with block-bootstrap intervals
# ---------------------------------------------------------------------------


@dataclass
class AucPrep:
    order: np.ndarray
    group: np.ndarray
    pos: np.ndarray


def auc_prepare(score: np.ndarray, up: np.ndarray) -> AucPrep:
    order = np.argsort(score, kind="stable")
    s = score[order]
    group = np.concatenate([[0], np.cumsum(s[1:] != s[:-1])])
    return AucPrep(order, group, up[order].astype(float))


def weighted_auc(prep: AucPrep, w: np.ndarray) -> float:
    """P(score of an up move > score of a down move), ties counted ½, each row
    weighted by w."""
    ws = w[prep.order]
    pw = np.bincount(prep.group, ws * prep.pos)
    nw = np.bincount(prep.group, ws * (1.0 - prep.pos))
    below = np.cumsum(nw) - nw
    den = pw.sum() * nw.sum()
    return float((pw * (below + 0.5 * nw)).sum() / den) if den > 0 else float("nan")


def _block_codes(start_us: np.ndarray, block_s: int) -> np.ndarray:
    return pd.factorize(block_labels(start_us, block_s))[0]


def _comparison(point: float, boot: np.ndarray) -> dict:
    sd = float(np.nanstd(boot, ddof=1))
    z = point / sd if sd > 0 else float("nan")
    return {
        "mean": point,
        "ci": _ci(boot),
        "boot_se": sd,
        "z": z,
        "p_value": float(2.0 * stats.norm.sf(abs(z))) if sd > 0 else float("nan"),
    }


def score_test(
    y: np.ndarray,
    preds: dict[str, np.ndarray],
    start_us: np.ndarray,
    n_boot: int = BOOTSTRAP_RESAMPLES,
    seed: int = SEED,
    block_s: int = BLOCK_SECONDS,
) -> tuple[dict, np.ndarray, np.ndarray]:
    """MSE and skill against no change (forecast 0) for each prediction, with
    intervals; returns the results, the resample weights and block codes."""
    codes = _block_codes(start_us, block_s)
    n_blocks = int(codes.max()) + 1
    w = _resample_weights(n_blocks, np.random.default_rng(seed), n_boot)
    count = w @ np.bincount(codes, minlength=n_blocks)
    zero = w @ np.bincount(codes, weights=y * y, minlength=n_blocks) / count
    out = {"mse": {}, "skill": {}, "skill_ci": {}, "mse_boot": {}}
    for k, f in preds.items():
        se = (y - f) ** 2
        boot = w @ np.bincount(codes, weights=se, minlength=n_blocks) / count
        out["mse"][k] = float(se.mean())
        out["skill"][k] = float(1.0 - se.mean() / (y * y).mean())
        out["skill_ci"][k] = _ci(1.0 - boot / zero)
        out["mse_boot"][k] = boot
    return out, w, codes


def skill_interval(
    y: np.ndarray,
    pred: np.ndarray,
    start_us: np.ndarray,
    n_boot: int = BOOTSTRAP_RESAMPLES,
    seed: int = SEED,
) -> list[float]:
    res, _, _ = score_test(y, {"model": pred}, start_us, n_boot, seed)
    return res["skill_ci"]["model"]


def benchmark(
    fit: pd.DataFrame,
    val: pd.DataFrame,
    test: pd.DataFrame,
    h: int,
    n_boot: int = BOOTSTRAP_RESAMPLES,
    seed: int = SEED,
) -> dict:
    """Penalties chosen on (fit, val) only, models refitted on fit + val,
    then scored once on test."""
    lam_r, curve_r = choose_ridge(fit, val)
    lam_l, curve_l = choose_logistic(fit, val)
    both = pd.concat([fit, val], ignore_index=True)
    xb, yb = _matrix(both), both["dp"].to_numpy()
    ridge = ridge_fit(xb, yb, lam_r)
    moved = both[both["dp"] != 0]
    logit = logistic_fit(_matrix(moved), (moved["dp"] > 0).to_numpy(), lam_l)
    ofi_col = f"ofi_{h}s"
    a, b = ols_fit(both[ofi_col].to_numpy(), yb)

    xt, y = _matrix(test), test["dp"].to_numpy()
    ridge_pred = ridge.predict(xt)
    preds = {
        "mid": np.zeros(len(y)),
        "weighted_mid": test["weighted_mid_adj"].to_numpy(),
        "micro_price": test["micro_adj"].to_numpy(),
        "micro_price_all_moves": test["micro_all_moves_adj"].to_numpy(),
        "ofi": a + b * test[ofi_col].to_numpy(),
        "ridge": ridge_pred,
    }
    res, w, codes = score_test(y, preds, test["start_us"].to_numpy(), n_boot, seed)
    boot = res.pop("mse_boot")
    mse_diff = _comparison(
        res["mse"]["ridge"] - res["mse"]["micro_price"],
        boot["ridge"] - boot["micro_price"],
    )

    moved_t = y != 0
    up = (y[moved_t] > 0).astype(float)
    prob = _sigmoid(logit.predict(xt[moved_t]))
    scores = {k: v[moved_t] for k, v in preds.items() if k != "mid"}
    scores["logistic"] = prob
    codes_moved = codes[moved_t]
    auc, auc_ci, auc_boot = {}, {}, {}
    for k, sc in scores.items():
        prep = auc_prepare(sc, up)
        auc[k] = weighted_auc(prep, np.ones(len(up)))
        auc_boot[k] = np.array([weighted_auc(prep, wr[codes_moved]) for wr in w])
        auc_ci[k] = _ci(auc_boot[k])
    auc_diff = _comparison(
        auc["logistic"] - auc["micro_price"],
        auc_boot["logistic"] - auc_boot["micro_price"],
    )
    base_rate = float((moved["dp"] > 0).mean())

    rng = np.random.default_rng(seed)
    base_mse = res["mse"]["ridge"]
    importance = {}
    for j, name in enumerate(FEATURES):
        xp = xt.copy()
        xp[:, j] = rng.permutation(xp[:, j])
        importance[name] = float(((y - ridge.predict(xp)) ** 2).mean() / base_mse - 1)

    return {
        "n_fit": len(fit),
        "n_validation": len(val),
        "n_test": len(test),
        "n_test_moved": int(moved_t.sum()),
        "share_test_outside_state_space": float(test["outside"].mean()),
        "test_dp_var": float(y.var()),
        "test_mean_square": float((y * y).mean()),
        "ridge_lambda": lam_r,
        "ridge_validation_mse": dict(zip(map(str, LAMBDAS), curve_r)),
        "logistic_lambda": lam_l,
        "logistic_validation_log_loss": dict(zip(map(str, LAMBDAS), curve_l)),
        "ridge_coef_standardised": dict(zip(FEATURES, ridge.coef.tolist())),
        "ridge_intercept": ridge.intercept,
        "logistic_coef_standardised": dict(zip(FEATURES, logit.coef.tolist())),
        "logistic_intercept": logit.intercept,
        "ofi_intercept": a,
        "ofi_slope": b,
        **res,
        "auc": auc,
        "auc_ci": auc_ci,
        "logistic_log_loss": log_loss(up, prob),
        "base_rate_log_loss": log_loss(up, np.full(len(up), base_rate)),
        "base_rate_up": base_rate,
        "mse_difference_ridge_minus_micro": mse_diff,
        "auc_difference_logistic_minus_micro": auc_diff,
        "permutation_mse_increase": importance,
    }


# ---------------------------------------------------------------------------
# Real data
# ---------------------------------------------------------------------------


def _tables(days, fitted: Fitted, processed: Path) -> dict[int, pd.DataFrame]:
    parts: dict[int, list[pd.DataFrame]] = {h: [] for h in HORIZONS}
    for d in days:
        t = _load(processed, d)[0]
        rs = row_state(t, fitted)
        for h in HORIZONS:
            parts[h].append(feature_table(t, rs, fitted, h))
    return {h: pd.concat(p, ignore_index=True) for h, p in parts.items()}


def analyse(processed: Path) -> dict:
    fitted = fit_micro([_load(processed, d)[0] for d in FIT_DAYS])
    fit = _tables(FIT_DAYS, fitted, processed)
    val = _tables(VALIDATION_DAYS, fitted, processed)
    test = _tables(TEST_DAYS, fitted, processed)
    result: dict = {
        "fit_days": FIT_DAYS,
        "validation_days": list(VALIDATION_DAYS),
        "test_days": TEST_DAYS,
        "features": list(FEATURES),
        "lambdas": list(LAMBDAS),
        "lookback_s": LOOKBACK_S,
        "micro_price_g_star": fitted.micro.g_star.tolist(),
        "micro_price_all_moves_g_star": fitted.micro_all.g_star.tolist(),
        "horizons": {},
    }
    for h in HORIZONS:
        result["horizons"][str(h)] = benchmark(fit[h], val[h], test[h], h)
    decide(result["horizons"])
    return result


COMPARISONS = (
    "mse_difference_ridge_minus_micro",
    "auc_difference_logistic_minus_micro",
)


def decide(horizons: dict) -> None:
    """Holm's correction over every comparison at every horizon; a comparison
    favours the model if rejected and the difference is in its favour (lower
    MSE, higher AUC)."""
    keys = [(h, k) for h in horizons for k in COMPARISONS]
    rejected = holm([horizons[h][k]["p_value"] for h, k in keys])
    for (h, k), rej in zip(keys, rejected):
        c = horizons[h][k]
        c["holm_reject"] = bool(rej)
        better = c["mean"] < 0 if k.startswith("mse") else c["mean"] > 0
        c["favours_model"] = bool(rej and better)


# ---------------------------------------------------------------------------
# Checks on simulated data
# ---------------------------------------------------------------------------


def _mean_within(est: np.ndarray, true: np.ndarray) -> tuple[bool, list[float]]:
    m = est.mean(axis=0)
    tol = 3.0 * est.std(axis=0, ddof=1) / np.sqrt(len(est))
    return bool(np.all(np.abs(m - true) < tol)), m.tolist()


def recovery(reps: int = 50, seed: int = SEED) -> dict:
    rng = np.random.default_rng(seed)
    n, p = 20_000, 5
    b_lin = np.array([0.5, -0.3, 0.2, 0.0, 0.1])
    b_log = np.array([0.8, -0.5, 0.3, 0.0, 0.2])
    lin, logi = [], []
    for _ in range(reps):
        x = rng.normal(size=(n, p)) * np.array([1.0, 2.0, 0.5, 1.0, 3.0])
        y = 0.2 + x @ b_lin + rng.normal(size=n)
        lin.append(ridge_fit(x, y, 0.0).raw_coef())
        prob = _sigmoid(-0.1 + x @ b_log)
        logi.append(logistic_fit(x, rng.random(n) < prob, 0.0).raw_coef())
    lin_ok, lin_mean = _mean_within(np.array(lin), b_lin)
    log_ok, log_mean = _mean_within(np.array(logi), b_log)

    # Pure-noise target: penalty chosen on validation, refit, test skill.
    above, contains, below = 0, 0, 0
    m, q = 6_000, len(FEATURES)
    for _ in range(reps):
        frames = []
        for k in range(3):
            x = rng.normal(size=(m, q))
            df = pd.DataFrame(x, columns=list(FEATURES))
            df["dp"] = rng.normal(size=m)
            df["start_us"] = (np.arange(m) * 10 + k * 10 * m) * US
            frames.append(df)
        fit, val, test = frames
        lam, _ = choose_ridge(fit, val)
        both = pd.concat([fit, val], ignore_index=True)
        model = ridge_fit(_matrix(both), both["dp"].to_numpy(), lam)
        lo, hi = skill_interval(
            test["dp"].to_numpy(),
            model.predict(_matrix(test)),
            test["start_us"].to_numpy(),
            n_boot=500,
        )
        above += lo > 0
        below += hi < 0
        contains += lo <= 0 <= hi
    return {
        "replications": reps,
        "linear": {"true": b_lin.tolist(), "mean": lin_mean, "unbiased": lin_ok},
        "logistic": {"true": b_log.tolist(), "mean": log_mean, "unbiased": log_ok},
        "noise_target": {
            "skill_interval_above_0": int(above),
            "skill_interval_contains_0": int(contains),
            "skill_interval_below_0": int(below),
            "false_wins_at_most_5": bool(above <= 5),
        },
    }


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def _round(o):
    if isinstance(o, dict):
        return {k: _round(v) for k, v in o.items()}
    if isinstance(o, (list, tuple)):
        return [_round(v) for v in o]
    if isinstance(o, (bool, np.bool_)):
        return bool(o)
    if isinstance(o, (np.integer,)):
        return int(o)
    if isinstance(o, (float, np.floating)):
        v = float(o)
        return None if not np.isfinite(v) else float(f"{v:.6g}")
    return o


# The fitted models themselves stay out of the result file: the data's licence covers derived
# statistics, not trained models.
FITTED_MODEL = (
    "ridge_coef_standardised",
    "ridge_intercept",
    "logistic_coef_standardised",
    "logistic_intercept",
)


def without_models(res: dict) -> dict:
    horizons = {
        h: {k: v for k, v in r.items() if k not in FITTED_MODEL}
        for h, r in res["horizons"].items()
    }
    return res | {"horizons": horizons}


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--processed", type=Path)
    ap.add_argument("--recovery", action="store_true")
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    if args.recovery:
        res = recovery()
    elif args.processed is not None:
        res = without_models(analyse(args.processed))
    else:
        ap.error("give --processed or --recovery")
    text = json.dumps(_round(res), indent=2, sort_keys=True) + "\n"
    print(text, end="")
    args.out.write_text(text, encoding="utf-8")


if __name__ == "__main__":
    main()
