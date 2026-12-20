"""Signal research with control of the whole search.

Every trial (a signal at a horizon) is evaluated out of fold with purged and
embargoed folds, recorded in a registry, and corrected for the number of
trials: Holm and Benjamini-Hochberg over the predictive tests, and, for the
strategy built from the best trial, the deflated Sharpe ratio (Bailey and
López de Prado, 2014) and the probability of backtest overfitting by
combinatorially symmetric cross-validation (Bailey, Borwein, López de Prado
and Zhu, 2015).

Folds. Samples carry a start time s and a label that ends at s + h. For a
test fold whose labels cover [a, b], a training sample is purged if its label
interval [s, s + h] meets [a, b], and embargoed if its start lies in
(b, b + embargo]. Results are statements about prediction under the stated
costs, not claims that any strategy is profitable.

    python -m sentinel_analysis.empirical.signals \
        --processed data/processed/tardis/deribit --out signals.json
    python -m sentinel_analysis.empirical.signals --checks --out checks.json
"""

from __future__ import annotations

import math
from dataclasses import dataclass, field
from itertools import combinations

import numpy as np
from scipy import stats

EULER_MASCHERONI = 0.5772156649
BLOCK_US = 1_800 * 1_000_000
EMBARGO_US = 60 * 1_000_000


# ---------------------------------------------------------------------------
# Folds
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Fold:
    train: np.ndarray  # indices
    test: np.ndarray


def purged_train(
    start_us: np.ndarray,
    label_us: int,
    candidates: np.ndarray,
    test: np.ndarray,
    embargo_us: int = EMBARGO_US,
) -> np.ndarray:
    """The candidates left after purging and embargo against `test`.

    `test` is split into runs of consecutive indices (samples are in time
    order). For a run whose labels cover [a, b] (a its first start, b its
    last label end), a candidate is purged if its label [s, s + h] meets
    [a, b], and embargoed if s lies in (b, b + embargo]."""
    if len(test) == 0:
        return candidates
    test = np.sort(test)
    breaks = np.nonzero(np.diff(test) != 1)[0]
    firsts = np.r_[test[0], test[breaks + 1]]
    lasts = np.r_[test[breaks], test[-1]]
    a = start_us[firsts]
    b = start_us[lasts] + label_us
    s = start_us[candidates]
    # The run with the latest first start at or before s + h: the only run
    # whose interval or embargo can reach s, as runs are disjoint in time.
    k = np.searchsorted(a, s + label_us, side="right") - 1
    ok = k >= 0
    kk = np.maximum(k, 0)
    meets = ok & (s <= b[kk]) & (s + label_us >= a[kk])
    embargoed = ok & (s > b[kk]) & (s <= b[kk] + embargo_us)
    return candidates[~(meets | embargoed)]


def kfold(
    start_us: np.ndarray,
    groups: np.ndarray,
    label_us: int,
    embargo_us: int = EMBARGO_US,
    walk_forward: bool = False,
) -> list[Fold]:
    """One fold per group (groups are contiguous in time and numbered in
    time order). Each test fold's training set is every other group (or,
    walking forward, every earlier group), purged and embargoed."""
    idx = np.arange(len(start_us))
    folds = []
    for g in np.unique(groups):
        test = idx[groups == g]
        others = idx[(groups < g) if walk_forward else (groups != g)]
        if walk_forward and len(others) == 0:
            continue
        folds.append(Fold(purged_train(start_us, label_us, others, test, embargo_us), test))
    return folds


# ---------------------------------------------------------------------------
# Registry and corrections
# ---------------------------------------------------------------------------


@dataclass
class Registry:
    """Every trial evaluated, in order."""

    trials: list[dict] = field(default_factory=list)

    def add(self, family: str, **record) -> dict:
        r = {"family": family, "index": len(self.trials), **record}
        self.trials.append(r)
        return r

    def family(self, family: str) -> list[dict]:
        return [t for t in self.trials if t["family"] == family]

    def count(self, family: str) -> int:
        return len(self.family(family))


def holm_reject(p: np.ndarray, alpha: float = 0.05) -> np.ndarray:
    """Holm's step-down rejections."""
    p = np.asarray(p, dtype=float)
    m = len(p)
    order = np.argsort(p, kind="stable")
    reject = np.zeros(m, dtype=bool)
    for k, i in enumerate(order):
        if p[i] > alpha / (m - k):
            break
        reject[i] = True
    return reject


def bh_reject(p: np.ndarray, q: float = 0.05) -> np.ndarray:
    """Benjamini-Hochberg step-up rejections."""
    p = np.asarray(p, dtype=float)
    m = len(p)
    order = np.argsort(p, kind="stable")
    below = p[order] <= q * np.arange(1, m + 1) / m
    reject = np.zeros(m, dtype=bool)
    if below.any():
        k = int(np.nonzero(below)[0].max())
        reject[order[: k + 1]] = True
    return reject


# ---------------------------------------------------------------------------
# Deflated Sharpe ratio
# ---------------------------------------------------------------------------


def expected_max_sharpe(n_trials: int, variance: float, mean: float = 0.0) -> float:
    """Expected maximum of `n_trials` independent Sharpe ratios with this
    mean and variance (the paper's Eq. 1 and Snippet 1)."""
    if n_trials < 2:
        return mean
    z = (1 - EULER_MASCHERONI) * stats.norm.ppf(
        1 - 1 / n_trials
    ) + EULER_MASCHERONI * stats.norm.ppf(1 - 1 / (n_trials * math.e))
    return mean + math.sqrt(variance) * z


def probabilistic_sharpe(
    sharpe: float, threshold: float, n_obs: int, skew: float, kurtosis: float
) -> float:
    """P(true Sharpe ratio > threshold), Sharpe ratios per observation,
    `kurtosis` raw (3 for normal returns)."""
    den = 1 - skew * sharpe + (kurtosis - 1) / 4 * sharpe * sharpe
    if den <= 0:
        return float("nan")
    return float(stats.norm.cdf((sharpe - threshold) * math.sqrt(n_obs - 1) / math.sqrt(den)))


def deflated_sharpe(
    sharpe: float,
    n_trials: int,
    trial_variance: float,
    n_obs: int,
    skew: float,
    kurtosis: float,
) -> float:
    """The deflated Sharpe ratio (the paper's Eq. 2)."""
    return probabilistic_sharpe(
        sharpe, expected_max_sharpe(n_trials, trial_variance), n_obs, skew, kurtosis
    )


def sharpe_moments(x: np.ndarray) -> tuple[float, float, float]:
    """Per-observation Sharpe ratio, skewness and raw kurtosis."""
    x = np.asarray(x, dtype=float)
    sd = x.std(ddof=1)
    if not np.isfinite(sd) or sd == 0:
        return 0.0, 0.0, 3.0
    return (
        float(x.mean() / sd),
        float(stats.skew(x)),
        float(stats.kurtosis(x, fisher=False)),
    )


# ---------------------------------------------------------------------------
# Probability of backtest overfitting
# ---------------------------------------------------------------------------


def _block_sharpe(m: np.ndarray) -> np.ndarray:
    sd = m.std(axis=0, ddof=1)
    with np.errstate(divide="ignore", invalid="ignore"):
        out = m.mean(axis=0) / sd
    return np.where(sd > 0, out, 0.0)


def pbo(m: np.ndarray, s: int = 16) -> dict:
    """Probability of backtest overfitting by CSCV (the paper's Algorithm
    2.3), with the Sharpe ratio as the performance statistic.

    `m` is T × N (rows in time order, one column per trial); rows are
    trimmed from the end to a multiple of `s`."""
    if s % 2:
        raise ValueError("s must be even")
    t, n = m.shape
    rows = (t // s) * s
    if rows == 0 or n < 2:
        raise ValueError("too few rows or trials")
    parts = np.split(m[:rows], s)
    logits = []
    for chosen in combinations(range(s), s // 2):
        rest = [i for i in range(s) if i not in chosen]
        train = np.vstack([parts[i] for i in chosen])
        test = np.vstack([parts[i] for i in rest])
        best = int(np.argmax(_block_sharpe(train)))
        oos = _block_sharpe(test)
        # Rank 1 = worst, N = best; ties take the average rank.
        rank = stats.rankdata(oos)[best]
        w = rank / (n + 1)
        logits.append(math.log(w / (1 - w)))
    lam = np.asarray(logits)
    return {
        "combinations": len(lam),
        "pbo": float(np.mean(lam <= 0)),
        "logit_median": float(np.median(lam)),
        "rows": rows,
        "s": s,
    }


# ---------------------------------------------------------------------------
# Trials: out-of-fold forecasts, information coefficients
# ---------------------------------------------------------------------------


def out_of_fold(x: np.ndarray, y: np.ndarray, folds: list[Fold]) -> np.ndarray:
    """β̂·x on each test fold, β̂ by least squares through the origin on the
    fold's purged training set (NaN outside every test fold)."""
    out = np.full(len(x), np.nan)
    for f in folds:
        xt = x[f.train]
        den = float(xt @ xt)
        beta = float(xt @ y[f.train]) / den if den > 0 else 0.0
        out[f.test] = beta * x[f.test]
    return out


def pooled_ic(
    forecast: np.ndarray,
    y: np.ndarray,
    blocks: np.ndarray,
    resamples: int = 2_000,
    seed: int = 70,
) -> dict:
    """Spearman correlation of forecast and outcome over every sample with
    a forecast, its standard error by a bootstrap over blocks (the block
    sums of the rank products are resampled), and the one-sided normal
    p-value of a positive correlation."""
    ok = np.isfinite(forecast)
    f, v, b = forecast[ok], y[ok], blocks[ok]
    n = len(f)
    if n < 3 or np.ptp(f) == 0 or np.ptp(v) == 0:
        return {"ic": 0.0, "se": float("nan"), "z": 0.0, "p": 1.0, "blocks": 0, "n": int(n)}
    rf = stats.rankdata(f)
    rv = stats.rankdata(v)
    _, code = np.unique(b, return_inverse=True)
    k = int(code.max()) + 1
    cols = np.zeros((k, 6))
    for j, col in enumerate((np.ones(n), rf, rv, rf * rf, rv * rv, rf * rv)):
        np.add.at(cols[:, j], code, col)

    def corr(sums: np.ndarray) -> np.ndarray:
        m, sf, sv, sff, svv, sfv = (sums[..., j] for j in range(6))
        cov = sfv / m - (sf / m) * (sv / m)
        var_f = sff / m - (sf / m) ** 2
        var_v = svv / m - (sv / m) ** 2
        return cov / np.sqrt(var_f * var_v)

    ic = float(corr(cols.sum(axis=0)))
    rng = np.random.default_rng(seed)
    idx = rng.integers(0, k, size=(resamples, k))
    boot = corr(cols[idx].sum(axis=1))
    se = float(np.nanstd(boot, ddof=1))
    z = ic / se if se > 0 else 0.0
    return {"ic": ic, "se": se, "z": z, "p": float(stats.norm.sf(z)), "blocks": k, "n": int(n)}


# ---------------------------------------------------------------------------
# Cost model and strategy
# ---------------------------------------------------------------------------


def strategy(
    forecast: np.ndarray,
    dp: np.ndarray,
    start_us: np.ndarray,
    h: int,
    spread: np.ndarray,
    bid_size: np.ndarray,
    ask_size: np.ndarray,
) -> dict:
    """Positions every h seconds (starts on multiples of h), sign of the
    forecast, held h seconds. A position is closed when the next start is
    not h seconds later. Cost: half the spread at the position's start per
    lot changed (the spread at a close is taken from the same start).
    Returns per-position arrays."""
    sec = start_us // 1_000_000
    take = np.isfinite(forecast) & (sec % h == 0)
    s, f, y = start_us[take], forecast[take], dp[take]
    half = spread[take] / 2.0
    bsz, asz = bid_size[take], ask_size[take]
    pos = np.sign(f)
    n = len(pos)
    # cont[k]: the position started at s[k] runs on into the one at s[k + 1].
    cont = np.zeros(n, dtype=bool)
    if n > 1:
        cont[:-1] = s[1:] - s[:-1] == h * 1_000_000
    prev = np.zeros(n)
    prev[1:] = np.where(cont[:-1], pos[:-1], 0.0)
    change = np.abs(pos - prev)
    close = np.where(cont, 0.0, np.abs(pos))
    cost = half * (change + close)
    gross = pos * y
    bought = pos - prev > 0
    capacity = np.where(bought, asz, bsz)[change > 0]
    return {
        "start_us": s,
        "position": pos,
        "gross": gross,
        "cost": cost,
        "net": gross - cost,
        "turnover": float((change + close).mean()) if n else 0.0,
        "capacity_median_lots": float(np.median(capacity)) if len(capacity) else 0.0,
    }


def block_sums(values: np.ndarray, start_us: np.ndarray, index: np.ndarray) -> np.ndarray:
    """Sum of `values` in each 30-minute block of `index` (0 where none)."""
    b = start_us // BLOCK_US
    pos = np.searchsorted(index, b)
    out = np.zeros(len(index))
    ok = (pos < len(index)) & (index[np.minimum(pos, len(index) - 1)] == b)
    np.add.at(out, pos[ok], values[ok])
    return out


# ---------------------------------------------------------------------------
# Real data
# ---------------------------------------------------------------------------

DAY_US = 86_400 * 1_000_000


def _features():
    from .prediction import FEATURES

    return FEATURES


def evaluate(train, test, h: int, registry: Registry) -> dict:
    """Every feature at horizon h: out-of-fold forecasts on the training
    days (one fold per day, purged and embargoed), their block ICs and the
    strategy's net P&L by block; then each feature refitted on all
    training days and scored on the test days (a second look)."""
    s_tr = train["start_us"].to_numpy(np.int64)
    y_tr = train["dp"].to_numpy(float)
    folds = kfold(s_tr, s_tr // DAY_US, h * 1_000_000)
    blocks_tr = s_tr // BLOCK_US
    s_te = test["start_us"].to_numpy(np.int64)
    y_te = test["dp"].to_numpy(float)
    blocks_te = s_te // BLOCK_US
    out = {}
    for name in _features():
        x_tr = train[name].to_numpy(float)
        oof = out_of_fold(x_tr, y_tr, folds)
        tr = pooled_ic(oof, y_tr, blocks_tr)
        st = strategy(oof, y_tr, s_tr, h, train["spread_ticks"].to_numpy(float),
                      np.expm1(train["log_bid_size"].to_numpy(float)),
                      np.expm1(train["log_ask_size"].to_numpy(float)))
        den = float(x_tr @ x_tr)
        beta = float(x_tr @ y_tr) / den if den > 0 else 0.0
        fc_te = beta * test[name].to_numpy(float)
        te = pooled_ic(fc_te, y_te, blocks_te)
        st_te = strategy(fc_te, y_te, s_te, h, test["spread_ticks"].to_numpy(float),
                         np.expm1(test["log_bid_size"].to_numpy(float)),
                         np.expm1(test["log_ask_size"].to_numpy(float)))
        rec = registry.add("predictive", signal=name, horizon=h, train=tr, test_second_look=te)
        out[name] = {"record": rec, "strategy_train": st, "strategy_test": st_te}
    return out


def analyse(processed) -> dict:
    from pathlib import Path

    from .microstructure import TEST_DAYS, TRAIN_DAYS
    from .prediction import FIT_DAYS, HORIZONS, _load, _tables, fit_micro

    processed = Path(processed)
    fitted = fit_micro([_load(processed, d)[0] for d in FIT_DAYS])
    train = _tables(TRAIN_DAYS, fitted, processed)
    test = _tables(TEST_DAYS, fitted, processed)
    reg = Registry()
    per_h = {h: evaluate(train[h], test[h], h, reg) for h in HORIZONS}
    trials = reg.family("predictive")
    p = np.array([t["train"]["p"] for t in trials])
    holm = holm_reject(p)
    bh = bh_reject(p)
    for t, a, b in zip(trials, holm, bh):
        t["holm"] = bool(a)
        t["bh"] = bool(b)
    # Strategy level: net P&L by 30-minute block on the training days.
    keys = [(h, name) for h in HORIZONS for name in _features()]
    idx_tr = np.unique(np.concatenate([per_h[h][n]["strategy_train"]["start_us"] // BLOCK_US for h, n in keys]))
    idx_te = np.unique(np.concatenate([per_h[h][n]["strategy_test"]["start_us"] // BLOCK_US for h, n in keys]))
    m_tr = np.column_stack([
        block_sums(per_h[h][n]["strategy_train"]["net"], per_h[h][n]["strategy_train"]["start_us"], idx_tr)
        for h, n in keys])
    m_te = np.column_stack([
        block_sums(per_h[h][n]["strategy_test"]["net"], per_h[h][n]["strategy_test"]["start_us"], idx_te)
        for h, n in keys])
    sharpes = _block_sharpe(m_tr)
    best = int(np.argmax(sharpes))
    sr, sk, ku = sharpe_moments(m_tr[:, best])
    dsr = deflated_sharpe(sr, len(keys), float(np.var(sharpes, ddof=1)), m_tr.shape[0], sk, ku)
    sr_te, sk_te, ku_te = sharpe_moments(m_te[:, best])
    strategies = []
    for j, (h, n) in enumerate(keys):
        st, st_te = per_h[h][n]["strategy_train"], per_h[h][n]["strategy_test"]
        strategies.append({
            "signal": n, "horizon": h,
            "train_block_sharpe": float(sharpes[j]),
            "train_net_per_position": float(st["net"].mean()) if len(st["net"]) else 0.0,
            "train_gross_per_position": float(st["gross"].mean()) if len(st["gross"]) else 0.0,
            "train_turnover": st["turnover"],
            "train_capacity_median_lots": st["capacity_median_lots"],
            "test_net_per_position": float(st_te["net"].mean()) if len(st_te["net"]) else 0.0,
            "test_gross_per_position": float(st_te["gross"].mean()) if len(st_te["gross"]) else 0.0,
        })
    return {
        "train_days": list(TRAIN_DAYS),
        "test_days_second_look": list(TEST_DAYS),
        "trials": len(trials),
        "predictive": trials,
        "holm_rejections": int(holm.sum()),
        "bh_rejections": int(bh.sum()),
        "strategies": strategies,
        "selected": {
            "signal": keys[best][1], "horizon": keys[best][0],
            "train_block_sharpe": sr, "skew": sk, "kurtosis": ku,
            "blocks": int(m_tr.shape[0]),
            "trial_sharpe_variance": float(np.var(sharpes, ddof=1)),
            "deflated_sharpe": dsr,
            "test_block_sharpe_second_look": sr_te,
            "test_blocks": int(m_te.shape[0]),
        },
        "pbo": pbo(m_tr, 16),
    }


# ---------------------------------------------------------------------------
# Checks on simulated data
# ---------------------------------------------------------------------------


def _sim_index(n_blocks: int, per_block: int = 1_800) -> np.ndarray:
    """Start times every second over consecutive 30-minute blocks."""
    return np.arange(n_blocks * per_block, dtype=np.int64) * 1_000_000


def check_purging(reps: int = 20, seed: int = 70) -> dict:
    """Labels overlap (60 s changes of a walk, sampled every second); folds
    are 60-second chunks assigned in turn to six folds. The forecaster
    gives each test sample the label of the nearest training sample in
    time: it has skill without purging and embargo, none with them."""
    rng = np.random.default_rng(seed)
    h = 60
    out = []
    for _ in range(reps):
        s = _sim_index(48)
        walk = np.cumsum(rng.standard_normal(len(s) + h))
        y = walk[h:] - walk[:-h]
        groups = (np.arange(len(s)) // 60) % 6
        res = {}
        for purge in (False, True):
            label = h * 1_000_000 if purge else 0
            e = EMBARGO_US if purge else 0
            fc = np.full(len(s), np.nan)
            for f in kfold(s, groups, label, e):
                tr = np.sort(f.train)
                ts = s[tr]
                j = np.clip(np.searchsorted(ts, s[f.test]), 1, len(ts) - 1)
                left, right = ts[j - 1], ts[j]
                near = np.where(s[f.test] - left <= right - s[f.test], j - 1, j)
                fc[f.test] = y[tr[near]]
            res["purged" if purge else "plain"] = pooled_ic(fc, y, s // BLOCK_US, 500)
        out.append(res)
    plain_ok = all(r["plain"]["ic"] > 0.5 for r in out)
    false_wins = sum(r["purged"]["ic"] - 1.96 * r["purged"]["se"] > 0 for r in out)
    purged_ok = false_wins <= 2
    return {"reps": reps, "plain_ic": [r["plain"]["ic"] for r in out],
            "purged_ic": [r["purged"]["ic"] for r in out],
            "purged_se": [r["purged"]["se"] for r in out], "false_wins": int(false_wins),
            "purged_outside": int(sum(abs(r["purged"]["ic"]) > 1.96 * r["purged"]["se"] for r in out)),
            "passed": bool(plain_ok and purged_ok)}


def _null_pvalues(rng, n_signals: int, n_blocks: int, true_ic: float, n_true: int) -> np.ndarray:
    per = 1_800
    n = n_blocks * per
    e = rng.standard_normal(n)
    y = np.empty(n)
    y[0] = e[0]
    for i in range(1, n):
        y[i] = 0.5 * y[i - 1] + e[i]
    blocks = np.repeat(np.arange(n_blocks), per)
    ps = []
    for k in range(n_signals):
        noise = rng.standard_normal(n)
        x = true_ic * y / y.std() + math.sqrt(1 - true_ic**2) * noise if k < n_true else noise
        ps.append(pooled_ic(x, y, blocks, 500)["p"])
    return np.asarray(ps)


def check_false_discoveries(reps: int = 200, seed: int = 71) -> dict:
    rng = np.random.default_rng(seed)
    any_bh = any_holm = 0
    fdp, power = [], []
    for _ in range(reps):
        p = _null_pvalues(rng, 40, 48, 0.0, 0)
        any_bh += bool(bh_reject(p).any())
        any_holm += bool(holm_reject(p).any())
        p = _null_pvalues(rng, 40, 48, 0.05, 4)
        r = bh_reject(p)
        fdp.append(r[4:].sum() / max(r.sum(), 1))
        power.append(r[:4].all())
    limit = 0.05 + 2 * math.sqrt(0.05 * 0.95 / reps)
    res = {
        "reps": reps, "limit": limit,
        "null_share_any_bh": any_bh / reps, "null_share_any_holm": any_holm / reps,
        "mixed_mean_fdp_bh": float(np.mean(fdp)), "mixed_share_all_true_found": float(np.mean(power)),
    }
    res["passed"] = bool(res["null_share_any_bh"] <= limit and res["null_share_any_holm"] <= limit
                         and res["mixed_mean_fdp_bh"] <= limit and res["mixed_share_all_true_found"] > 0.5)
    return res


def check_deflated_sharpe() -> dict:
    sr = 2.5 / math.sqrt(250)
    v = 0.5 / 250
    a = deflated_sharpe(sr, 100, v, 1250, -3, 10)
    b = deflated_sharpe(sr, 46, v, 1250, -3, 10)
    c = deflated_sharpe(sr, 88, v, 1250, 0, 3)
    return {"n100": a, "n46": b, "normal_n88": c,
            "passed": bool(round(a, 2) == 0.90 and abs(b - 0.9505) < 5e-4 and abs(c - 0.95) < 2e-3)}


def check_pbo(reps: int = 100, seed: int = 72) -> dict:
    rng = np.random.default_rng(seed)
    noise, edge = [], []
    for _ in range(reps):
        m = rng.standard_normal((512, 20))
        noise.append(pbo(m, 16)["pbo"])
        m = rng.standard_normal((512, 20))
        m[:, 0] += 0.3
        edge.append(pbo(m, 16)["pbo"])
    res = {"reps": reps, "noise_mean_pbo": float(np.mean(noise)), "edge_mean_pbo": float(np.mean(edge))}
    res["passed"] = bool(0.40 <= res["noise_mean_pbo"] <= 0.60 and res["edge_mean_pbo"] < 0.10)
    return res


def checks(reps_pbo: int = 100) -> dict:
    out = {
        "purging": check_purging(),
        "false_discoveries": check_false_discoveries(),
        "deflated_sharpe": check_deflated_sharpe(),
        "pbo": check_pbo(reps_pbo),
    }
    out["passed"] = all(v["passed"] for v in out.values())
    return out


def _round(o):
    if isinstance(o, float):
        return round(o, 6) if math.isfinite(o) else None
    if isinstance(o, dict):
        return {k: _round(v) for k, v in o.items()}
    if isinstance(o, (list, tuple)):
        return [_round(v) for v in o]
    if isinstance(o, np.generic):
        return _round(o.item())
    return o


def main(argv=None) -> None:
    import argparse
    import json

    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--processed")
    ap.add_argument("--checks", action="store_true")
    ap.add_argument("--out", required=True)
    a = ap.parse_args(argv)
    res = checks() if a.checks else analyse(a.processed)
    with open(a.out, "w", encoding="utf-8", newline="\n") as f:
        json.dump(_round(res), f, indent=1, sort_keys=True)
        f.write("\n")
    print("passed" if res.get("passed", True) else "FAILED")


if __name__ == "__main__":
    main()
