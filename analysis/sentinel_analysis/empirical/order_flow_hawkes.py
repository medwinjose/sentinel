"""Multivariate Hawkes model of aggressive order flow on the Deribit BTC-PERPETUAL days, with a
baseline that varies by clock hour and kernels on fixed timescales.

Events are the aggressive orders of ``sentinel_analysis.data.l2_pipeline`` (two types: buy and
sell), on the exchange clock (whole milliseconds, each event moved by an independent uniform
draw inside its millisecond). Each segment of the rebuilt book is a window of uninterrupted
data; history is reset at its start and its first 300 s only feed the history. Kernel masses
are estimated on timescales of 0.01, 0.1, 1, 10 and 100 s; the baseline is one rate per day
(B0), a day level times an hourly shape (B1), or one rate per day and hour (B2). The training
days are the first six, the test days the last six. Intervals are block-bootstrap percentiles
over 30-minute blocks with a full refit per resample. Estimator checks on simulated data:
``--recovery``.

    python -m sentinel_analysis.empirical.order_flow_hawkes \\
        --processed data/processed/tardis/deribit --out docs/evidence/hawkes.json
    python -m sentinel_analysis.empirical.order_flow_hawkes \\
        --recovery docs/evidence/hawkes-recovery.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
import time
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import stats

from sentinel_analysis.empirical.microstructure import TEST_DAYS, TRAIN_DAYS, holm
from sentinel_analysis.hawkes.multivariate import (
    TIMESCALES,
    Window,
    block_weights,
    branching_ratio,
    build_sample,
    fit,
    loglik_given_kernel,
    rescaled_residuals,
    simulate,
    spread,
    to_millisecond_events,
)

DAYS = TRAIN_DAYS + TEST_DAYS
ORIGIN_US = 1_764_547_200_000_000  # 2025-12-01 00:00 UTC
SEED = 40
SECOND_SEED = 41
BURN_IN = 300.0
BLOCK = 1800.0
MIN_PIECE = 60.0
BOOT_MAIN = 1000
BOOT_OTHER = 200
TYPES = ("buy", "sell")
TOUCH_TYPES = ("buy", "sell", "bid_add", "ask_add", "bid_cancel", "ask_cancel")
AMBIGUOUS_LIMIT = 0.10
MATCH_WINDOW_US = 20_000
TOUCH_CAP = 6_000_000
# The six-type model is fitted once, without bootstrap refits of N and ρ: one fit of its
# 660 parameters on 4.8 M events takes most of an hour on one laptop (measured).
TOUCH_MAXITER = 40_000  # the 5,000 default stopped this fit before convergence
TOUCH_TEST_DAYS = ["2026-06-01", "2026-07-01", "2026-08-01"]
BETAS = 1.0 / np.asarray(TIMESCALES)


# ---------------------------------------------------------------------------
# Windows from the processed files
# ---------------------------------------------------------------------------


def _segment_windows(book: pd.DataFrame, clock: str) -> pd.DataFrame:
    col = "ts_us" if clock == "exchange" else "local_ts_us"
    g = book.groupby("segment")[col]
    return pd.DataFrame({"first": g.min(), "last": g.max()})


def day_windows(
    book: pd.DataFrame,
    events: pd.DataFrame,
    day_index: int,
    clock: str = "exchange",
    seed: int = SEED,
    types: tuple[np.ndarray, np.ndarray] | None = None,
) -> list[Window]:
    """One window per segment, in seconds from 2025-12-01 00:00 UTC. Exchange clock: whole
    milliseconds spread uniformly over the millisecond; receive clock: microseconds spread
    over the microsecond. `types` = (times in µs, type codes) replaces the aggressive orders
    (used for the six-type extension)."""
    if clock not in ("exchange", "receive"):
        raise ValueError(clock)
    res = 1e-3 if clock == "exchange" else 1e-6
    unit = 1000 if clock == "exchange" else 1
    rng = np.random.default_rng([seed, day_index, 0 if clock == "exchange" else 1])
    if types is None:
        col = "ts_us" if clock == "exchange" else "local_ts_us"
        ts = events[col].to_numpy(np.int64)
        ty = np.where(events["side"].to_numpy() == "buy", 0, 1)
        seg = events["segment"].to_numpy(np.int64)
    else:
        ts, ty, seg = types
    out = []
    for s, (first, last) in _segment_windows(book, clock).iterrows():
        m = (seg == s) & (ts >= first) & (ts <= last)
        ticks = (ts[m] - ORIGIN_US) // unit
        t, y = spread(ticks, ty[m], rng, res)
        start = (first - ORIGIN_US) / 1e6
        end = (last - ORIGIN_US) / 1e6 + res
        out.append(Window(start, end, t, y))
    return out


def load_day(processed: Path, day: str) -> tuple[pd.DataFrame, pd.DataFrame]:
    book = pd.read_parquet(processed / f"book_top_{day}.parquet")
    events = pd.read_parquet(processed / f"trade_events_{day}.parquet")
    return book, events


# ---------------------------------------------------------------------------
# Fits with bootstrap intervals
# ---------------------------------------------------------------------------

_W: dict = {}


def _init(sample, rung, model, x0):
    _W.update(sample=sample, rung=rung, model=model, x0=x0)


def _refit(weights: np.ndarray) -> list[tuple]:
    out = []
    for w in weights:
        f = fit(_W["sample"], _W["rung"], _W["model"], piece_w=w, x0=_W["x0"])
        out.append((f.rho, f.N, f.A, _endogenous(_W["sample"], f, w), f.converged))
    return out


def _endogenous(sample, f, w=None) -> float:
    """Share of events not explained by the baseline: 1 − ∫μ / events (weighted)."""
    w = np.ones(sample.n_pieces) if w is None else w
    base = float(np.sum(f.mu[:, sample.piece_bin] * sample.piece_len * w))
    n = float(
        np.einsum(
            "p,p->",
            np.bincount(sample.ev_piece, minlength=sample.n_pieces).astype(np.float64),
            w,
        )
    )
    return 1.0 - base / n


def _ci(x) -> list[float]:
    lo, hi = np.nanpercentile(np.asarray(x, dtype=np.float64), [2.5, 97.5], axis=0)
    return (
        [np.round(lo, 6).tolist(), np.round(hi, 6).tolist()]
        if np.ndim(lo)
        else [round(float(lo), 6), round(float(hi), 6)]
    )


def summary(sample, f) -> dict:
    secs = float(sample.piece_len.sum())
    return {
        "rung": f.rung,
        "model": f.model,
        "loglik": round(f.loglik, 4),
        "n_events": round(f.n_events),
        "n_params": f.n_params,
        "bic": round(f.bic, 4),
        "converged": f.converged,
        "proj_grad": float(f"{f.proj_grad:.3e}"),
        "rho": round(f.rho, 6),
        "N": np.round(f.N, 6).tolist(),
        "mass": np.round(f.A, 6).tolist(),
        "endogenous_share": round(_endogenous(sample, f), 6),
        "mean_baseline": [
            round(float(np.sum(f.mu[i, sample.piece_bin] * sample.piece_len) / secs), 6)
            for i in range(sample.d)
        ],
    }


def fit_with_ci(
    sample, rung, model, n_boot, seed=SEED, workers=1, x0=None
) -> tuple[object, dict]:
    """Fit and block-bootstrap intervals (percentiles of refits on resampled blocks)."""
    f = fit(sample, rung, model, x0=x0)
    out = summary(sample, f)
    if n_boot:
        W = block_weights(sample, n_boot, seed)
        chunks = np.array_split(W, max(1, min(len(W), workers * 4)))
        if workers > 1:
            with ProcessPoolExecutor(
                workers, initializer=_init, initargs=(sample, rung, model, f.x)
            ) as ex:
                res = [r for part in ex.map(_refit, chunks) for r in part]
        else:
            _init(sample, rung, model, f.x)
            res = [r for part in map(_refit, chunks) for r in part]
        out["ci"] = {
            "resamples": n_boot,
            "not_converged": int(sum(not r[4] for r in res)),
            "rho": _ci([r[0] for r in res]),
            "N": _ci(np.stack([r[1] for r in res])),
            "mass": _ci(np.stack([r[2] for r in res])),
            "endogenous_share": _ci([r[3] for r in res]),
        }
    return f, out


def fit_ladder_b1(sample, model, b0_fit) -> tuple[object, dict]:
    """B1 is not concave: start from the B0 solution and from the default start, keep the
    better (both log-likelihoods reported)."""
    d = sample.d
    from sentinel_analysis.hawkes.multivariate import Baseline, kernel_mask

    base = Baseline(sample, "B1")
    nb0 = Baseline(sample, "B0").size
    x_b0 = (
        np.concatenate([b0_fit.x[:nb0], np.ones(d * base.n_hour), b0_fit.x[nb0:]])
        if kernel_mask(d, sample.K, model).any()
        else np.concatenate([b0_fit.x[:nb0], np.ones(d * base.n_hour)])
    )
    a = fit(sample, "B1", model, x0=x_b0)
    b = fit(sample, "B1", model)
    best = a if a.loglik >= b.loglik else b
    return best, {"from_b0": round(a.loglik, 4), "default_start": round(b.loglik, 4)}


# ---------------------------------------------------------------------------
# Out-of-sample comparison and goodness of fit
# ---------------------------------------------------------------------------


def oos_difference(sample, fa, fb, n_boot=BOOT_MAIN, seed=SEED) -> dict:
    """Per-event log-likelihood of fb minus fa on the same pieces, with a block bootstrap
    of the summed differences (parameters held fixed) and a two-sided p-value."""
    diff = fb.per_piece - fa.per_piece
    n = np.bincount(sample.ev_piece, minlength=sample.n_pieces).astype(np.float64)
    W = block_weights(sample, n_boot, seed)
    boot = np.einsum("bp,p->b", W, diff) / np.einsum("bp,p->b", W, n)
    est = float(diff.sum() / n.sum())
    p = 2.0 * min(np.mean(boot <= 0.0), np.mean(boot >= 0.0))
    return {
        "per_event": round(est, 8),
        "ci": _ci(boot),
        "p_two_sided": round(min(1.0, float(p)), 6),
    }


def gof(windows, sample, f) -> dict:
    out = {}
    for i, r in enumerate(rescaled_residuals(windows, sample, f, BURN_IN)):
        ks = stats.kstest(r, "expon")
        ac = float(np.corrcoef(r[:-1], r[1:])[0, 1]) if len(r) > 2 else float("nan")
        out[TYPES[i] if sample.d == 2 else str(i)] = {
            "n": len(r),
            "mean": round(float(r.mean()), 6),
            "ks_d": round(float(ks.statistic), 6),
            "lag1_autocorrelation": round(ac, 6),
        }
    return out


# ---------------------------------------------------------------------------
# Free timescales (check)
# ---------------------------------------------------------------------------


def free_timescales(windows, rung, grid_fit_ll) -> dict:
    """M2 with two free timescales, started from the best pair of grid timescales."""
    from scipy.optimize import minimize

    cache: dict = {}

    def nll(logtau):
        key = tuple(np.round(logtau, 10))
        if key not in cache:
            betas = np.exp(-np.asarray(logtau))
            s = build_sample(windows, 2, betas, BURN_IN, BLOCK, MIN_PIECE)
            cache[key] = -fit(s, rung, "M2").loglik
        return cache[key]

    pairs = [(a, b) for i, a in enumerate(TIMESCALES) for b in TIMESCALES[i + 1 :]]
    scored = sorted((nll(np.log([a, b])), (a, b)) for a, b in pairs)
    best_pair = scored[0][1]
    res = minimize(
        nll,
        np.log(best_pair),
        method="Nelder-Mead",
        options={"xatol": 1e-3, "fatol": 1e-2, "maxfev": 80},
    )
    taus = np.exp(res.x)
    return {
        "best_grid_pair_s": list(best_pair),
        "best_grid_pair_loglik": round(-scored[0][0], 4),
        "fitted_timescales_s": [round(float(x), 6) for x in sorted(taus)],
        "loglik": round(-float(res.fun), 4),
        "loglik_minus_five_timescale_grid": round(-float(res.fun) - grid_fit_ll, 4),
        "evaluations": len(cache),
    }


# ---------------------------------------------------------------------------
# Six-type extension: touch additions and cancellations
# ---------------------------------------------------------------------------


def touch_events(book: pd.DataFrame, events: pd.DataFrame) -> tuple[dict, tuple]:
    """Classify touch changes between consecutive rows of a segment (exchange time of the
    later row). Returns counts and (ts_us, type, segment) of additions and cancels."""
    seg = book["segment"].to_numpy(np.int64)
    ts = book["ts_us"].to_numpy(np.int64)
    same = seg[1:] == seg[:-1]
    out_ts, out_ty, out_seg = [], [], []
    counts = {}
    ev_ts = events["ts_us"].to_numpy(np.int64)
    ev_side = events["side"].to_numpy()
    ev_size = events["size"].to_numpy(np.float64)
    for side, px_col, sz_col, hitter, add_code, cancel_code, better in (
        ("bid", "bid_px", "bid_sz", "sell", 2, 4, 1.0),
        ("ask", "ask_px", "ask_sz", "buy", 3, 5, -1.0),
    ):
        px = book[px_col].to_numpy(np.float64)
        sz = book[sz_col].to_numpy(np.float64)
        p0, p1, q0, q1 = px[:-1], px[1:], sz[:-1], sz[1:]
        valid = same & np.isfinite(p0) & np.isfinite(p1) & (p0 > 0) & (p1 > 0)
        improve = better * (p1 - p0) > 0
        worse = better * (p1 - p0) < 0
        eq = p1 == p0
        add = valid & (improve | (eq & (q1 > q0)))
        dec = valid & (worse | (eq & (q1 < q0)))
        dec_size = np.where(worse, q0, q0 - q1)
        t_row = ts[1:]
        h = ev_side == hitter
        hts, hsz = ev_ts[h], ev_size[h]
        td = t_row[dec]
        if len(hts):
            pos = np.minimum(np.searchsorted(hts, td, side="left"), len(hts) - 1)
            big = (hts[pos] == td) & (hsz[pos] >= dec_size[dec])
        else:
            big = np.zeros(len(td), dtype=bool)
        lo = np.searchsorted(hts, td - MATCH_WINDOW_US, side="left")
        hi = np.searchsorted(hts, td + MATCH_WINDOW_US, side="right")
        near = hi > lo
        fill = big
        cancel = ~near
        ambiguous = near & ~big
        counts[side] = {
            "additions": int(add.sum()),
            "decreases": int(dec.sum()),
            "fills": int(fill.sum()),
            "cancels": int(cancel.sum()),
            "ambiguous": int(ambiguous.sum()),
        }
        out_ts += [t_row[add], td[cancel]]
        out_ty += [
            np.full(int(add.sum()), add_code),
            np.full(int(cancel.sum()), cancel_code),
        ]
        out_seg += [seg[1:][add], seg[1:][dec][cancel]]
    mo_ty = np.where(ev_side == "buy", 0, 1)
    ts_all = np.concatenate(out_ts + [ev_ts])
    ty_all = np.concatenate(out_ty + [mo_ty])
    seg_all = np.concatenate(out_seg + [events["segment"].to_numpy(np.int64)])
    # whole milliseconds; same type in one millisecond merged
    ms = ts_all // 1000
    key = pd.DataFrame({"ms": ms, "ty": ty_all, "seg": seg_all}).drop_duplicates(
        ["ms", "ty"]
    )
    return counts, (
        key["ms"].to_numpy() * 1000,
        key["ty"].to_numpy(),
        key["seg"].to_numpy(),
    )


def touch_windows(processed, days, seed, cap=None) -> tuple[list[Window], dict]:
    """Six-type windows. Under a cap, every k-th piece is kept, each as a window of its own
    with the 300 s before it (inside its segment) as burn-in."""
    wins, counts = [], {}
    for day in days:
        book, events = load_day(processed, day)
        c, ev = touch_events(book, events)
        counts[day] = c
        wins += day_windows(book, events, DAYS.index(day), "exchange", seed, types=ev)
    total = sum(len(w.times) for w in wins)
    k = 1 if cap is None else max(1, math.ceil(total / cap))
    if k == 1:
        return wins, {"counts": counts, "events": total, "every_kth_piece": 1}
    out, q, kept = [], 0, 0
    for w in wins:
        s0 = w.start + BURN_IN
        b = math.floor(s0 / BLOCK)
        while b * BLOCK < w.end:
            s, e = max(b * BLOCK, s0), min((b + 1) * BLOCK, w.end)
            b += 1
            if e - s < MIN_PIECE:
                continue
            if q % k == 0:
                lo, hi = np.searchsorted(w.times, [s - BURN_IN, e])
                out.append(Window(s - BURN_IN, e, w.times[lo:hi], w.types[lo:hi]))
                kept += int(hi - lo)
            q += 1
    return out, {
        "counts": counts,
        "events": total,
        "every_kth_piece": k,
        "events_in_kept_windows": kept,
    }


# ---------------------------------------------------------------------------
# Analysis of the real data
# ---------------------------------------------------------------------------


def _windows(processed, days, clock="exchange", seed=SEED) -> list[Window]:
    out = []
    for day in days:
        book, events = load_day(processed, day)
        out += day_windows(book, events, DAYS.index(day), clock, seed)
    return out


def _sample(wins, d=2):
    return build_sample(wins, d, BETAS, BURN_IN, BLOCK, MIN_PIECE)


def _sample_info(s) -> dict:
    return {
        "events_in_likelihood": s.n_events,
        "pieces": s.n_pieces,
        "seconds": round(float(s.piece_len.sum()), 3),
        "burn_in_events": s.burn_in_events,
        "dropped_seconds": round(s.dropped_seconds, 3),
        "dropped_events": s.dropped_events,
        "blocks": len(np.unique(s.piece_block)),
    }


def analyse(
    processed: Path, workers: int, log=print, checkpoint: Path | None = None
) -> dict:
    """Three stages (main, by day, six types); with a checkpoint file, each finished stage
    is saved and a later call skips it (the stages are deterministic)."""
    out: dict = {}
    if checkpoint is not None and checkpoint.exists():
        out = json.loads(checkpoint.read_text())
        log("resuming after", sorted(out))

    def save():
        if checkpoint is not None:
            write_json(checkpoint, out)

    if "sensitivity" not in out:
        out.update(_main_stage(processed, workers, log))
        save()
    if "by_day_M2_B2" not in out:
        out["by_day_M2_B2"] = _by_day_stage(processed, workers, log)
        save()
    if "touch_extension" not in out:
        out["touch_extension"] = touch_extension(processed, out["main_rung"], log)
        save()
    return out


def _main_stage(processed: Path, workers: int, log=print) -> dict:
    out: dict = {
        "days": {"train": TRAIN_DAYS, "test": TEST_DAYS},
        "timescales_s": list(TIMESCALES),
    }
    w_tr, w_te = _windows(processed, TRAIN_DAYS), _windows(processed, TEST_DAYS)
    s_tr, s_te = _sample(w_tr), _sample(w_te)
    out["sample"] = {"train": _sample_info(s_tr), "test": _sample_info(s_te)}
    log("samples", out["sample"])

    # ladder on train: M0, M1, M2 at B0, B1, B2
    fits: dict = {}
    ladder: dict = {}
    for model in ("M0", "M1", "M2"):
        f0 = fit(s_tr, "B0", model)
        f1, starts = fit_ladder_b1(s_tr, model, f0)
        f2 = fit(s_tr, "B2", model)
        for rung, f in (("B0", f0), ("B1", f1), ("B2", f2)):
            fits[(model, rung)] = f
            ladder[f"{model}/{rung}"] = summary(s_tr, f)
        ladder[f"{model}/B1"]["b1_starts"] = starts
        log(
            model,
            {
                r: (round(fits[(model, r)].rho, 4), round(fits[(model, r)].bic, 1))
                for r in ("B0", "B1", "B2")
            },
        )
    out["train_ladder"] = ladder
    rung = min(("B0", "B1", "B2"), key=lambda r: fits[("M2", r)].bic)
    out["main_rung"] = rung
    log("main rung", rung)

    # main model with intervals, every rung of M2 with intervals
    rung_ci = {}
    for r in ("B0", "B1", "B2"):
        n = BOOT_MAIN if r == rung else BOOT_OTHER
        _, rung_ci[r] = fit_with_ci(
            s_tr, r, "M2", n, workers=workers, x0=fits[("M2", r)].x
        )
        log("train M2", r, rung_ci[r]["rho"], rung_ci[r]["ci"]["rho"])
    out["train_M2_by_rung"] = rung_ci
    f_te, out["test_M2"] = fit_with_ci(s_te, rung, "M2", BOOT_MAIN, workers=workers)
    log("test M2", out["test_M2"]["rho"], out["test_M2"]["ci"]["rho"])

    # out of sample: kernels from train, baseline profiled on test
    prof = {
        m: loglik_given_kernel(s_te, rung, m, fits[(m, rung)].A)
        for m in ("M0", "M1", "M2")
    }
    q1 = oos_difference(s_te, prof["M0"], prof["M1"])
    q2 = oos_difference(s_te, prof["M1"], prof["M2"])
    rej = holm([q1["p_two_sided"], q2["p_two_sided"]])
    out["out_of_sample"] = {
        "loglik_per_event": {m: round(prof[m].loglik / s_te.n_events, 8) for m in prof},
        "converged": {m: prof[m].converged for m in prof},
        "self_excitation_M1_minus_M0": {**q1, "holm_reject": bool(rej[0])},
        "cross_excitation_M2_minus_M1": {**q2, "holm_reject": bool(rej[1])},
    }
    log("oos", out["out_of_sample"])

    # goodness of fit
    out["goodness_of_fit"] = {
        "train": {m: gof(w_tr, s_tr, fits[(m, rung)]) for m in ("M0", "M1", "M2")},
        "test_profiled": {m: gof(w_te, s_te, prof[m]) for m in ("M0", "M1", "M2")},
        "test_refit_M2": gof(w_te, s_te, f_te),
    }
    log("gof done")

    # sensitivity
    s_rx = _sample(_windows(processed, TRAIN_DAYS, "receive"))
    _, rx = fit_with_ci(s_rx, rung, "M2", BOOT_OTHER, workers=workers)
    s_sd = _sample(_windows(processed, TRAIN_DAYS, "exchange", SECOND_SEED))
    _, sd = fit_with_ci(s_sd, rung, "M2", BOOT_OTHER, workers=workers)
    out["sensitivity"] = {
        "receive_clock": {**rx, "sample": _sample_info(s_rx)},
        "second_spreading_seed": sd,
        "free_timescales": free_timescales(w_tr, rung, fits[("M2", rung)].loglik),
    }
    log("sensitivity", rx["rho"], sd["rho"], out["sensitivity"]["free_timescales"])
    return out


def _by_day_stage(processed: Path, workers: int, log=print) -> dict:
    """M2 at B2 per day (exploratory), with facts about the book feed."""
    by_day = {}
    for day in DAYS:
        book, events = load_day(processed, day)
        s = _sample(day_windows(book, events, DAYS.index(day)))
        _, r = fit_with_ci(s, "B2", "M2", BOOT_OTHER, workers=workers)
        lag = (book["local_ts_us"] - book["ts_us"]).to_numpy() / 1000.0
        r["feed"] = {
            "aggressive_orders": len(events),
            "touch_rows": len(book),
            "touch_rows_per_order": round(len(book) / max(len(events), 1), 3),
            "receive_lag_ms_p50_p99": np.round(
                np.percentile(lag, [50, 99]), 3
            ).tolist(),
        }
        r["sample"] = _sample_info(s)
        by_day[day] = r
        log("day", day, r["rho"], r["ci"]["rho"])
    return by_day


def touch_sample(processed, days):
    """The six-type sample of some days under the event cap, and how it was sampled."""
    wins, info = touch_windows(processed, days, SEED, cap=TOUCH_CAP)
    return build_sample(wins, 6, BETAS, BURN_IN, BLOCK, MIN_PIECE), info


def touch_extension(processed, rung, log=print) -> dict:
    _, info = touch_windows(processed, TRAIN_DAYS, SEED, cap=None)
    tot = {
        k: sum(info["counts"][d][s][k] for d in TRAIN_DAYS for s in ("bid", "ask"))
        for k in ("additions", "decreases", "fills", "cancels", "ambiguous")
    }
    share = tot["ambiguous"] / max(tot["decreases"], 1)
    res = {
        "train_counts": tot,
        "ambiguous_share": round(share, 6),
        "limit": AMBIGUOUS_LIMIT,
        "by_day": info["counts"],
    }
    log("touch", res["train_counts"], share)
    if share > AMBIGUOUS_LIMIT:
        res["fitted"] = False
        return res
    s_tr, cap_info = touch_sample(processed, TRAIN_DAYS)
    t0 = time.time()
    f_tr = fit(s_tr, rung, "M2", maxiter=TOUCH_MAXITER)
    res["train_M2"] = summary(s_tr, f_tr)
    log("six-type fit", round(time.time() - t0), "s (log only)", f_tr.converged)
    f0 = fit(s_tr, rung, "M0", maxiter=TOUCH_MAXITER)
    info_tr = _sample_info(s_tr)
    del s_tr  # several GB; the test sample is built next
    s_te, cap_te = touch_sample(processed, TOUCH_TEST_DAYS)
    p2 = loglik_given_kernel(s_te, rung, "M2", f_tr.A)
    p0 = loglik_given_kernel(s_te, rung, "M0", f0.A)
    res.update(
        fitted=True,
        types=list(TOUCH_TYPES),
        sampling={
            "train": {k: v for k, v in cap_info.items() if k != "counts"},
            "test": {k: v for k, v in cap_te.items() if k != "counts"},
        },
        sample={"train": info_tr, "test": _sample_info(s_te)},
        intervals_of_N_and_rho="not computed: one refit takes most of an hour",
        out_of_sample_M2_minus_M0=oos_difference(s_te, p0, p2, BOOT_OTHER),
        test_profile_converged={"M0": p0.converged, "M2": p2.converged},
    )
    log("touch fitted", res["train_M2"]["rho"])
    return res


# ---------------------------------------------------------------------------
# Recovery on simulated data
# ---------------------------------------------------------------------------

TRUE_SELF = (0.08, 0.12, 0.12, 0.08, 0.04)
TRUE_BUY_FROM_SELL = (0.0, 0.04, 0.04, 0.03, 0.02)
TRUE_SELL_FROM_BUY = (0.0, 0.03, 0.03, 0.02, 0.01)
DAY_LEVELS = (0.16, 0.10, 0.19, 0.14, 0.11, 0.13)
SELL_FACTOR = 0.95
WINDOWS_OF_DAY = ((0.0, 39600.0), (41400.0, 86400.0))


def true_masses(zero: bool = False) -> np.ndarray:
    A = np.zeros((2, 2, len(TIMESCALES)))
    if not zero:
        A[0, 0] = A[1, 1] = TRUE_SELF
        A[0, 1] = TRUE_BUY_FROM_SELL
        A[1, 0] = TRUE_SELL_FROM_BUY
    return A


def _mu(day: int):
    def mu_of_hour(h):
        shape = 1.0 + 0.6 * math.sin(2.0 * math.pi * ((h % 24) - 7) / 24.0)
        lvl = DAY_LEVELS[day]
        return np.array([lvl * shape, SELL_FACTOR * lvl * shape])

    return mu_of_hour


def simulate_days(seed: int, n_days: int, zero: bool = False) -> list[Window]:
    rng = np.random.default_rng(seed)
    A = true_masses(zero)
    out = []
    for d in range(n_days):
        for a, b in WINDOWS_OF_DAY:
            s, e = d * 86400.0 + a, d * 86400.0 + b
            t, y = simulate(_mu(d), A, BETAS, s, e, rng)
            t, y = to_millisecond_events(t, y, rng)
            keep = t < e
            out.append(Window(s, e, t[keep], y[keep]))
    return out


def _rep_bias(seed):
    wins = simulate_days(seed, 6)
    s = _sample(wins)
    f0 = fit(s, "B0", "M2")
    f1, _ = fit_ladder_b1(s, "M2", f0)
    return {
        "seed": seed,
        "events": s.n_events,
        "B1": (f1.rho, f1.N.tolist(), f1.converged),
        "B0": (f0.rho, f0.N.tolist(), f0.converged),
    }


def _rep_coverage(seed):
    wins = simulate_days(seed, 1)
    s = build_sample(wins, 2, BETAS, BURN_IN, 600.0, MIN_PIECE)
    f = fit(s, "B2", "M2")
    W = block_weights(s, BOOT_OTHER, seed)
    rhos, Ns, nc = [], [], 0
    for w in W:
        g = fit(s, "B2", "M2", piece_w=w, x0=f.x)
        rhos.append(g.rho)
        Ns.append(g.N)
        nc += not g.converged
    return {
        "seed": seed,
        "events": s.n_events,
        "rho": f.rho,
        "N": f.N.tolist(),
        "rho_ci": _ci(rhos),
        "N_ci": _ci(np.stack(Ns)),
        "not_converged": nc,
        "converged": f.converged,
    }


def _rep_null(seed):
    wins = simulate_days(seed, 1, zero=True)
    s = _sample(wins)
    return {
        "seed": seed,
        "events": s.n_events,
        "B2": fit(s, "B2", "M2").rho,
        "B0": fit(s, "B0", "M2").rho,
    }


def recovery(workers: int, log=print) -> dict:
    A = true_masses()
    N_true = A.sum(axis=2)
    rho_true = branching_ratio(N_true)
    out = {
        "truth": {
            "rho": round(rho_true, 6),
            "N": np.round(N_true, 6).tolist(),
            "mass": A.tolist(),
            "day_levels": list(DAY_LEVELS),
            "sell_factor": SELL_FACTOR,
        }
    }
    with ProcessPoolExecutor(workers) as ex:
        bias = list(ex.map(_rep_bias, range(4000, 4020)))
        log("bias done")
        cov = list(ex.map(_rep_coverage, range(5000, 5100)))
        log("coverage done")
        null = list(ex.map(_rep_null, range(6000, 6020)))
    res = {}
    for rung in ("B1", "B0"):
        rho = np.array([r[rung][0] for r in bias])
        N = np.array([r[rung][1] for r in bias])
        q = {"rho": (rho, rho_true)}
        for i in range(2):
            for j in range(2):
                q[f"N{i}{j}"] = (N[:, i, j], N_true[i, j])
        res[rung] = {
            k: {
                "mean": round(float(v.mean()), 6),
                "truth": round(float(tv), 6),
                "se": round(float(v.std(ddof=1) / math.sqrt(len(v))), 6),
                "within_max_3se_0.01": bool(
                    abs(v.mean() - tv)
                    <= max(3 * v.std(ddof=1) / math.sqrt(len(v)), 0.01)
                ),
            }
            for k, (v, tv) in q.items()
        }
        res[rung]["not_converged"] = int(sum(not r[rung][2] for r in bias))
    out["bias_six_days"] = {
        "replications": len(bias),
        "mean_events": round(float(np.mean([r["events"] for r in bias])), 1),
        **res,
    }
    covered = {"rho": 0, "N00": 0, "N01": 0, "N10": 0, "N11": 0}
    for r in cov:
        covered["rho"] += int(r["rho_ci"][0] <= rho_true <= r["rho_ci"][1])
        for i in range(2):
            for j in range(2):
                covered[f"N{i}{j}"] += int(
                    r["N_ci"][0][i][j] <= N_true[i, j] <= r["N_ci"][1][i][j]
                )
    out["coverage_one_day"] = {
        "replications": len(cov),
        "resamples": BOOT_OTHER,
        "bootstrap_unit_s": 600,
        "mean_events": round(float(np.mean([r["events"] for r in cov])), 1),
        "covered": covered,
        "threshold": 88,
        "not_converged_refits": int(sum(r["not_converged"] for r in cov)),
        "not_converged_fits": int(sum(not r["converged"] for r in cov)),
        "mean_rho": round(float(np.mean([r["rho"] for r in cov])), 6),
    }
    out["null_one_day"] = {
        "replications": len(null),
        "mean_events": round(float(np.mean([r["events"] for r in null])), 1),
        "mean_rho_B2": round(float(np.mean([r["B2"] for r in null])), 6),
        "max_rho_B2": round(float(np.max([r["B2"] for r in null])), 6),
        "mean_rho_B0": round(float(np.mean([r["B0"] for r in null])), 6),
    }
    return out


def _plain(x):
    """JSON form of numpy scalars and arrays."""
    if isinstance(x, np.generic):
        return x.item()
    if isinstance(x, np.ndarray):
        return x.tolist()
    raise TypeError(f"not serialisable: {type(x).__name__}")


def write_json(path: Path, obj: dict) -> None:
    path.write_text(json.dumps(obj, indent=1, sort_keys=True, default=_plain) + "\n")


def main(argv=None) -> None:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument(
        "--processed", type=Path, default=Path("data/processed/tardis/deribit")
    )
    p.add_argument("--out", type=Path)
    p.add_argument(
        "--recovery", type=Path, help="write the simulation check to this JSON file"
    )
    p.add_argument("--workers", type=int, default=max(1, (os.cpu_count() or 2) - 1))
    p.add_argument(
        "--checkpoint",
        type=Path,
        help="save each finished stage here and resume from it (real-data analysis)",
    )
    a = p.parse_args(argv)
    if a.recovery:
        write_json(a.recovery, recovery(a.workers))
    if a.out:
        write_json(a.out, analyse(a.processed, a.workers, checkpoint=a.checkpoint))


if __name__ == "__main__":
    main()
