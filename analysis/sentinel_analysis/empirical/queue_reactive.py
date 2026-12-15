"""Queue-reactive model of the touch (Huang, Lehalle and Rosenbaum 2015) for the Deribit
BTC-PERPETUAL days.

The processed data keep the best bid and ask of each update, so the model has two queues, the
touches. Consecutive touch rows of a segment are classified, side by side, into insertions (L),
cancellations (C) and market orders (M) at the touch, depletions (the touch empties and the
next level becomes the touch) and insertions inside the spread. Queue sizes are counted in units
of the average event size (AES). The intensities of L, C and M at the touch depend on its own
size, on the opposite touch's regime (small, usual, large) and on the spread (one tick, or two
or more); they are estimated as event counts over the time spent in each state. The ask side is
reflected onto the bid side and pooled. A depletion moves the touch to a new level whose
distance and size are drawn from their empirical distribution; so does an insertion inside the
spread. Two jump-size models: unit jumps (the paper's) and empirical sizes.

The simulator writes touch rows and aggressive orders in the processed files' format, so the
same statistics are computed on data and model: touch-size distribution, spread, OFI R² at 1 s,
realised variance at 1 s and 60 s, the response to a market order and the sign autocorrelation.

    python -m sentinel_analysis.empirical.queue_reactive \\
        --processed data/processed/tardis/deribit --out docs/evidence/queue-reactive.json
    python -m sentinel_analysis.empirical.queue_reactive \\
        --processed data/processed/tardis/deribit --recovery \\
        docs/evidence/queue-reactive-recovery.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
from concurrent.futures import ProcessPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import stats

from sentinel_analysis.empirical import impact
from sentinel_analysis.empirical.microstructure import (
    BLOCK_SECONDS,
    TEST_DAYS,
    TICK,
    TRAIN_DAYS,
    US,
    Touch,
    interval_table,
    state_index,
    valid_starts,
)

L, C, M = 0, 1, 2
TYPE_NAMES = ("insertion", "cancellation", "market")
NMAX = 50
MIN_CELL_S = 60.0
MATCH_WINDOW_US = 20_000
SPREAD_BINS = (2, 3, 4, 5)  # inside-insertion spread classes; the last is 5 ticks or more
SIZE_BINS = (0.0, 0.25, 0.5, 1.0, 2.0, 4.0, np.inf)
SEED = 69
BOOT = 1000
EPS = 1e-9
# Kinds of a classified change at one side's touch.
K_L, K_C, K_M, K_DEP_C, K_DEP_M, K_IN = 0, 1, 2, 3, 4, 5
KIND_NAMES = ("L", "C", "M", "depletion_C", "depletion_M", "inside")


def units(q, aes: float):
    """Queue size in AES units: the smallest integer ≥ q / AES (at least 1)."""
    return np.maximum(np.ceil(np.asarray(q, dtype=np.float64) / aes - EPS), 1).astype(
        np.int64
    )


# ---------------------------------------------------------------------------
# Classification of touch changes
# ---------------------------------------------------------------------------


@dataclass
class Changes:
    """Touch changes of one or more days, both sides stacked (ask reflected).

    Intervals: time spent in each state of one side's touch (µs), its size and the
    opposite size (raw), the spread in ticks. Events: the kind, the sizes and spread
    before, the size change, the distance moved (ticks) and the new size."""

    dt: np.ndarray
    q: np.ndarray
    q_opp: np.ndarray
    spread: np.ndarray
    kind: np.ndarray
    e_q: np.ndarray
    e_opp: np.ndarray
    e_spread: np.ndarray
    e_dq: np.ndarray
    e_move: np.ndarray
    e_new: np.ndarray
    e_ambiguous: np.ndarray
    e_row: np.ndarray  # index of the row after the change, in the day's frame
    e_side: np.ndarray  # 0 bid, 1 ask
    # the time spent at each spread (counted once, not per side)
    spread_time: dict = field(default_factory=dict)

    @staticmethod
    def concat(parts: list[Changes]) -> Changes:
        names = [f for f in Changes.__dataclass_fields__ if f != "spread_time"]
        out = Changes(*(np.concatenate([getattr(p, f) for p in parts]) for f in names))
        st: dict = {}
        for p in parts:
            for k, v in p.spread_time.items():
                st[k] = st.get(k, 0.0) + v
        out.spread_time = st
        return out


def classify(
    book: pd.DataFrame, events: pd.DataFrame, ambiguous_as: int = C
) -> Changes:
    """Classify the touch changes of one day (see the module text). An ambiguous
    decrease (a hitting aggressive order within 20 ms, none at the row's millisecond with
    enough size) counts as `ambiguous_as`: C (main) or M (sensitivity)."""
    lt = book["local_ts_us"].to_numpy(np.int64)
    xt = book["ts_us"].to_numpy(np.int64)
    seg = book["segment"].to_numpy(np.int64)
    bp = book["bid_px"].to_numpy(np.float64) / TICK
    ap = book["ask_px"].to_numpy(np.float64) / TICK
    bq = book["bid_sz"].to_numpy(np.float64)
    aq = book["ask_sz"].to_numpy(np.float64)
    ok = (
        np.isfinite(bp)
        & np.isfinite(ap)
        & (bq > 0)
        & (aq > 0)
        & (ap > bp)
        & np.isfinite(bq)
        & np.isfinite(aq)
    )
    bp = np.where(ok, np.rint(bp), 0).astype(np.int64)
    ap = np.where(ok, np.rint(ap), 0).astype(np.int64)
    pair = (seg[1:] == seg[:-1]) & ok[:-1] & ok[1:]
    dt = (lt[1:] - lt[:-1]).astype(np.float64)
    spread = ap - bp
    ev_ts = events["ts_us"].to_numpy(np.int64)
    ev_side = events["side"].to_numpy()
    ev_size = events["size"].to_numpy(np.float64)

    st: dict[int, float] = {}
    sp_i = spread[:-1][pair]
    for s in np.unique(sp_i):
        st[int(s)] = float(dt[pair][sp_i == s].sum())

    parts = []
    rows = np.arange(1, len(lt))
    for side, (p, q, qo, hitter) in enumerate(((bp, bq, aq, "sell"), (-ap, aq, bq, "buy"))):
        p0, p1, q0, q1 = p[:-1], p[1:], q[:-1], q[1:]
        same = p1 == p0
        lkind = np.full(len(p0), -1, dtype=np.int64)
        lkind[same & (q1 > q0)] = K_L
        dec = same & (q1 < q0)
        dep = p1 < p0
        ins = p1 > p0
        lkind[ins] = K_IN
        removal = np.where(dep, q0, q0 - q1)
        h = ev_side == hitter
        hts, hsz = ev_ts[h], ev_size[h]
        tr = xt[1:]
        rem = dec | dep
        idx = np.nonzero(rem)[0]
        is_m = np.zeros(len(idx), dtype=bool)
        near = np.zeros(len(idx), dtype=bool)
        if len(hts):
            pos = np.minimum(np.searchsorted(hts, tr[idx], side="left"), len(hts) - 1)
            is_m = (hts[pos] == tr[idx]) & (hsz[pos] >= removal[idx] * (1 - EPS))
            lo = np.searchsorted(hts, tr[idx] - MATCH_WINDOW_US, side="left")
            hi = np.searchsorted(hts, tr[idx] + MATCH_WINDOW_US, side="right")
            near = hi > lo
        amb = near & ~is_m
        market = is_m | (amb & (ambiguous_as == M))
        k = np.where(market, K_M, K_C)
        k = np.where(dep[idx], np.where(market, K_DEP_M, K_DEP_C), k)
        lkind[idx] = k
        ambig = np.zeros(len(p0), dtype=bool)
        ambig[idx] = amb
        e = pair & (lkind >= 0)
        move = np.abs(p1 - p0)
        parts.append(
            Changes(
                dt=dt[pair],
                q=q0[pair],
                q_opp=qo[:-1][pair],
                spread=spread[:-1][pair],
                kind=lkind[e],
                e_q=q0[e],
                e_opp=qo[:-1][e],
                e_spread=spread[:-1][e],
                e_dq=np.abs(q1 - q0)[e],
                e_move=move[e],
                e_new=q1[e],
                e_ambiguous=ambig[e],
                e_row=rows[e],
                e_side=np.full(int(e.sum()), side, dtype=np.int64),
            )
        )
    out = Changes.concat(parts)
    out.spread_time = st
    return out


# ---------------------------------------------------------------------------
# Estimation
# ---------------------------------------------------------------------------


@dataclass
class Model:
    aes: float
    small: float  # regime thresholds in AES units (≤ small, ≤ usual, above)
    usual: float
    lam: np.ndarray  # (3 types, NMAX + 1, 3 regimes, 2 spread states), per second
    count: np.ndarray  # events per cell
    time_s: np.ndarray  # (NMAX + 1, 3, 2)
    inside_rate: np.ndarray  # per side, per second, for spread classes 2, 3, 4, ≥ 5
    depletion: np.ndarray  # (k, 2): distance moved (ticks), new size (AES units)
    inside: np.ndarray  # (k, 3): spread class index, distance (ticks), new size (units)
    sizes: list  # per type L, C, M: jump sizes in AES units (empirical size model)

    def to_json(self) -> dict:
        return {
            "aes": self.aes,
            "regime_small_max_units": self.small,
            "regime_usual_max_units": self.usual,
            "inside_rate_per_side_per_s": self.inside_rate.tolist(),
        }


def regime(n_opp: np.ndarray, small: float, usual: float) -> np.ndarray:
    n = np.asarray(n_opp)
    return np.where(n <= small, 0, np.where(n <= usual, 1, 2)).astype(np.int64)


def spread_state(s: np.ndarray) -> np.ndarray:
    return (np.asarray(s) >= 2).astype(np.int64)


def spread_class(s: np.ndarray) -> np.ndarray:
    return np.clip(np.asarray(s) - 2, 0, len(SPREAD_BINS) - 1).astype(np.int64)


def weighted_quantile(x: np.ndarray, w: np.ndarray, q: float) -> float:
    o = np.argsort(x, kind="stable")
    cw = np.cumsum(w[o])
    return float(x[o][np.searchsorted(cw, q * cw[-1], side="left")])


def average_event_size(ch: Changes) -> float:
    """Mean |size change| over same-price insertions, cancellations and market orders."""
    m = np.isin(ch.kind, (K_L, K_C, K_M))
    return float(ch.e_dq[m].mean())


def back_off(lam: np.ndarray, time_s: np.ndarray, min_s: float = MIN_CELL_S) -> np.ndarray:
    """Cells observed for less than min_s take the value of the nearest lower n with
    enough time in the same (regime, spread); below the first such n, the nearest higher."""
    out = lam.copy()
    for r in range(time_s.shape[1]):
        for s in range(time_s.shape[2]):
            good = [n for n in range(1, NMAX + 1) if time_s[n, r, s] >= min_s]
            if not good:
                continue
            for n in range(1, NMAX + 1):
                if time_s[n, r, s] >= min_s:
                    continue
                lower = [g for g in good if g < n]
                src = max(lower) if lower else min(good)
                out[:, n, r, s] = lam[:, src, r, s]
    return out


OPP_CAP = 2000  # opposite sizes and own-size histograms are kept up to this many units


@dataclass
class Tally:
    """Sufficient statistics of one or more days for a given AES."""

    own_hist: np.ndarray  # (OPP_CAP + 1,) seconds by own size in units
    time_s: np.ndarray  # (NMAX + 1, OPP_CAP + 1, 2)
    count: np.ndarray  # (3, NMAX + 1, OPP_CAP + 1, 2)
    inside_count: np.ndarray  # (len(SPREAD_BINS),)
    spread_time: dict
    depletion: np.ndarray
    inside: np.ndarray
    sizes: list

    def __add__(self, o: Tally) -> Tally:
        st = dict(self.spread_time)
        for k, v in o.spread_time.items():
            st[k] = st.get(k, 0.0) + v
        return Tally(
            self.own_hist + o.own_hist,
            self.time_s + o.time_s,
            self.count + o.count,
            self.inside_count + o.inside_count,
            st,
            np.concatenate([self.depletion, o.depletion]),
            np.concatenate([self.inside, o.inside]),
            [np.concatenate([a, b]) for a, b in zip(self.sizes, o.sizes)],
        )


def aes_sums(ch: Changes) -> tuple[float, int]:
    m = np.isin(ch.kind, (K_L, K_C, K_M))
    return float(ch.e_dq[m].sum()), int(m.sum())


def event_type(kind: np.ndarray) -> np.ndarray:
    return np.select(
        [kind == K_L, np.isin(kind, (K_C, K_DEP_C)), np.isin(kind, (K_M, K_DEP_M))],
        [L, C, M],
        -1,
    )


def tally(ch: Changes, aes: float) -> Tally:
    n_all = units(ch.q, aes)
    own_hist = np.bincount(
        np.minimum(n_all, OPP_CAP), weights=ch.dt / US, minlength=OPP_CAP + 1
    )
    n_own = np.minimum(n_all, NMAX)
    n_opp = np.minimum(units(ch.q_opp, aes), OPP_CAP)
    time_s = np.zeros((NMAX + 1, OPP_CAP + 1, 2))
    np.add.at(time_s, (n_own, n_opp, spread_state(ch.spread)), ch.dt / US)
    count = np.zeros((3, NMAX + 1, OPP_CAP + 1, 2))
    typ = event_type(ch.kind)
    m = typ >= 0
    np.add.at(
        count,
        (
            typ[m],
            np.minimum(units(ch.e_q[m], aes), NMAX),
            np.minimum(units(ch.e_opp[m], aes), OPP_CAP),
            spread_state(ch.e_spread[m]),
        ),
        1.0,
    )
    ins = ch.kind == K_IN
    cls = spread_class(ch.e_spread[ins])
    dep = np.isin(ch.kind, (K_DEP_C, K_DEP_M))
    return Tally(
        own_hist,
        time_s,
        count,
        np.bincount(cls, minlength=len(SPREAD_BINS)).astype(np.float64),
        dict(ch.spread_time),
        np.column_stack([ch.e_move[dep].astype(np.int64), units(ch.e_new[dep], aes)]),
        np.column_stack([cls, ch.e_move[ins].astype(np.int64), units(ch.e_new[ins], aes)]),
        [units(ch.e_dq[ch.kind == k], aes) for k in (K_L, K_C, K_M)],
    )


def thresholds_from(own_hist: np.ndarray) -> tuple[float, float]:
    """33 % and 67 % time-weighted quantiles of the touch size in units."""
    x = np.arange(len(own_hist), dtype=np.float64)
    return (
        weighted_quantile(x, own_hist, 1 / 3),
        weighted_quantile(x, own_hist, 2 / 3),
    )


def model_from(t: Tally, aes: float, thresholds=None) -> Model:
    small, usual = thresholds_from(t.own_hist) if thresholds is None else thresholds
    reg = regime(np.arange(OPP_CAP + 1), small, usual)
    time_s = np.zeros((NMAX + 1, 3, 2))
    count = np.zeros((3, NMAX + 1, 3, 2))
    for r in range(3):
        sel = reg == r
        time_s[:, r, :] = t.time_s[:, sel, :].sum(axis=1)
        count[:, :, r, :] = t.count[:, :, sel, :].sum(axis=2)
    with np.errstate(divide="ignore", invalid="ignore"):
        lam = np.where(time_s[None] > 0, count / time_s[None], 0.0)
    lam = back_off(lam, time_s)
    lam[:, 0] = 0.0
    t_cls = np.zeros(len(SPREAD_BINS))
    for s, v in t.spread_time.items():
        if s >= 2:
            t_cls[spread_class(np.array([s]))[0]] += v / US
    with np.errstate(divide="ignore", invalid="ignore"):
        inside_rate = np.where(t_cls > 0, t.inside_count / (2 * t_cls), 0.0)
    return Model(
        aes, small, usual, lam, count, time_s, inside_rate, t.depletion, t.inside, t.sizes
    )


def estimate(ch: Changes, aes: float | None = None, thresholds=None) -> Model:
    """Estimate from one set of changes (the AES from them unless given)."""
    if aes is None:
        aes = average_event_size(ch)
    return model_from(tally(ch, aes), aes, thresholds)


def poisson_ci(n: np.ndarray, t: np.ndarray, level: float = 0.95):
    """Exact Poisson interval of a rate n / t (t fixed)."""
    a = (1 - level) / 2
    lo = np.where(n > 0, stats.chi2.ppf(a, 2 * n) / 2, 0.0) / t
    hi = stats.chi2.ppf(1 - a, 2 * n + 2) / 2 / t
    return lo, hi


# ---------------------------------------------------------------------------
# Simulation
# ---------------------------------------------------------------------------


@dataclass
class Segment:
    segment: int
    start_us: int
    end_us: int
    bid: int  # ticks
    ask: int
    bid_units: int
    ask_units: int


def segments_of(book: pd.DataFrame, aes: float) -> list[Segment]:
    out = []
    for s, g in book.groupby("segment", sort=True):
        g = g[
            (g["bid_sz"] > 0)
            & (g["ask_sz"] > 0)
            & np.isfinite(g["bid_px"])
            & np.isfinite(g["ask_px"])
        ]
        if len(g) < 2:
            continue
        r = g.iloc[0]
        bid, ask = int(round(r["bid_px"] / TICK)), int(round(r["ask_px"] / TICK))
        if ask <= bid:
            continue
        out.append(
            Segment(
                int(s),
                int(g["local_ts_us"].iloc[0]),
                int(g["local_ts_us"].iloc[-1]),
                bid,
                ask,
                int(units(r["bid_sz"], aes)),
                int(units(r["ask_sz"], aes)),
            )
        )
    return out


class _Rand:
    """Uniform draws in blocks (one generator per segment)."""

    def __init__(self, rng: np.random.Generator):
        self.rng = rng
        self.buf = rng.random(1 << 16)
        self.i = 0

    def u(self) -> float:
        if self.i == len(self.buf):
            self.buf = self.rng.random(1 << 16)
            self.i = 0
        x = self.buf[self.i]
        self.i += 1
        return float(x)

    def pick(self, n: int) -> int:
        return min(int(self.u() * n), n - 1)


def simulate_segment(model: Model, seg: Segment, seed, size_model: str = "unit"):
    """Simulate one segment. Returns touch rows and aggressive orders as lists."""
    if size_model not in ("unit", "empirical"):
        raise ValueError(size_model)
    rnd = _Rand(np.random.default_rng(seed))
    lam = model.lam.tolist()  # [type][n][regime][spread]
    small, usual, aes = model.small, model.usual, model.aes
    inside_rate = model.inside_rate.tolist()
    dep = model.depletion.tolist()
    ins_by_class = [model.inside[model.inside[:, 0] == c, 1:].tolist() for c in range(len(SPREAD_BINS))]
    sizes = [s.tolist() for s in model.sizes]
    unit = size_model == "unit"
    bid, ask = seg.bid, seg.ask
    qb, qa = seg.bid_units, seg.ask_units
    t = float(seg.start_us)
    end = float(seg.end_us)
    rows = [(seg.start_us, bid, qb, ask, qa, -1, -1)]
    trades = []

    def reg(n):
        return 0 if n <= small else (1 if n <= usual else 2)

    while True:
        sp = 0 if ask - bid == 1 else 1
        nb, na = min(qb, NMAX), min(qa, NMAX)
        rb, ra = reg(qa), reg(qb)
        lb = (lam[0][nb][rb][sp], lam[1][nb][rb][sp], lam[2][nb][rb][sp])
        la = (lam[0][na][ra][sp], lam[1][na][ra][sp], lam[2][na][ra][sp])
        lin = inside_rate[min(ask - bid - 2, len(SPREAD_BINS) - 1)] if sp else 0.0
        total = lb[0] + lb[1] + lb[2] + la[0] + la[1] + la[2] + 2 * lin
        if total <= 0:
            break
        t += -math.log(1.0 - rnd.u()) / total * US
        if t > end:
            break
        x = rnd.u() * total
        chans = (lb[0], lb[1], lb[2], la[0], la[1], la[2], lin, lin)
        c = 0
        acc = chans[0]
        while x >= acc and c < 7:
            c += 1
            acc += chans[c]
        ts = int(t)
        if c >= 6:  # inside insertion: bid side (6) or ask side (7)
            table = ins_by_class[min(ask - bid - 2, len(SPREAD_BINS) - 1)]
            d, newq = table[rnd.pick(len(table))]
            d = min(int(d), ask - bid - 1)
            if c == 6:
                bid += d
                qb = int(newq)
            else:
                ask -= d
                qa = int(newq)
            rows.append((ts, bid, qb, ask, qa, c - 6, K_IN))
            continue
        side_bid = c < 3
        typ = c % 3
        q = qb if side_bid else qa
        size = 1 if unit else int(sizes[typ][rnd.pick(len(sizes[typ]))])
        if typ == L:
            q += size
        else:
            removed = min(size, q)
            if typ == M:
                trades.append(
                    (ts, "sell" if side_bid else "buy", removed, bid, qb, ask, qa)
                )
            q -= removed
        kind = (K_L, K_C, K_M)[typ]
        if q <= 0:
            kind = K_DEP_M if typ == M else K_DEP_C
            gap, newq = dep[rnd.pick(len(dep))]
            if side_bid:
                bid -= int(gap)
            else:
                ask += int(gap)
            q = int(newq)
        if side_bid:
            qb = q
        else:
            qa = q
        rows.append((ts, bid, qb, ask, qa, 0 if side_bid else 1, kind))
    return rows, trades


def frames(rows, trades, segment: int, aes: float) -> tuple[pd.DataFrame, pd.DataFrame]:
    r = np.array(rows, dtype=np.float64).reshape(-1, 7)
    lt = r[:, 0].astype(np.int64)
    book = pd.DataFrame(
        {
            "local_ts_us": lt,
            "ts_us": (lt // 1000) * 1000,
            "bid_px": r[:, 1] * TICK,
            "bid_sz": r[:, 2] * aes,
            "ask_px": r[:, 3] * TICK,
            "ask_sz": r[:, 4] * aes,
            "segment": segment,
            "true_side": r[:, 5].astype(np.int64),
            "true_kind": r[:, 6].astype(np.int64),
        }
    )
    if trades:
        tr = pd.DataFrame(
            trades,
            columns=["local_ts_us", "side", "units", "bid", "bq", "ask", "aq"],
        )
    else:
        tr = pd.DataFrame(
            {k: [] for k in ["local_ts_us", "side", "units", "bid", "bq", "ask", "aq"]}
        )
    lt2 = tr["local_ts_us"].to_numpy(np.int64)
    events = pd.DataFrame(
        {
            "ts_us": (lt2 // 1000) * 1000,
            "local_ts_us": lt2,
            "side": tr["side"].astype(str).to_numpy(),
            "size": tr["units"].to_numpy(np.float64) * aes,
            "pre_bid_px": tr["bid"].to_numpy(np.float64) * TICK,
            "pre_bid_sz": tr["bq"].to_numpy(np.float64) * aes,
            "pre_ask_px": tr["ask"].to_numpy(np.float64) * TICK,
            "pre_ask_sz": tr["aq"].to_numpy(np.float64) * aes,
            "segment": segment,
            "touch_stale": False,
        }
    )
    return book, events


def _sim_job(args):
    model, seg, seed, size_model = args
    rows, trades = simulate_segment(model, seg, seed, size_model)
    return frames(rows, trades, seg.segment, model.aes)


def simulate_day(
    model: Model, segs: list[Segment], seed, size_model: str, pool=None
) -> tuple[pd.DataFrame, pd.DataFrame]:
    """One generator per segment ([seed..., segment]): results do not depend on the
    number of workers."""
    base = list(np.atleast_1d(seed))
    jobs = [(model, s, base + [s.segment], size_model) for s in segs]
    res = list(pool.map(_sim_job, jobs)) if pool is not None else [_sim_job(j) for j in jobs]
    book = pd.concat([r[0] for r in res], ignore_index=True)
    ev = pd.concat([r[1] for r in res], ignore_index=True)
    ev = ev.sort_values("local_ts_us", kind="stable").reset_index(drop=True)
    return book, ev


# ---------------------------------------------------------------------------
# Validation statistics (per-piece sums, block bootstrap over 30-minute pieces)
# ---------------------------------------------------------------------------

LAGS = [1, 10]


@dataclass
class DayStats:
    """Per-piece sums of one day. Piece = 30-minute block of receive time."""

    piece_time: dict  # piece -> seconds observed (two-sided touch)
    size_hist: dict  # piece -> time-weighted counts in SIZE_BINS of size / scale
    wide_time: dict  # piece -> seconds with a spread ≥ 2 ticks
    ofi: dict  # piece -> [n, sx, sy, sxx, syy, sxy] of 1 s intervals
    rv: dict  # delta -> piece -> [sum of squared mid changes, seconds]
    lags: impact.LagSums | None
    lag_pieces: np.ndarray


def _piece(us):
    return np.asarray(us) // (BLOCK_SECONDS * US)


FINE = np.geomspace(1.0, 1e10, 4001)  # touch-size grid for the size distribution


def day_stats(book: pd.DataFrame, events: pd.DataFrame) -> DayStats:
    """Per-piece sums of one day; touch sizes on a fine log grid, so the size
    distribution relative to the whole sample's median is formed later."""
    t = Touch.from_frame(book)
    ok = np.isfinite(t.bp) & np.isfinite(t.ap) & (t.bq > 0) & (t.aq > 0)
    pair = (t.seg[1:] == t.seg[:-1]) & ok[:-1]
    dt = (t.ts[1:] - t.ts[:-1]) / US
    pc = _piece(t.ts[:-1])
    piece_time, size_hist, wide = {}, {}, {}
    df = pd.DataFrame(
        {
            "p": pc[pair],
            "dt": dt[pair],
            "wide": dt[pair] * ((t.ap - t.bp)[:-1][pair] >= 2 - EPS),
            "hb": np.searchsorted(FINE, t.bq[:-1][pair], side="right"),
            "ha": np.searchsorted(FINE, t.aq[:-1][pair], side="right"),
        }
    )
    g = df.groupby("p")
    piece_time = g["dt"].sum().to_dict()
    wide = g["wide"].sum().to_dict()
    nb = len(FINE) + 1
    for p, gg in g:
        h = np.bincount(gg["hb"], weights=gg["dt"], minlength=nb) + np.bincount(
            gg["ha"], weights=gg["dt"], minlength=nb
        )
        size_hist[p] = h
    it = interval_table(t, 1)
    it = it[np.isfinite(it["dp"]) & np.isfinite(it["ofi"])]
    x, y = it["ofi"].to_numpy(), it["dp"].to_numpy()
    o = pd.DataFrame(
        {
            "p": _piece(it["start_us"].to_numpy()),
            "n": 1.0,
            "sx": x,
            "sy": y,
            "sxx": x * x,
            "syy": y * y,
            "sxy": x * y,
        }
    ).groupby("p").sum()
    ofi = {p: r.to_numpy() for p, r in o.iterrows()}
    rv = {}
    mid = t.mid
    for delta in (1, 60):
        s = valid_starts(t, delta)
        i0 = state_index(t, s)
        i1 = state_index(t, s + delta * US)
        d = mid[i1] - mid[i0]
        okd = np.isfinite(d)
        r = pd.DataFrame({"p": _piece(s[okd]), "ss": d[okd] ** 2, "sec": float(delta)})
        rv[delta] = {p: row.to_numpy() for p, row in r.groupby("p").sum().iterrows()}
    ev = impact.events_from_frame(events) if len(events) else None
    lags = impact.lag_sums(ev, LAGS) if ev is not None and len(ev) > 1 else None
    lag_pieces = np.unique(ev.piece) if lags is not None else np.zeros(0, dtype=np.int64)
    return DayStats(piece_time, size_hist, wide, ofi, rv, lags, lag_pieces)


def _stack(days: list[DayStats]):
    """Align per-piece sums of all days on one piece index."""
    keys = sorted(set().union(*[d.piece_time.keys() for d in days]))
    ix = {k: i for i, k in enumerate(keys)}
    n = len(keys)
    nb = len(FINE) + 1
    time = np.zeros(n)
    hist = np.zeros((n, nb))
    wide = np.zeros(n)
    ofi = np.zeros((n, 6))
    rv = {d: np.zeros((n, 2)) for d in (1, 60)}
    for d in days:
        for p, v in d.piece_time.items():
            time[ix[p]] += v
            wide[ix[p]] += d.wide_time[p]
            hist[ix[p]] += d.size_hist[p]
        for p, v in d.ofi.items():
            if p in ix:
                ofi[ix[p]] += v
        for delta in (1, 60):
            for p, v in d.rv[delta].items():
                if p in ix:
                    rv[delta][ix[p]] += v[:2]
    return keys, time, hist, wide, ofi, rv


def _r2(o):
    n, sx, sy, sxx, syy, sxy = o
    cxy = sxy - sx * sy / n
    cxx = sxx - sx * sx / n
    cyy = syy - sy * sy / n
    return cxy * cxy / (cxx * cyy)


def statistics(days: list[DayStats], boot: int = BOOT, seed: int = SEED) -> dict:
    """V1–V6 point estimates (V1 as the histogram) and block-bootstrap intervals."""
    keys, time, hist, wide, ofi, rv = _stack(days)
    n = len(keys)
    rng = np.random.default_rng(seed)
    idx = rng.integers(0, n, size=(boot, n))
    w = np.zeros((boot, n))
    np.add.at(w, (np.repeat(np.arange(boot), n), idx.ravel()), 1.0)

    def both(f):
        point = f(np.ones(n))
        bs = np.array([f(w[b]) for b in range(boot)])
        return point, bs

    # Size distribution relative to the sample's time-weighted median (fixed in the
    # resamples): fine bins assigned to the coarse bins by their lower edge.
    fine = hist.sum(axis=0)
    lower = np.concatenate([[0.0], FINE])
    cum = np.cumsum(fine)
    median = float(lower[np.searchsorted(cum, 0.5 * cum[-1], side="left")])
    coarse = np.digitize(lower / median, SIZE_BINS[1:-1])
    agg = np.zeros((len(fine), len(SIZE_BINS) - 1))
    agg[np.arange(len(fine)), coarse] = 1.0
    h = (fine @ agg) / fine.sum()
    wide_share, wide_bs = both(lambda ww: (ww @ wide) / (ww @ time))
    r2, r2_bs = both(lambda ww: _r2(ww @ ofi))
    rv_out = {}
    for delta in (1, 60):
        v, v_bs = both(lambda ww, a=rv[delta]: (ww @ a[:, 0]) / (ww @ a[:, 1]))
        rv_out[delta] = (v, v_bs)
    # response and sign autocorrelation: concatenated per-day lag sums, pieces mapped to keys
    ls_parts = [d for d in days if d.lags is not None]
    out = {
        "size_median": median,
        "size_distribution": [float(x) for x in h],
        "wide_spread_share": float(wide_share),
        "wide_spread_share_ci": _ci(wide_bs),
        "ofi_r2_1s": float(r2),
        "ofi_r2_1s_ci": _ci(r2_bs),
        "rv_1s": float(rv_out[1][0]),
        "rv_1s_ci": _ci(rv_out[1][1]),
        "rv_60s": float(rv_out[60][0]),
        "rv_60s_ci": _ci(rv_out[60][1]),
        "observed_hours": float(time.sum() / 3600),
    }
    if ls_parts:
        n_s = np.zeros(n)
        s_s = np.zeros(n)
        pairs = np.zeros((len(LAGS), n))
        ss = np.zeros((len(LAGS), n))
        dm = np.zeros((len(LAGS), n))
        for d in ls_parts:
            for j, p in enumerate(d.lag_pieces):
                if p not in keys:
                    continue
                k = keys.index(p)
                n_s[k] += d.lags.n[j]
                s_s[k] += d.lags.s[j]
                pairs[:, k] += d.lags.pairs[:, j]
                ss[:, k] += d.lags.ss[:, j]
                dm[:, k] += d.lags.dm[:, j]
        ls = impact.LagSums(n_s, s_s, pairs, ss, dm)
        c, r = impact.corr_response(ls)
        cb, rb = impact.corr_response(ls, w)
        out.update(
            {
                "response_1": float(r[0]),
                "response_1_ci": _ci(rb[:, 0]),
                "sign_autocorrelation_10": float(c[1]),
                "sign_autocorrelation_10_ci": _ci(cb[:, 1]),
                "aggressive_orders": int(n_s.sum()),
            }
        )
    return out


def _ci(x) -> list[float]:
    x = np.asarray(x, dtype=np.float64)
    lo, hi = np.nanpercentile(x, [2.5, 97.5])
    return [float(lo), float(hi)]


def total_variation(p, q) -> float:
    return 0.5 * float(np.abs(np.asarray(p) - np.asarray(q)).sum())


def criteria(model_stats: dict, test: dict, train: dict, size_limit: float | None = None) -> dict:
    """Held-out decisions as written before the run; `size_limit` replaces the limit on the
    touch-size distance computed from the two sets of days."""
    tv = total_variation(model_stats["size_distribution"], test["size_distribution"])
    tv_ref = total_variation(train["size_distribution"], test["size_distribution"])
    lim = max(0.10, 2 * tv_ref) if size_limit is None else size_limit
    ratio = lambda a, b: a / b if b != 0 else float("nan")  # noqa: E731
    v2 = ratio(model_stats["wide_spread_share"], test["wide_spread_share"])
    v4a = ratio(model_stats["rv_1s"], test["rv_1s"])
    v4b = ratio(model_stats["rv_60s"], test["rv_60s"])
    v5 = ratio(model_stats.get("response_1", float("nan")), test["response_1"])
    out = {
        "size_tv": tv,
        "size_tv_train_test": tv_ref,
        "size_tv_limit": lim,
        "size_distribution_pass": bool(tv <= lim),
        "wide_spread_ratio": v2,
        "wide_spread_pass": bool(0.5 <= v2 <= 2),
        "ofi_r2_difference": model_stats["ofi_r2_1s"] - test["ofi_r2_1s"],
        "ofi_r2_pass": bool(abs(model_stats["ofi_r2_1s"] - test["ofi_r2_1s"]) <= 0.10),
        "rv_1s_ratio": v4a,
        "rv_60s_ratio": v4b,
        "rv_pass": bool(0.5 <= v4a <= 2 and 0.5 <= v4b <= 2),
        "response_ratio": v5,
        "response_pass": bool(0.67 <= v5 <= 1.5),
        "sign_autocorrelation_10_model": model_stats.get("sign_autocorrelation_10"),
        "sign_autocorrelation_10_data": test.get("sign_autocorrelation_10"),
    }
    out["passed"] = int(
        sum(
            out[k]
            for k in (
                "size_distribution_pass",
                "wide_spread_pass",
                "ofi_r2_pass",
                "rv_pass",
                "response_pass",
            )
        )
    )
    out["all_pass"] = out["passed"] == 5
    return out


# ---------------------------------------------------------------------------
# Recovery
# ---------------------------------------------------------------------------


def classification_accuracy(book: pd.DataFrame, ch: Changes) -> dict:
    """R3: share of simulated changes given their true kind. `book` carries the
    simulator's `true_side` and `true_kind` per row; `ch` is `classify` of it."""
    ts, tk = book["true_side"].to_numpy(), book["true_kind"].to_numpy()
    truth = {(int(r), int(ts[r])): int(tk[r]) for r in np.nonzero(tk >= 0)[0]}
    got = {(int(r), int(s)): int(k) for r, s, k in zip(ch.e_row, ch.e_side, ch.kind)}
    right = sum(1 for key, k in truth.items() if got.get(key) == k)
    confusion = {}
    for key, k in truth.items():
        name = f"{KIND_NAMES[k]}->{KIND_NAMES[got[key]] if key in got else 'none'}"
        confusion[name] = confusion.get(name, 0) + 1
    extra = sum(1 for key in got if key not in truth)
    share = right / len(truth) if truth else float("nan")
    return {
        "events": len(truth),
        "correct_share": share,
        "r3_pass": bool(share >= 0.98),
        "unmatched_classified": extra,
        "confusion": dict(sorted(confusion.items())),
    }


def recovery_check(true: Model, est: Model, min_events: int = 1000) -> dict:
    """R1 and R2 of the specification on the cells of the L, C and M intensities."""
    cnt = est.count
    t = est.time_s[None].repeat(3, axis=0)
    lam_true = true.lam
    big = cnt >= min_events
    with np.errstate(divide="ignore", invalid="ignore"):
        rel = np.abs(cnt / t / lam_true - 1)
    r1_share = float((rel[big] <= 0.05).mean()) if big.any() else float("nan")
    mid = (cnt >= 100) & (t > 0)
    lo, hi = poisson_ci(cnt[mid], t[mid])
    cover = (lo <= lam_true[mid]) & (lam_true[mid] <= hi)
    r2_share = float(cover.mean()) if mid.any() else float("nan")
    return {
        "cells_1000": int(big.sum()),
        "share_within_5_percent": r1_share,
        "r1_pass": bool(r1_share >= 0.95),
        "cells_100": int(mid.sum()),
        "coverage_95": r2_share,
        "r2_pass": bool(0.90 <= r2_share <= 0.99),
        "max_relative_error_1000": float(rel[big].max()) if big.any() else None,
    }


# ---------------------------------------------------------------------------
# Real-data analysis
# ---------------------------------------------------------------------------


def load_day(processed: Path, day: str):
    book = pd.read_parquet(processed / f"book_top_{day}.parquet")
    events = pd.read_parquet(processed / f"trade_events_{day}.parquet")
    return book, events


def counts_json(ch: Changes) -> dict:
    k = np.bincount(ch.kind, minlength=len(KIND_NAMES))
    rem = np.isin(ch.kind, (K_C, K_M, K_DEP_C, K_DEP_M))
    return {
        **{KIND_NAMES[i]: int(k[i]) for i in range(len(KIND_NAMES))},
        "ambiguous": int(ch.e_ambiguous.sum()),
        "ambiguous_share_of_removals": float(ch.e_ambiguous[rem].mean()),
        "hours": float(ch.dt.sum() / US / 3600 / 2),
    }


def model_json(m: Model) -> dict:
    lo, hi = poisson_ci(m.count, m.time_s[None])
    cells = []
    for r in range(3):
        for s in range(2):
            for n in range(1, NMAX + 1):
                if m.time_s[n, r, s] <= 0:
                    continue
                cells.append(
                    {
                        "units": n,
                        "opposite_regime": ("small", "usual", "large")[r],
                        "spread": ("one_tick", "wider")[s],
                        "seconds": round(float(m.time_s[n, r, s]), 3),
                        **{
                            TYPE_NAMES[x]: {
                                "events": int(m.count[x, n, r, s]),
                                "rate": round(float(m.lam[x, n, r, s]), 6),
                                "interval": [
                                    round(float(lo[x, n, r, s]), 6),
                                    round(float(hi[x, n, r, s]), 6),
                                ],
                            }
                            for x in (L, C, M)
                        },
                    }
                )
    dep = m.depletion
    return {
        **m.to_json(),
        "cells": cells,
        "depletion_distance_ticks": {
            str(int(g)): int((dep[:, 0] == g).sum()) for g in np.unique(dep[:, 0])[:10]
        },
        "depletion_new_size_units_median": float(np.median(dep[:, 1])),
        "inside_insertions": int(len(m.inside)),
        "size_units_mean": {
            TYPE_NAMES[i]: float(np.mean(m.sizes[i])) for i in range(3)
        },
    }


# ---------------------------------------------------------------------------
# Jobs (one day each, so nothing large crosses between processes)
# ---------------------------------------------------------------------------

ALL_DAYS = TRAIN_DAYS + TEST_DAYS


def _aes_job(args):
    processed, day, amb = args
    b, e = load_day(processed, day)
    ch = classify(b, e, amb)
    return aes_sums(ch), counts_json(ch)


def _tally_job(args):
    processed, day, amb, aes = args
    b, e = load_day(processed, day)
    return tally(classify(b, e, amb), aes)


def _data_stats_job(args):
    processed, day = args
    b, e = load_day(processed, day)
    return day_stats(b, e)


def _sim_day_job(args):
    """Simulate the segments of one real day; return its statistics, and for the recovery
    also its tally, AES sums and classification accuracy."""
    model, processed, day, seed, size_model, recover = args
    b, _ = load_day(processed, day)
    segs = segments_of(b, model.aes)
    parts = [
        frames(*simulate_segment(model, sg, list(seed) + [sg.segment], size_model), sg.segment, model.aes)
        for sg in segs
    ]
    book = pd.concat([p[0] for p in parts], ignore_index=True)
    ev = pd.concat([p[1] for p in parts], ignore_index=True)
    ev = ev.sort_values("local_ts_us", kind="stable").reset_index(drop=True)
    st = day_stats(book, ev)
    if not recover:
        return st, len(book)
    ch = classify(book, ev)
    return st, len(book), tally(ch, model.aes), aes_sums(ch), classification_accuracy(book, ch)


def _pool(workers):
    return ProcessPoolExecutor(max_workers=workers)


def fit(processed: Path, days, workers: int, amb: int = M, log=print):
    with _pool(workers) as ex:
        res = list(ex.map(_aes_job, [(processed, d, amb) for d in days]))
        aes = sum(r[0][0] for r in res) / sum(r[0][1] for r in res)
        log(f"AES {aes:.2f} over {len(days)} days")
        tallies = list(ex.map(_tally_job, [(processed, d, amb, aes) for d in days]))
    t = tallies[0]
    for x in tallies[1:]:
        t = t + x
    return model_from(t, aes), {d: r[1] for d, r in zip(days, res)}


def data_statistics(processed: Path, days, workers: int) -> dict:
    with _pool(workers) as ex:
        st = list(ex.map(_data_stats_job, [(processed, d) for d in days]))
    return statistics(st)


def model_statistics(model, processed, days, workers, size_model, tag) -> tuple[dict, int]:
    jobs = [
        (model, processed, d, [SEED, tag, ALL_DAYS.index(d)], size_model, False)
        for d in days
    ]
    with _pool(workers) as ex:
        res = list(ex.map(_sim_day_job, jobs))
    return statistics([r[0] for r in res]), int(sum(r[1] for r in res))


# ---------------------------------------------------------------------------
# The current agent model on the same statistics (V2–V4)
# ---------------------------------------------------------------------------

AGENT_SEEDS = list(range(3000, 3020))
AGENT_STEPS = 200_000


def agent_intervals(mids: np.ndarray, ofi: np.ndarray, per: int = 10):
    """Mid changes over intervals of ``per`` samples and the order-flow imbalance of the same
    intervals. ``ofi[j]`` is summed over the events after sample j − 1 up to sample j, so the
    change from sample per·i to per·(i + 1) pairs with ``ofi[per·i + 1 … per·(i + 1)]``."""
    k = (len(mids) - 1) // per
    dp = np.diff(mids[: k * per + 1 : per])
    x = ofi[1 : k * per + 1].reshape(k, per).sum(axis=1)
    return dp, x


def _agent_job(seed):
    from sentinel_analysis import engine

    r = engine.run_simulation(seed=seed, steps=AGENT_STEPS)
    mids = r.mids
    dp, x = agent_intervals(mids, r.ofi)
    n60 = len(mids) // 600
    m60 = mids[: n60 * 600 : 600]
    return {
        "ofi": np.array([len(x), x.sum(), dp.sum(), (x * x).sum(), (dp * dp).sum(), (x * dp).sum()]),
        "rv1": np.array([(dp**2).sum(), len(dp) * 1.0]),
        "rv60": np.array([(np.diff(m60) ** 2).sum(), (len(m60) - 1) * 60.0]),
        "spread": r.spread_counts,
        "seconds": len(mids) / 10.0,
    }


def agent_statistics(workers: int) -> dict:
    with _pool(workers) as ex:
        res = list(ex.map(_agent_job, AGENT_SEEDS))
    ofi = sum(r["ofi"] for r in res)
    rv1 = sum(r["rv1"] for r in res)
    rv60 = sum(r["rv60"] for r in res)
    sp = sum(r["spread"] for r in res)
    return {
        "seeds": [AGENT_SEEDS[0], AGENT_SEEDS[-1]],
        "steps": AGENT_STEPS,
        "simulated_hours": float(sum(r["seconds"] for r in res) / 3600),
        "wide_spread_share": float(sp[2:].sum() / sp.sum()),
        "one_tick_spread_share": float(sp[1] / sp.sum()),
        "ofi_r2_1s": float(_r2(ofi)),
        "rv_1s": float(rv1[0] / rv1[1]),
        "rv_60s": float(rv60[0] / rv60[1]),
        "units": "simulation ticks; lots",
    }


# ---------------------------------------------------------------------------
# Analysis and recovery
# ---------------------------------------------------------------------------


def _plain(x):
    if isinstance(x, dict):
        return {str(k): _plain(v) for k, v in x.items()}
    if isinstance(x, (list, tuple)):
        return [_plain(v) for v in x]
    if isinstance(x, (np.floating, float)):
        v = float(x)
        return None if not math.isfinite(v) else round(v, 6)
    if isinstance(x, (np.integer,)):
        return int(x)
    if isinstance(x, np.bool_):
        return bool(x)
    return x


def write_json(path: Path, obj: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(_plain(obj), indent=1, sort_keys=True) + "\n", encoding="utf-8")


SIZE_TAG = {"unit": 1, "empirical": 2}


def analyse(processed: Path, workers: int, log=print) -> dict:
    model, counts = fit(processed, TRAIN_DAYS, workers, C, log)
    log("fitted; ambiguous-as-market sensitivity")
    model_m, _ = fit(processed, TRAIN_DAYS, workers, M, log)
    log("data statistics")
    train = data_statistics(processed, TRAIN_DAYS, workers)
    test = data_statistics(processed, TEST_DAYS, workers)
    out = {
        "train_days": TRAIN_DAYS,
        "test_days": TEST_DAYS,
        "classification": counts,
        "model": model_json(model),
        "sensitivity_ambiguous_as_market": {
            "aes": model_m.aes,
            "market_events": int(model_m.count[M].sum()),
            "cancel_events": int(model_m.count[C].sum()),
            "market_events_main": int(model.count[M].sum()),
            "cancel_events_main": int(model.count[C].sum()),
        },
        "data": {"train": train, "test": test},
        "models": {},
    }
    for size_model in ("unit", "empirical"):
        log(f"simulating {size_model} on train and test days")
        s_train, r_train = model_statistics(
            model, processed, TRAIN_DAYS, workers, size_model, SIZE_TAG[size_model]
        )
        s_test, r_test = model_statistics(
            model, processed, TEST_DAYS, workers, size_model, 10 + SIZE_TAG[size_model]
        )
        out["models"][size_model] = {
            "train": s_train,
            "test": s_test,
            "rows": [r_train, r_test],
            "criteria_train": criteria(s_train, train, train),
            "criteria_test": criteria(s_test, test, train),
        }
    pu = out["models"]["unit"]["criteria_train"]["passed"]
    pe = out["models"]["empirical"]["criteria_train"]["passed"]
    main = "empirical" if pe > pu else "unit"
    out["main_size_model"] = main
    out["main_passes_on_test"] = out["models"][main]["criteria_test"]["all_pass"]
    log("agent model")
    try:
        out["agent_model"] = agent_statistics(workers)
    except Exception as exc:  # the engine library is optional
        out["agent_model"] = {"unavailable": str(exc)}
    return out


def recovery(processed: Path, workers: int, log=print) -> dict:
    """R1–R3: simulate the fitted unit-jump model over the training days' segments, then
    classify and estimate again (regime thresholds held at the true values, so cells
    compare)."""
    true, _ = fit(processed, TRAIN_DAYS, workers, C, log)
    jobs = [
        (true, processed, d, [SEED, 99, ALL_DAYS.index(d)], "unit", True)
        for d in TRAIN_DAYS
    ]
    with _pool(workers) as ex:
        res = list(ex.map(_sim_day_job, jobs))
    t = res[0][2]
    for r in res[1:]:
        t = t + r[2]
    aes_hat = sum(r[3][0] for r in res) / sum(r[3][1] for r in res)
    est = model_from(t, true.aes, (true.small, true.usual))
    acc_events = sum(r[4]["events"] for r in res)
    correct = sum(r[4]["correct_share"] * r[4]["events"] for r in res)
    confusion: dict = {}
    for r in res:
        for k, v in r[4]["confusion"].items():
            confusion[k] = confusion.get(k, 0) + v
    share = correct / acc_events
    return {
        "true_aes": true.aes,
        "estimated_aes": aes_hat,
        "aes_relative_error": abs(aes_hat / true.aes - 1),
        "simulated_rows": int(sum(r[1] for r in res)),
        "rates": recovery_check(true, est),
        "classification": {
            "events": acc_events,
            "correct_share": share,
            "r3_pass": bool(share >= 0.98),
            "unmatched_classified": sum(r[4]["unmatched_classified"] for r in res),
            "confusion": dict(sorted(confusion.items())),
        },
    }


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--processed", type=Path, default=Path("data/processed/tardis/deribit"))
    ap.add_argument("--out", type=Path)
    ap.add_argument("--recovery", type=Path)
    ap.add_argument("--workers", type=int, default=min(6, os.cpu_count() or 1))
    a = ap.parse_args(argv)
    if a.recovery:
        write_json(a.recovery, recovery(a.processed, a.workers))
    if a.out:
        write_json(a.out, analyse(a.processed, a.workers))


if __name__ == "__main__":
    main()
