"""A queue-reactive model of both best quotes with observed jumps and memory of the last move.

The model of `queue_reactive` treats the two touches separately, with unit jumps and no memory.
Here one event is one change of the book's best quotes, both sides together. Its rate and its
outcome depend on the state before it: both touch sizes, the spread, the sign of the last mid
move and whether that move is less than a second old. Outcomes are drawn from the observed
changes in the same state. The deciding check is the model estimated on the six training days
against the six test days. A second model, estimated on the days just before each test day, is
reported beside it: it was chosen after the test days' statistics were known.

    python -m sentinel_analysis.empirical.touch_transitions --recovery \\
        --out docs/evidence/touch-transitions-recovery.json
    python -m sentinel_analysis.empirical.touch_transitions \\
        --processed data/processed/tardis/deribit --out docs/evidence/touch-transitions.json
"""

from __future__ import annotations

import argparse
import math
import os
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd

from sentinel_analysis.empirical import queue_reactive as qr
from sentinel_analysis.empirical.microstructure import TEST_DAYS, TICK, TRAIN_DAYS, US

SIZE_LIMITS = np.array([1 / 16, 1 / 4, 1.0, 4.0, 16.0])  # times the median touch size
SPREAD_LIMITS = np.array([2, 3, 4, 7])  # classes 1, 2, 3, 4-6, 7 or more ticks
N_SIZE, N_SPREAD, N_MEMORY = len(SIZE_LIMITS) + 1, len(SPREAD_LIMITS) + 1, 4
SHAPE = (N_SIZE, N_SIZE, N_SPREAD, N_MEMORY)  # own size, opposite size, spread, memory
CELLS = int(np.prod(SHAPE))
RECENT_US = 1_000_000  # a mid move younger than this counts as recent
MIN_CELL_S = 60.0  # a state is used as it is if seen this long or with this many changes
MIN_CELL_EVENTS = 100
RESERVOIR = 2000  # quiet outcomes kept per state
WINDOWS = (1, 2, 3, 5)
SEED = [69, 3]
QUIET, MOVE = 0, 1
ALL_DAYS = TRAIN_DAYS + TEST_DAYS
# Days no model or choice had used when both versions of the model were fixed.
UNSEEN_DAYS = ["2025-07-01", "2025-08-01", "2025-09-01", "2025-10-01", "2025-11-01", "2026-12-01"]
CALENDAR = sorted(ALL_DAYS + UNSEEN_DAYS)
UNSEEN_WINDOW = 3  # the window chosen on the training days
UNSEEN_SIZE_LIMIT = 0.137273  # the limit used on the test days

# Columns of an outcome, from the side the state is written from ("own"; prices outward
# negative): price changes in ticks, or, if one quote alone moves into the spread, as a share
# of the spread less one tick; each size after the change, as a ratio (at most 1) if it
# fell at an unchanged price, as minus the increase if it rose at an unchanged price, as the
# new size if the price changed; and the size of the aggressive order that hit the own or the
# opposite touch over the quantity that left the touch (at least 1; 0: none).
D_OWN, D_OPP, Z_OWN, Z_OPP, HIT_OWN, HIT_OPP = range(6)


def size_class(q, median: float):
    return np.searchsorted(SIZE_LIMITS, np.asarray(q) / median, side="right")


def spread_class(s):
    return np.searchsorted(SPREAD_LIMITS, np.asarray(s), side="right")


def memory_class(sign, recent):
    """0, 1: last mid move down (old, recent); 2, 3: up, from the bid's side."""
    return 2 * (np.asarray(sign) > 0) + np.asarray(recent)


def price_code(change, other, spread):
    return np.where((change > 0) & (other == 0), change / np.maximum(spread - 1, 1), change)


def price_change(code: float, other: float, spread: int) -> int:
    """Inverse of `price_code`, for another spread; a lone inward move is at least a tick."""
    if code > 0 and other == 0:
        return max(1, round(code * (spread - 1)))
    return int(code)


def size_code(moved, before, after):
    return np.where(moved != 0, after, np.where(after <= before, after / before, before - after))


def size_after(moved: int, before: float, code: float) -> float:
    """Inverse of `size_code`, for another size before; at least 1."""
    if moved:
        return code
    return max(before * code if code > 0 else before - code, 1.0)


def reflect_memory(m):
    return (np.asarray(m) + 2) % 4


def reflect_outcomes(o: np.ndarray) -> np.ndarray:
    return o[:, [D_OPP, D_OWN, Z_OPP, Z_OWN, HIT_OPP, HIT_OWN]]


# ---------------------------------------------------------------------------
# Rows to transitions
# ---------------------------------------------------------------------------


@dataclass
class Transitions:
    """Time in each state and the changes of one or more days, from the bid's side.

    An interval is split at the moment the last mid move stops being recent, so `time_s`
    has up to two entries per row."""

    t_q: np.ndarray  # (k, 2) bid and ask size, of each stretch of time
    t_spread: np.ndarray
    t_memory: np.ndarray
    t_seconds: np.ndarray
    e_q: np.ndarray  # the same of each change, before it
    e_spread: np.ndarray
    e_memory: np.ndarray
    outcome: np.ndarray  # (n, 6)
    matched: int = 0  # aggressive orders matched to a row


def match_orders(xt, removed_bid, removed_ask, events: pd.DataFrame):
    """Size of the aggressive order behind each row's decrease on each side (0: none). An
    order belongs to the first row at its millisecond whose decrease it covers."""
    out = np.zeros((len(xt), 2))
    ts = events["ts_us"].to_numpy(np.int64)
    side = events["side"].to_numpy()
    size = events["size"].to_numpy(np.float64)
    for j, (hitter, removed) in enumerate((("sell", removed_bid), ("buy", removed_ask))):
        h = side == hitter
        hts, hsz = ts[h], size[h]
        if not len(hts):
            continue
        idx = np.nonzero(removed > 0)[0]
        pos = np.minimum(np.searchsorted(hts, xt[idx], side="left"), len(hts) - 1)
        good = (hts[pos] == xt[idx]) & (hsz[pos] >= removed[idx] * (1 - qr.EPS))
        rows, orders = idx[good], pos[good]
        _, first = np.unique(orders, return_index=True)
        out[rows[first], j] = hsz[orders[first]]
    return out


def transitions(book: pd.DataFrame, events: pd.DataFrame) -> Transitions:
    lt = book["local_ts_us"].to_numpy(np.int64)
    xt = book["ts_us"].to_numpy(np.int64)
    seg = book["segment"].to_numpy(np.int64)
    bp = book["bid_px"].to_numpy(np.float64) / TICK
    ap = book["ask_px"].to_numpy(np.float64) / TICK
    bq = book["bid_sz"].to_numpy(np.float64)
    aq = book["ask_sz"].to_numpy(np.float64)
    ok = np.isfinite(bp) & np.isfinite(ap) & (bq > 0) & (aq > 0) & (ap > bp)
    ok &= np.isfinite(bq) & np.isfinite(aq)
    bp = np.where(ok, np.rint(bp), 0).astype(np.int64)
    ap = np.where(ok, np.rint(ap), 0).astype(np.int64)
    pair = (seg[1:] == seg[:-1]) & ok[:-1] & ok[1:]
    db, da = np.diff(bp), np.diff(ap)
    dmid = np.where(pair, db + da, 0)

    # The last mid move before each row's interval, within the segment.
    moved = np.concatenate([[0], np.where(dmid != 0, np.arange(1, len(lt)), 0)])
    last = np.maximum.accumulate(moved)
    start = np.maximum.accumulate(np.where(np.r_[True, seg[1:] != seg[:-1]], np.arange(len(lt)), 0))
    known = (last > start)[:-1]
    sign = np.where(known, np.sign(dmid[np.maximum(last, 1) - 1])[:-1], 0)
    expires = np.where(known, lt[last][:-1] + RECENT_US, lt[:-1])

    use = pair & known
    t0, t1 = lt[:-1][use], lt[1:][use]
    cut = np.clip(expires[use], t0, t1)
    q = np.column_stack([bq[:-1], aq[:-1]])[use]
    sp, sg = (ap - bp)[:-1][use], sign[use]
    stretch = np.concatenate([(cut - t0), (t1 - cut)]) / US
    recent = np.repeat([1, 0], len(t0))
    keep = stretch > 0

    change = (db[use] != 0) | (da[use] != 0) | (np.diff(bq)[use] != 0) | (np.diff(aq)[use] != 0)
    b0, b1, a0, a1 = bq[:-1][use], bq[1:][use], aq[:-1][use], aq[1:][use]
    ddb, dda = db[use], da[use]
    gone_b = np.where(ddb < 0, b0, np.where((ddb == 0) & (b1 < b0), b0 - b1, 0.0))
    gone_a = np.where(dda > 0, a0, np.where((dda == 0) & (a1 < a0), a0 - a1, 0.0))
    hit = match_orders(xt[1:][use], gone_b, gone_a, events)
    outcome = np.column_stack([
        price_code(ddb, -dda, sp), price_code(-dda, ddb, sp),
        size_code(ddb, b0, b1), size_code(dda, a0, a1),
        hit[:, 0] / np.maximum(gone_b, qr.EPS), hit[:, 1] / np.maximum(gone_a, qr.EPS),
    ])
    return Transitions(
        np.concatenate([q, q])[keep], np.tile(sp, 2)[keep],
        memory_class(np.tile(sg, 2), recent)[keep], stretch[keep],
        q[change], sp[change], memory_class(sg, t1 <= expires[use])[change],
        outcome[change], int((hit > 0).sum()),
    )


# ---------------------------------------------------------------------------
# Estimation
# ---------------------------------------------------------------------------


def cells(own, opp, spread, memory, median: float) -> np.ndarray:
    return np.ravel_multi_index(
        (size_class(own, median), size_class(opp, median), spread_class(spread), memory), SHAPE)


@dataclass
class Tally:
    """Time, counts and outcomes by state of one or more days."""

    time_s: np.ndarray  # (CELLS,)
    count: np.ndarray  # (2, CELLS): quiet rows, rows that move a price
    outcomes: list  # [quiet, move], each a list of CELLS arrays (k, 6)


def tally(tr: Transitions, median: float, seed=0, reservoir: int = RESERVOIR) -> Tally:
    """Both reflections of every state are counted, so the two sides share one model."""
    time_s = np.zeros(CELLS)
    for own, opp, mem in ((0, 1, tr.t_memory), (1, 0, reflect_memory(tr.t_memory))):
        c = cells(tr.t_q[:, own], tr.t_q[:, opp], tr.t_spread, mem, median)
        time_s += np.bincount(c, weights=tr.t_seconds, minlength=CELLS)
    c = np.concatenate([
        cells(tr.e_q[:, 0], tr.e_q[:, 1], tr.e_spread, tr.e_memory, median),
        cells(tr.e_q[:, 1], tr.e_q[:, 0], tr.e_spread, reflect_memory(tr.e_memory), median),
    ])
    out = np.concatenate([tr.outcome, reflect_outcomes(tr.outcome)])
    kind = np.where((out[:, D_OWN] != 0) | (out[:, D_OPP] != 0), MOVE, QUIET)
    rng = np.random.default_rng(seed)
    count = np.zeros((2, CELLS))
    outcomes = []
    for k in (QUIET, MOVE):
        idx = np.nonzero(kind == k)[0]
        count[k] = np.bincount(c[idx], minlength=CELLS)
        idx = idx[rng.permutation(len(idx))]
        idx = idx[np.argsort(c[idx], kind="stable")]
        ends = np.cumsum(count[k]).astype(np.int64)
        starts = ends - count[k].astype(np.int64)
        cap = reservoir if k == QUIET else len(out)
        outcomes.append([out[idx[a : min(b, a + cap)]] for a, b in zip(starts, ends)])
    return Tally(time_s, count, outcomes)


def merge(ts: list[Tally], seed=0, reservoir: int = RESERVOIR) -> Tally:
    """Sum of tallies; quiet outcomes drawn from the days in proportion to their counts."""
    rng = np.random.default_rng(seed)
    count = sum(t.count for t in ts)
    quiet = []
    for c in range(CELLS):
        n = np.array([t.count[QUIET][c] for t in ts])
        if n.sum() <= reservoir:
            quiet.append(np.concatenate([t.outcomes[QUIET][c] for t in ts]))
            continue
        share = rng.multinomial(reservoir, n / n.sum())
        quiet.append(np.concatenate([
            t.outcomes[QUIET][c][rng.integers(0, max(len(t.outcomes[QUIET][c]), 1), k)]
            for t, k in zip(ts, share) if k]))
    move = [np.concatenate([t.outcomes[MOVE][c] for t in ts]) for c in range(CELLS)]
    return Tally(sum(t.time_s for t in ts), count, [quiet, move])


@dataclass
class Model:
    median: float
    rate: np.ndarray  # (2, CELLS) per second, after the fallback
    outcomes: list  # [quiet, move], per state, after the fallback
    level: np.ndarray  # (CELLS,) 0: the state itself, 1-3: coarser states


def model_from(t: Tally, median: float, min_s: float = MIN_CELL_S, seed=0) -> Model:
    """States seen for less than `min_s` and with fewer than MIN_CELL_EVENTS changes use the
    first coarser state seen enough:
    without the opposite size, then without the own size, then without the memory."""
    rng = np.random.default_rng(seed)
    grid = np.arange(CELLS).reshape(SHAPE)
    rate = np.zeros((2, CELLS))
    level = np.zeros(CELLS, dtype=np.int64)
    outcomes = [[None] * CELLS, [None] * CELLS]
    pooled: dict = {}
    for c in range(CELLS):
        own, opp, sp, mem = np.unravel_index(c, SHAPE)
        every = slice(None)
        groups = ((own, opp, sp, mem), (own, every, sp, mem), (every, every, sp, mem),
                  (every, every, sp, every))
        for lv, g in enumerate(groups):
            members = np.atleast_1d(grid[g]).ravel()
            seconds = t.time_s[members].sum()
            n_seen = t.count[:, members].sum()
            if seconds >= min_s or n_seen >= MIN_CELL_EVENTS or lv == 3:
                break
        level[c] = lv
        key = (lv, int(members[0]))
        if key not in pooled:
            res = []
            for k in (QUIET, MOVE):
                n = t.count[k][members]
                if k == MOVE or n.sum() <= RESERVOIR or len(members) == 1:
                    res.append(np.concatenate([t.outcomes[k][m] for m in members]))
                else:
                    share = rng.multinomial(RESERVOIR, n / n.sum())
                    res.append(np.concatenate([
                        t.outcomes[k][m][rng.integers(0, len(t.outcomes[k][m]), s)]
                        for m, s in zip(members, share) if s]))
            pooled[key] = res
        for k in (QUIET, MOVE):
            outcomes[k][c] = pooled[key][k]
            rate[k, c] = t.count[k][members].sum() / seconds if seconds > 0 else 0.0
    return Model(median, rate, outcomes, level)


# ---------------------------------------------------------------------------
# Simulation
# ---------------------------------------------------------------------------


@dataclass
class Start:
    segment: int
    start_us: int
    end_us: int
    bid: int
    ask: int
    bq: float
    aq: float


def starts_of(book: pd.DataFrame) -> list[Start]:
    """The first touch and the length of each segment, all a simulation takes from a day."""
    out = []
    for s in qr.segments_of(book, 1.0):
        out.append(Start(s.segment, s.start_us, s.end_us, s.bid, s.ask,
                         float(s.bid_units), float(s.ask_units)))
    return out


def simulate_segment(model: Model, seg: Start, seed):
    """Rows (time, bid, size, ask, size) and aggressive orders of one simulated segment."""
    rng = np.random.default_rng(seed)
    rnd = qr._Rand(rng)
    rate = model.rate.tolist()
    table = model.outcomes  # arrays: as lists they would take gigabytes per process
    limits = (SIZE_LIMITS * model.median).tolist()
    spreads = SPREAD_LIMITS.tolist()
    n2, n3 = N_SPREAD * N_MEMORY, N_MEMORY

    def cls(x, lim):
        k = 0
        for v in lim:
            if x < v:
                break
            k += 1
        return k

    t, end = float(seg.start_us), float(seg.end_us)
    bid, ask, bq, aq = seg.bid, seg.ask, seg.bq, seg.aq
    up, expires = rnd.u() < 0.5, t  # no mid move seen yet: a drawn sign, not recent
    rows, trades = [(int(t), bid, bq, ask, aq)], []
    while True:
        recent = t < expires
        c = ((cls(bq, limits) * N_SIZE + cls(aq, limits)) * n2 + cls(ask - bid, spreads) * n3
             + (2 if up else 0) + (1 if recent else 0))
        quiet, move = rate[QUIET][c], rate[MOVE][c]
        total = quiet + move
        step = -math.log(1.0 - rnd.u()) / total * US if total > 0 else math.inf
        if recent and t + step >= expires:
            t = expires  # the state changes first; the waiting time has no memory
            continue
        t += step
        if t > end:
            break
        kind = MOVE if rnd.u() * total < move else QUIET
        outcomes = table[kind][c]
        o = outcomes[rnd.pick(len(outcomes))].tolist()
        db = price_change(o[D_OWN], o[D_OPP], ask - bid)
        da = -price_change(o[D_OPP], o[D_OWN], ask - bid)
        if ask + da - bid - db < 1:
            continue  # only where the spread's class holds several spreads
        ts = int(t)
        bq1 = size_after(db, bq, o[Z_OWN])
        aq1 = size_after(da, aq, o[Z_OPP])
        if o[HIT_OWN] > 0:
            gone = bq if db else bq - bq1
            trades.append((ts, "sell", o[HIT_OWN] * gone, bid, bq, ask, aq))
        if o[HIT_OPP] > 0:
            gone = aq if da else aq - aq1
            trades.append((ts, "buy", o[HIT_OPP] * gone, bid, bq, ask, aq))
        bq, aq = bq1, aq1
        bid += db
        ask += da
        if db + da:
            up, expires = db + da > 0, ts + RECENT_US
        rows.append((ts, bid, bq, ask, aq))
    return rows, trades


def frames(rows, trades, segment: int) -> tuple[pd.DataFrame, pd.DataFrame]:
    r = [(*row, 0, 0) for row in rows]
    return qr.frames(r, trades, segment, 1.0)


def simulate_day(model: Model, segs: list[Start], seed) -> tuple[pd.DataFrame, pd.DataFrame]:
    parts = [frames(*simulate_segment(model, s, list(seed) + [s.segment]), s.segment)
             for s in segs]
    book = pd.concat([p[0] for p in parts], ignore_index=True)
    ev = pd.concat([p[1] for p in parts], ignore_index=True)
    return book, ev.sort_values("local_ts_us", kind="stable").reset_index(drop=True)


# ---------------------------------------------------------------------------
# Walk-forward estimation
# ---------------------------------------------------------------------------


def window_before(day: str, w: int, days=ALL_DAYS) -> list[str]:
    """The last w days before `day` (fewer at the start); never the day itself."""
    i = days.index(day)
    return list(days[max(0, i - w) : i])


def choose_window(day_stats: dict, days=TRAIN_DAYS, windows=WINDOWS) -> tuple[int, dict]:
    """The window whose pooled data statistics are nearest the next day's, on the training
    days only; ties go to the longer window."""
    keys = ("rv_1s", "rv_60s", "wide_spread_share")
    single = {d: qr.statistics([day_stats[d]], boot=2) for d in days[1:]}
    loss = {}
    for w in windows:
        err = []
        for d in days[1:]:
            p = qr.statistics([day_stats[x] for x in window_before(d, w, days)], boot=2)
            err += [abs(math.log(p[k] / single[d][k])) for k in keys]
        loss[w] = float(np.mean(err))
    best = min(loss.values())
    return max(w for w in windows if loss[w] == best), loss


def day_seed(day: str) -> int:
    return (ALL_DAYS + UNSEEN_DAYS).index(day)


def median_touch(days: list) -> float:
    """Time-weighted median touch size of the days' statistics."""
    return float(qr.statistics(days, boot=2)["size_median"])


def _tally_job(args):
    processed, day, median = args
    b, e = qr.load_day(Path(processed), day)
    return tally(transitions(b, e), median, [*SEED, day_seed(day)])


def _stats_job(args):
    processed, day = args
    return qr.day_stats(*qr.load_day(Path(processed), day))


def estimate(processed, days, stats: dict, ex) -> Model:
    """The model of some days; `processed` is their folder, or a function from day to folder."""
    where = processed if callable(processed) else lambda _: processed
    median = median_touch([stats[d] for d in days])
    ts = list(ex.map(_tally_job, [(str(where(d)), d, median) for d in days]))
    return model_from(merge(ts, SEED), median, seed=SEED)


def _sim_job(args):
    model, processed, day, tag, recover = args
    b, _ = qr.load_day(Path(processed), day)
    book, ev = simulate_day(model, starts_of(b), [*SEED, tag, day_seed(day)])
    if not recover:
        return qr.day_stats(book, ev), len(book)
    tr = transitions(book, ev)
    return tally(tr, model.median), tr.matched, len(ev), len(book)


# ---------------------------------------------------------------------------
# Recovery and analysis
# ---------------------------------------------------------------------------


def rate_recovery(true: Model, t: Tally) -> dict:
    """Estimated against true rates; each change is counted in two states (reflection)."""
    err, inside, n100, n1000 = 0, 0, 0, 0
    worst = 0.0
    grid = np.arange(CELLS).reshape(SHAPE)
    mirror = np.transpose(grid, (1, 0, 2, 3))[:, :, :, [2, 3, 0, 1]].ravel()
    for k in (QUIET, MOVE):
        for c in range(CELLS):
            if c > mirror[c]:
                continue  # the same events seen from the other side
            own = 2 if c == mirror[c] else 1
            n, s, lam = t.count[k][c] / own, t.time_s[c] / own, true.rate[k, c]
            if n >= 100:
                n100 += 1
                lo, hi = qr.poisson_ci(np.array([n]), np.array([s]))
                inside += int(lo[0] <= lam <= hi[0])
            if n >= 1000:
                n1000 += 1
                e = abs(n / s / lam - 1)
                worst = max(worst, e)
                err += int(e <= 0.05)
    return {"states_1000": n1000, "share_within_5_percent": err / n1000,
            "rates_pass": err / n1000 >= 0.95, "max_relative_error_1000": worst,
            "states_100": n100, "coverage_95": inside / n100,
            "coverage_pass": 0.90 <= inside / n100 <= 0.99}


def recovery(processed: Path, workers: int) -> dict:
    with qr._pool(workers) as ex:
        stats = dict(zip(TRAIN_DAYS, ex.map(_stats_job, [(str(processed), d) for d in TRAIN_DAYS])))
        true = estimate(processed, TRAIN_DAYS, stats, ex)
        res = list(ex.map(_sim_job, [(true, str(processed), d, 99, True) for d in TRAIN_DAYS]))
    t = merge([r[0] for r in res])
    matched, orders = sum(r[1] for r in res), sum(r[2] for r in res)
    return {"rates": rate_recovery(true, t), "simulated_rows": sum(r[3] for r in res),
            "aggressive_orders": orders, "matched_share": matched / orders,
            "matching_pass": matched / orders >= 0.98}


def analyse(processed: Path, workers: int, log=print) -> dict:
    with qr._pool(workers) as ex:
        stats = dict(zip(ALL_DAYS, ex.map(_stats_job, [(str(processed), d) for d in ALL_DAYS])))
        w, loss = choose_window(stats)
        log(f"window {w} days, training losses {loss}")
        train = qr.statistics([stats[d] for d in TRAIN_DAYS])
        test = qr.statistics([stats[d] for d in TEST_DAYS])
        fixed = estimate(processed, TRAIN_DAYS, stats, ex)
        out = {"train_days": TRAIN_DAYS, "test_days": TEST_DAYS, "window_days": w,
               "window_losses": loss, "data": {"train": train, "test": test},
               "median_touch_train": fixed.median,
               "fallback_states_train": np.bincount(fixed.level, minlength=4).tolist(),
               "training_data_as_the_model": qr.criteria(train, test, train), "models": {}}

        def run(jobs):
            res = list(ex.map(_sim_job, jobs))
            return qr.statistics([r[0] for r in res]), sum(r[1] for r in res)

        s, n = run([(fixed, str(processed), d, 1, False) for d in TRAIN_DAYS])
        out["models"]["fixed_on_train"] = {"statistics": s, "rows": n,
                                           "criteria": qr.criteria(s, train, train)}
        log("fixed model on the training days done")
        s, n = run([(fixed, str(processed), d, 2, False) for d in TEST_DAYS])
        out["models"]["fixed_on_test"] = {"statistics": s, "rows": n,
                                          "criteria": qr.criteria(s, test, train)}
        jobs = [(estimate(processed, window_before(d, w), stats, ex), str(processed), d, 3, False)
                for d in TEST_DAYS]
        s, n = run(jobs)
        out["models"]["walk_forward_on_test"] = {"statistics": s, "rows": n,
                                                 "criteria": qr.criteria(s, test, train)}
    out["passes"] = out["models"]["fixed_on_test"]["criteria"]["all_pass"]
    out["note"] = ("passes refers to fixed_on_test; walk_forward_on_test is secondary: chosen after "
                   "the test days' statistics were known, and its windows hold earlier test days")
    return out


def point_statistics(day) -> dict:
    """Statistics of one day without intervals, for which one day has too few blocks."""
    return {k: v for k, v in qr.statistics([day], boot=2).items() if not k.endswith("_ci")}


def analyse_unseen(processed: Path, unseen: Path, workers: int, log=print) -> dict:
    """Both versions of the model on days that played no part in them: the one fixed on the
    training days on all six, the walk-forward one on those with three days before them."""

    def where(day: str) -> Path:
        return unseen if day in UNSEEN_DAYS else processed

    later = [d for d in UNSEEN_DAYS if CALENDAR.index(d) >= UNSEEN_WINDOW]
    windows = {d: window_before(d, UNSEEN_WINDOW, CALENDAR) for d in later}
    needed = sorted({*TRAIN_DAYS, *UNSEEN_DAYS, *(x for w in windows.values() for x in w)})
    with qr._pool(workers) as ex:
        stats = dict(zip(needed, ex.map(_stats_job, [(str(where(d)), d) for d in needed])))
        train = qr.statistics([stats[d] for d in TRAIN_DAYS])
        fixed = estimate(where, TRAIN_DAYS, stats, ex)
        out = {"train_days": TRAIN_DAYS, "unseen_days": UNSEEN_DAYS, "windows": windows,
               "size_limit": UNSEEN_SIZE_LIMIT, "median_touch_train": fixed.median,
               "fallback_states_train": np.bincount(fixed.level, minlength=4).tolist(),
               "data_by_day": {d: point_statistics(stats[d]) for d in UNSEEN_DAYS},
               "data": {}, "models": {}}
        for name, days, tag, model in (
            ("fixed", UNSEEN_DAYS, 4, lambda d: fixed),
            ("walk_forward", later, 5, lambda d: estimate(where, windows[d], stats, ex)),
        ):
            data = qr.statistics([stats[d] for d in days])
            res = list(ex.map(_sim_job, [(model(d), str(where(d)), d, tag, False) for d in days]))
            s = qr.statistics([r[0] for r in res])
            out["data"][name] = data
            out["models"][name] = {
                "days": days, "statistics": s, "rows": sum(r[1] for r in res),
                "criteria": qr.criteria(s, data, train, UNSEEN_SIZE_LIMIT)}
            log(f"{name} done")
    return out


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--processed", type=Path, default=Path("data/processed/tardis/deribit"))
    ap.add_argument("--recovery", action="store_true")
    ap.add_argument("--unseen", type=Path, help="folder of the processed unseen days")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=min(6, os.cpu_count() or 1))
    a = ap.parse_args(argv)
    if a.unseen:
        res = analyse_unseen(a.processed, a.unseen, a.workers)
    else:
        res = (recovery if a.recovery else analyse)(a.processed, a.workers)
    qr.write_json(a.out, res)


if __name__ == "__main__":
    main()
