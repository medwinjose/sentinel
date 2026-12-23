"""Which venue's price moves first: lead and lag between the prices of the same
perpetual on several exchanges, and each venue's share of the long-run price
moves.

The price is the last trade; the mid of the quotes is a check of the lags only,
because venues send quotes at fixed intervals of different length, which would
decide the shares. Every row has two times: the exchange's own (when the venue
published it) and the recorder's (when it arrived). Venues stand in different cities, so the
two answer different questions, and both are reported (docs/price-discovery.md).

Estimators:
- the covariance of the changes of two prices observed at different times, one
  moved in time (Hayashi-Yoshida; the shifted contrast of Hoffmann, Rosenbaum
  and Yoshida, 2013); the lag is where the correlation is highest, and the
  lead-lag ratio (Huth and Abergel, 2012) compares its squares on both sides;
- an error-correction model of all prices on a regular grid; the vector
  orthogonal to its adjustment coefficients gives each venue's weight in the
  long-run price (component share) and, with the covariance of the errors, its
  part of the variance of that price (information share, bounded by the
  orderings of the venues).

Statistics are summed over half-hour blocks, which are also what the bootstrap
resamples.

    python -m sentinel_analysis.empirical.price_discovery \
        --raw data/raw/tardis --out docs/evidence/price-discovery.json
    python -m sentinel_analysis.empirical.price_discovery --raw data/raw/tardis \
        --price quotes --out docs/evidence/price-discovery-quotes.json
    python -m sentinel_analysis.empirical.price_discovery --recovery recovery.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
from concurrent.futures import ProcessPoolExecutor
from functools import partial
from itertools import combinations, permutations
from pathlib import Path

import numpy as np
from scipy.signal import lfilter

from ..data import venue_quotes as vq
from .microstructure import TEST_DAYS, TRAIN_DAYS

DAYS = TRAIN_DAYS + TEST_DAYS
VENUES = ("binance-futures", "bybit", "okex-swap")
CLOCKS = ("exchange", "receive")
# OKX: servers and recorder in Hong Kong; recorder in Tokyo; both in Tokyo.
PERIODS = {
    "okx_and_recorder_in_hong_kong": DAYS[:6],
    "okx_in_hong_kong_recorder_in_tokyo": DAYS[6:9],
    "okx_and_recorder_in_tokyo": DAYS[9:],
}
BEFORE_MOVE, AFTER_MOVE = DAYS[:9], DAYS[9:]

FINE = 200  # every millisecond up to here
COARSE = 1000  # and every ten up to here
_SIDE = np.r_[np.arange(1, FINE + 1), np.arange(FINE + 10, COARSE + 1, 10)]
SHIFTS = np.r_[-_SIDE[::-1], 0, _SIDE]
CHUNK_CHANGES, CHUNK_ROWS = 256, 4096

STEPS = (10, 100, 1000)  # grid of the error-correction model, ms
MAIN_STEP = 10
LAGS = ((1, 1), (2, 2), (3, 3), (4, 5), (6, 10), (11, 20), (21, 50))
LAGS += ((51, 100), (101, 200), (201, 500))
MAX_LAG_MS = 5000
MIN_LAG_STEPS = 10

RESAMPLES = 5000
SEED = 71
FINDINGS = 7
CLOCK_TOLERANCE_MS = 5
MOVE_MARGIN_MS = 10
DAY_SHARE = 10 / 12


# ---------------------------------------------------------------------------
# Lead and lag
# ---------------------------------------------------------------------------


def shifted_covariance(tx, x, ty, y, length: int, shifts=SHIFTS) -> np.ndarray:
    """Σ over changes of x on (a, b] of Δx · (first y at or after b + h − last
    y at or before a + h), for each shift h: every change of y whose interval,
    moved back by h, overlaps (a, b]. Large at h > 0 if x moves first. Times
    are whole ms from the block's start; changes of x near an edge are left
    out so that y is known at every shift."""
    margin = int(np.max(np.abs(shifts)))
    a, b, dx = tx[:-1], tx[1:], np.diff(x)
    keep = (a >= margin) & (b <= length - margin) & (dx != 0)
    a, b, dx = a[keep], b[keep], dx[keep]
    # The price at each millisecond, and at the first observation from it on.
    before = np.repeat(y, np.diff(np.r_[ty, length + 1]))
    after = np.repeat(np.r_[y, y[-1]], np.diff(np.r_[-1, ty, length]))
    # A few changes at a time at every shift, which stays close in memory.
    out = np.zeros(len(shifts))
    for i in range(0, len(dx), CHUNK_CHANGES):
        c = slice(i, i + CHUNK_CHANGES)
        out += dx[c] @ (after[b[c, None] + shifts] - before[a[c, None] + shifts])
    return out


def pair_statistics(first, second, length: int) -> np.ndarray:
    """[RV of the first, RV of the second, shifted covariance at each shift].
    The sum runs over the changes of the less active of the two."""
    (tx, x), (ty, y) = first, second
    if len(x) <= len(y):
        u = shifted_covariance(tx, x, ty, y, length)
    else:
        u = shifted_covariance(ty, y, tx, x, length)[::-1]
    return np.r_[np.sum(np.diff(x) ** 2), np.sum(np.diff(y) ** 2), u]


def lag_and_ratio(sums: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Lag (ms, positive if the first leads) and lead-lag ratio from summed
    statistics, over the last axis."""
    u = sums[..., 2:]
    lag = SHIFTS[np.argmax(u, axis=-1)]
    fine = np.abs(SHIFTS) <= FINE
    square = u**2
    ahead = square[..., fine & (SHIFTS > 0)].sum(axis=-1)
    behind = square[..., fine & (SHIFTS < 0)].sum(axis=-1)
    return lag, ahead / behind


# ---------------------------------------------------------------------------
# Shares of price discovery
# ---------------------------------------------------------------------------


def lag_groups(step: int) -> list[tuple[int, int]]:
    longest = max(MIN_LAG_STEPS, MAX_LAG_MS // step)
    return [g for g in LAGS if g[1] <= longest]


def regression_moments(p: np.ndarray, groups) -> np.ndarray:
    """Cross products of [error corrections, lagged changes, changes] of one
    block, each demeaned within it, with the number of rows in front."""
    first, n = groups[-1][1] + 1, len(p)
    total, products = 0.0, 0.0
    for s in range(first, n, CHUNK_ROWS):
        e = min(s + CHUNK_ROWS, n)
        last = p[s - 1 : e - 1]
        lagged = [p[s - a : e - a] - p[s - b - 1 : e - b - 1] for a, b in groups]
        w = np.column_stack([last[:, :1] - last[:, 1:], *lagged, p[s:e] - last])
        total = total + w.sum(axis=0)
        products = products + w.T @ w
    rows = float(n - first)
    return np.r_[rows, (products - np.outer(total, total) / rows).ravel()]


def fit_shares(sums: np.ndarray, k: int) -> dict[str, np.ndarray]:
    """Component shares and the bounds and mean over orderings of the
    information shares from summed moments (over the last axis)."""
    n = sums[..., 0]
    m = math.isqrt(sums.shape[-1] - 1)
    s = sums[..., 1:].reshape(*sums.shape[:-1], m, m)
    r = m - k
    coef = np.linalg.solve(s[..., :r, :r], s[..., :r, r:])
    alpha_t = coef[..., : k - 1, :]  # one row per error correction
    omega = s[..., r:, r:] - np.swapaxes(s[..., :r, r:], -1, -2) @ coef
    omega = omega / n[..., None, None]
    return shares(alpha_t, omega)


def shares(alpha_t: np.ndarray, omega: np.ndarray) -> dict[str, np.ndarray]:
    k = omega.shape[-1]
    # The long-run effect of an error is proportional to the vector psi with
    # alpha' psi = 0: the errors that no adjustment takes back.
    psi = np.linalg.svd(alpha_t)[2][..., -1, :]
    psi = psi / psi.sum(axis=-1, keepdims=True)
    total = np.einsum("...i,...ij,...j->...", psi, omega, psi)
    parts = []
    for order in permutations(range(k)):
        o = list(order)
        f = np.linalg.cholesky(omega[..., o, :][..., :, o])
        part = np.einsum("...i,...ij->...j", psi[..., o], f) ** 2
        out = np.empty_like(psi)
        out[..., o] = part / total[..., None]
        parts.append(out)
    stack = np.stack(parts)
    return {
        "component": psi,
        "information_low": stack.min(axis=0),
        "information_high": stack.max(axis=0),
        "information_mean": stack.mean(axis=0),
    }


# ---------------------------------------------------------------------------
# One block, one day
# ---------------------------------------------------------------------------


def on_grid(t: np.ndarray, p: np.ndarray, length: int, step: int) -> np.ndarray:
    return p[np.searchsorted(t, np.arange(0, length + 1, step), side="right") - 1]


def block_statistics(series, length: int, steps=STEPS, lead=True) -> dict:
    """Statistics of one block and clock; series is one (times, prices) per
    venue as ``venue_quotes.changes`` returns them."""
    series = [(t, p - series[0][1][0]) for t, p in series]
    out = {}
    if lead:
        for i, j in combinations(range(len(series)), 2):
            out[f"pair_{i}_{j}"] = pair_statistics(series[i], series[j], length)
    for step in steps:
        grid = np.column_stack([on_grid(t, p, length, step) for t, p in series])
        out[f"grid_{step}"] = regression_moments(grid, lag_groups(step))
    return out


def day_statistics(day: str, raw: Path, price: str) -> list[dict]:
    quotes = [vq.load_quotes(raw, v, day) for v in VENUES]
    if price == "trades":
        prices = [vq.load_trades(raw, v, day) for v in VENUES]
        half_hours = vq.blocks(quotes, day, prices)
    else:
        prices = quotes
        half_hours = vq.blocks(quotes, day)
    out = []
    for number, start, end in half_hours:
        row = {"day": day, "block": number}
        for clock in CLOCKS:
            series = [
                vq.observations(q.clock(clock), q.price, start, end, q.spacing)
                for q in prices
            ]
            stats = block_statistics(series, end - start)
            row |= {f"{clock}/{name}": v for name, v in stats.items()}
            row[f"{clock}/changes"] = np.array(
                [float(np.count_nonzero(np.diff(p))) for _, p in series]
            )
        out.append(row)
    return out


# ---------------------------------------------------------------------------
# Intervals and findings
# ---------------------------------------------------------------------------


def block_weights(n: int, rng: np.random.Generator, resamples: int) -> np.ndarray:
    """How often each of n blocks is drawn, one row per resample."""
    return rng.multinomial(n, np.full(n, 1.0 / n), size=resamples).astype(float)


def interval(samples: np.ndarray, level: float = 0.95) -> list[float]:
    tail = 50.0 * (1.0 - level)
    return [float(v) for v in np.percentile(samples, [tail, 100.0 - tail])]


FINDING_LEVEL = 1.0 - 0.05 / FINDINGS


def summary(value, samples) -> dict:
    return {
        "value": float(value),
        "ci95": interval(samples),
        "ci_finding": interval(samples, FINDING_LEVEL),
    }


def leads(exchange_lag, ratio, receive_lag, daily_lags, sign: int) -> bool:
    """Does the first venue (sign +1) or the second (−1) lead: in exchange
    time by more than the clocks may be apart and with a ratio on its side,
    in receive time by any amount, and on ten days of twelve. Arguments are
    finding-level intervals and the lags by day in exchange time."""

    def low(ci):
        return ci[0] if sign > 0 else -ci[1]

    ratio_ok = ratio[0] > 1.0 if sign > 0 else ratio[1] < 1.0
    days = np.mean(sign * np.asarray(daily_lags) > 0)
    return bool(
        low(exchange_lag) > CLOCK_TOLERANCE_MS
        and ratio_ok
        and low(receive_lag) > 0
        and days >= DAY_SHARE - 1e-9
    )


def leader(pair: dict, names) -> str | None:
    e, r = pair["exchange"], pair["receive"]
    for sign, name in ((1, names[0]), (-1, names[1])):
        if leads(
            e["lag_ms"]["ci_finding"],
            e["ratio"]["ci_finding"],
            r["lag_ms"]["ci_finding"],
            list(e["lag_ms_by_day"].values()),
            sign,
        ):
            return name
    return None


def stack(rows: list[dict], key: str) -> np.ndarray:
    return np.array([r[key] for r in rows])


def lead_lag(rows, key, weights, days) -> dict:
    """Pooled lag and ratio of one pair on one clock, with intervals, and by
    day."""
    data = stack(rows, key)
    lag, ratio = lag_and_ratio(data.sum(axis=0))
    lags, ratios = lag_and_ratio(weights @ data)
    of_day = np.array([r["day"] for r in rows])
    total = data.sum(axis=0)
    rho = total[2:] / math.sqrt(total[0] * total[1])
    by_day = {d: lag_and_ratio(data[of_day == d].sum(axis=0)) for d in days}
    return {
        "lag_ms": summary(lag, lags),
        "ratio": summary(ratio, ratios),
        "correlation_at_lag": float(rho.max()),
        "correlation_at_zero": float(rho[SHIFTS == 0][0]),
        "lag_ms_by_day": {d: int(v[0]) for d, v in by_day.items()},
        "ratio_by_day": {d: float(v[1]) for d, v in by_day.items()},
        "_rho": rho,
        "_lags": lags,
    }


def pairs_result(rows, names, weights, days, curve: bool) -> dict:
    out = {}
    for i, j in combinations(range(len(names)), 2):
        pair = {c: lead_lag(rows, f"{c}/pair_{i}_{j}", weights, days) for c in CLOCKS}
        for c in CLOCKS:
            rho = pair[c].pop("_rho")
            pair[c].pop("_lags")
            if curve:
                pair[c]["correlation"] = [float(v) for v in rho]
        out[f"{names[i]}/{names[j]}"] = pair
    return out


def shares_result(rows, names, weights, days, step) -> dict:
    """Shares on both clocks with intervals, and the differences between the
    component shares in the order of the exchange clock's point values."""
    k = len(names)
    out, fits, draws = {}, {}, {}
    of_day = np.array([r["day"] for r in rows])
    for c in CLOCKS:
        data = stack(rows, f"{c}/grid_{step}")
        fits[c] = fit_shares(data.sum(axis=0), k)
        draws[c] = fit_shares(weights @ data, k)
        daily = {d: fit_shares(data[of_day == d].sum(axis=0), k) for d in days}
        out[c] = {
            name: {
                **{
                    q: summary(fits[c][q][v], draws[c][q][:, v])
                    for q in ("component", "information_mean")
                },
                "information_bounds": [
                    float(fits[c]["information_low"][v]),
                    float(fits[c]["information_high"][v]),
                ],
                "component_by_day": {
                    d: float(f["component"][v]) for d, f in daily.items()
                },
                "information_mean_by_day": {
                    d: float(f["information_mean"][v]) for d, f in daily.items()
                },
            }
            for v, name in enumerate(names)
        }
    order = np.argsort(-fits["exchange"]["component"])
    differences = {}
    for a, b in combinations(range(k), 2):
        i, j = order[a], order[b]
        d = {
            c: summary(
                fits[c]["component"][i] - fits[c]["component"][j],
                draws[c]["component"][:, i] - draws[c]["component"][:, j],
            )
            for c in CLOCKS
        }
        d["larger_on_both_clocks"] = all(d[c]["ci_finding"][0] > 0 for c in CLOCKS)
        differences[f"{names[i]} less {names[j]}"] = d
    top = order[0]
    separate = {
        c: bool(
            fits[c]["information_low"][top]
            > max(fits[c]["information_high"][v] for v in range(k) if v != top)
        )
        for c in CLOCKS
    }
    return {
        **out,
        "component_differences": differences,
        "largest_component": names[top],
        "information_bounds_separate": separate,
    }


def move_result(rows, i, j, rng, resamples=RESAMPLES) -> dict:
    """The second venue's lag behind the first before its servers moved, less
    the same after."""
    key = f"exchange/pair_{i}_{j}"
    lags, points = [], []
    for days in (BEFORE_MOVE, AFTER_MOVE):
        data = stack([r for r in rows if r["day"] in days], key)
        lags.append(lag_and_ratio(block_weights(len(data), rng, resamples) @ data)[0])
        points.append(int(lag_and_ratio(data.sum(axis=0))[0]))
    d = summary(points[0] - points[1], lags[0] - lags[1])
    return {
        "before_ms": {"value": points[0], "ci95": interval(lags[0])},
        "after_ms": {"value": points[1], "ci95": interval(lags[1])},
        "difference_ms": d,
        "above_margin": d["ci_finding"][0] > MOVE_MARGIN_MS,
    }


def analyse(rows: list[dict], names, price: str, resamples: int = RESAMPLES) -> dict:
    """Every result; the shares only from trades."""
    rng = np.random.default_rng(SEED)
    days = sorted({r["day"] for r in rows})
    weights = block_weights(len(rows), rng, resamples)
    pairs = pairs_result(rows, names, weights, days, curve=True)
    result = {
        "settings": {
            "price": price,
            "venues": list(names),
            "shifts_ms": f"every 1 to {FINE}, every 10 to {COARSE}, both signs",
            "main_step_ms": MAIN_STEP,
            "resamples": resamples,
            "finding_level": FINDING_LEVEL,
            "clock_tolerance_ms": CLOCK_TOLERANCE_MS,
            "move_margin_ms": MOVE_MARGIN_MS,
        },
        "blocks": len(rows),
        "blocks_by_day": {d: sum(r["day"] == d for r in rows) for d in days},
        "price_changes": {
            c: dict(
                zip(
                    names,
                    map(int, stack(rows, f"{c}/changes").sum(axis=0)),
                    strict=True,
                )
            )
            for c in CLOCKS
        },
        "pairs": pairs,
        "leader": {name: leader(pair, name.split("/")) for name, pair in pairs.items()},
        "periods": {},
    }
    if price == "trades":
        result["shares"] = {
            str(s): shares_result(rows, names, weights, days, s) for s in STEPS
        }
    if set(days) >= set(DAYS):
        i, j = names.index("binance-futures"), names.index("okex-swap")
        result["okx_move"] = move_result(rows, i, j, rng, resamples)
        for label, group in PERIODS.items():
            part = [r for r in rows if r["day"] in group]
            w = block_weights(len(part), rng, resamples)
            result["periods"][label] = {
                "days": group,
                "blocks": len(part),
                "pairs": pairs_result(part, names, w, group, curve=False),
            }
            if price == "trades":
                result["periods"][label]["shares"] = shares_result(
                    part, names, w, group, MAIN_STEP
                )
    return result


# ---------------------------------------------------------------------------
# Simulated prices with known answers
# ---------------------------------------------------------------------------

SIM_BLOCKS = 48
SIM_DAYS = 4
SIM_MS = vq.BLOCK_MS
VOLATILITY = 50.0  # ticks per root second

# Each source of news reaches venue v after delays[v] ms; rates are quotes per
# second; receive is what the recorder adds to each venue's time.
LAG_CASES = {
    "no_lag_unequal_activity": {
        "sources": [(1.0, (0, 0))],
        "rates": (20.0, 1.0),
        "receive": (2, 2),
    },
    "first_leads_by_35_ms_less_active": {
        "sources": [(1.0, (0, 35))],
        "rates": (1.0, 10.0),
        "receive": (2, 2),
    },
    "news_from_both_sides": {
        "sources": [(0.5, (0, 25)), (0.5, (25, 0))],
        "rates": (5.0, 5.0),
        "receive": (2, 2),
    },
    "no_lag_second_received_35_ms_later": {
        "sources": [(1.0, (0, 0))],
        "rates": (5.0, 5.0),
        "receive": (2, 37),
    },
}
_CHAIN = {"sources": [(1.0, (0, 35, 25))], "receive": (2, 2, 2)}
CHAIN_CASES = {
    "leader_by_35_and_25_ms": {
        **_CHAIN,
        "rates": (200.0, 200.0, 200.0),
        "noise": (1.0, 1.0, 1.0),
    },
    "the_same_with_sparse_quotes": {
        **_CHAIN,
        "rates": (10.0, 10.0, 10.0),
        "noise": (1.0, 1.0, 1.0),
    },
    "the_same_with_a_noisy_leader": {
        **_CHAIN,
        "rates": (200.0, 200.0, 200.0),
        "noise": (20.0, 1.0, 1.0),
    },
}


def simulate_quotes(case: dict, rng: np.random.Generator, length: int = SIM_MS):
    """Per venue (times, prices) at source: the sum of its delayed news, noise
    of its own at each quote, rounded to half a tick."""
    longest = max(max(d) for _, d in case["sources"])
    news = [
        np.cumsum(
            rng.standard_normal(length + longest + 1, dtype=np.float32),
            dtype=np.float64,
        )
        * (VOLATILITY * math.sqrt(share / 1000.0))
        for share, _ in case["sources"]
    ]
    out = []
    for v, rate in enumerate(case["rates"]):
        n = rng.poisson(rate * length / 1000.0)
        t = np.r_[0, np.sort(rng.integers(1, length + 1, n))]
        level = sum(
            path[t + longest - delays[v]]
            for path, (_, delays) in zip(news, case["sources"], strict=True)
        )
        level = level + case.get("noise", (1.0,) * len(case["rates"]))[
            v
        ] * rng.standard_normal(len(t))
        price = np.round(2.0 * level) / 2.0
        out.append(vq.observations(t, price, 0, length))
    return out


def received(series, delays, length: int = SIM_MS):
    """The same quotes on the recorder's clock."""
    return [
        vq.observations(np.r_[0, t[1:] + d], p, 0, length)
        for (t, p), d in zip(series, delays, strict=True)
    ]


def lag_run(name: str, seed: int, blocks: int = SIM_BLOCKS) -> dict:
    case = LAG_CASES[name]
    rng = np.random.default_rng([SEED, seed])
    rows = []
    for b in range(blocks):
        source = simulate_quotes(case, rng)
        row = {"day": str(b * SIM_DAYS // blocks)}
        row["exchange/pair_0_1"] = pair_statistics(*source, SIM_MS)
        if case["receive"][0] == case["receive"][1]:
            row["receive/pair_0_1"] = row["exchange/pair_0_1"]
        else:
            later = received(source, case["receive"])
            row["receive/pair_0_1"] = pair_statistics(*later, SIM_MS)
        rows.append(row)
    weights = block_weights(blocks, rng, RESAMPLES)
    days = sorted({r["day"] for r in rows})
    pair = pairs_result(rows, ("first", "second"), weights, days, curve=False)
    pair = pair["first/second"]
    receive = pair["receive"]["lag_ms"]["ci_finding"]
    return {
        "lag_ms": pair["exchange"]["lag_ms"]["value"],
        "ratio": pair["exchange"]["ratio"]["value"],
        "interval": pair["exchange"]["lag_ms"]["ci_finding"],
        "leader": leader(pair, ("first", "second")),
        "receive_time_alone_names_first": receive[0] > CLOCK_TOLERANCE_MS,
    }


# Feeds as the venues send them. News comes as jumps, each venue follows after
# its delay; quotes are snapshots at the venue's spacing, trades arrive at
# random and in a burst at each move.
FEED_CASES = {
    "no_lag": [(1.0, (0, 0, 0))],
    "followers_by_35_and_25_ms": [(1.0, (0, 35, 25))],
    "news_from_every_side": [
        (1 / 3, (0, 25, 25)),
        (1 / 3, (25, 0, 25)),
        (1 / 3, (25, 25, 0)),
    ],
}
SPACINGS = {"to_may": (52, 20, 10), "from_june": (26, 20, 100)}
NEWS_PER_SECOND = 2.0
TRADES_PER_SECOND = 15.0
UPDATES_PER_SECOND = 60.0
BURST = 3
FEED_BLOCKS = 12


def simulate_feed(sources, spacings, rng: np.random.Generator, length: int = SIM_MS):
    """Quotes and trades of each venue, as (times, prices, spacing)."""
    news = []
    for share, delays in sources:
        n = rng.poisson(NEWS_PER_SECOND * share * length / 1000.0)
        size = VOLATILITY / math.sqrt(NEWS_PER_SECOND)
        jumps = np.round(size * rng.standard_normal(n))
        news.append((rng.integers(1, length, n), jumps, delays))
    quotes, trades = [], []
    for v, spacing in enumerate(spacings):
        moves = np.concatenate([t + d[v] for t, _, d in news])
        order = np.argsort(moves, kind="stable")
        moves = moves[order]
        level = np.r_[0.0, np.cumsum(np.concatenate([j for _, j, _ in news])[order])]

        def price_at(t, moves=moves, level=level):
            return level[np.searchsorted(moves, t, side="right")]

        n = rng.poisson(UPDATES_PER_SECOND * length / 1000.0)
        updates = np.r_[rng.integers(0, length, n), moves]
        phase = rng.integers(spacing)
        slots = np.unique((updates - phase + spacing - 1) // spacing) * spacing + phase
        slots = np.r_[0, slots[(slots > 0) & (slots <= length)]]
        quotes.append((slots, price_at(slots), spacing))
        n = rng.poisson(TRADES_PER_SECOND * length / 1000.0)
        t = np.r_[rng.integers(0, length, n), np.repeat(moves, BURST)]
        t = np.r_[0, np.sort(t[t <= length])]
        side = rng.choice([-0.5, 0.5], len(t))
        trades.append((t, price_at(t) + side, None))
    return {"quotes": quotes, "trades": trades}


def feed_run(name: str, seed: int, blocks: int = FEED_BLOCKS) -> dict:
    """The lags, the leaders and the first venue's component share that each
    price gives."""
    case, period = name.split("/")
    rng = np.random.default_rng([SEED, 3, seed])
    rows: dict[str, list] = {"quotes": [], "trades": []}
    for b in range(blocks):
        feed = simulate_feed(FEED_CASES[case], SPACINGS[period], rng)
        for price, venues in feed.items():
            series = [vq.observations(t, p, 0, SIM_MS, s) for t, p, s in venues]
            stats = block_statistics(series, SIM_MS, steps=(MAIN_STEP,))
            row = {f"{c}/{k}": v for c in CLOCKS for k, v in stats.items()}
            rows[price].append({"day": str(b * SIM_DAYS // blocks), **row})
    weights = block_weights(blocks, rng, RESAMPLES)
    out = {}
    names = ("a", "b", "c")
    for price, rs in rows.items():
        days = sorted({r["day"] for r in rs})
        pairs = pairs_result(rs, names, weights, days, curve=False)
        fit = fit_shares(stack(rs, f"exchange/grid_{MAIN_STEP}").sum(axis=0), 3)
        out[price] = {
            "lags": [p["exchange"]["lag_ms"]["value"] for p in pairs.values()],
            "leaders": [leader(p, k.split("/")) for k, p in pairs.items()],
            "correlation": max(
                p["exchange"]["correlation_at_lag"] for p in pairs.values()
            ),
            "component": fit["component"].tolist(),
        }
    return out


FEED_TRUTH = {
    "no_lag": ((0, 0, 0), (None, None, None)),
    "followers_by_35_and_25_ms": ((35, 25, -10), ("a", "a", "c")),
    "news_from_every_side": (None, (None, None, None)),
}


def feed_summary(name: str, runs: list[dict]) -> dict:
    lags, leaders = FEED_TRUTH[name.split("/")[0]]
    out = {}
    for price in ("quotes", "trades"):
        rs = [r[price] for r in runs]
        mean = np.mean([r["lags"] for r in rs], axis=0)
        right = [sum(r["leaders"][k] == leaders[k] for r in rs) for k in range(3)]
        first = np.array([r["component"][0] for r in rs])
        out[price] = {
            "runs": len(rs),
            "mean_lags_ms": mean.tolist(),
            "right_leader": right,
            "highest_correlation": max(r["correlation"] for r in rs),
            "mean_component": np.mean([r["component"] for r in rs], axis=0).tolist(),
            "first_component_above_0.9": int(np.sum(first > 0.9)),
        }
        if lags is not None:
            out[price]["largest_lag_error_ms"] = float(np.max(np.abs(mean - lags)))
    return out


SHARE_CASES = {
    "one_leader": {"psi": (1.0, 0.0, 0.0), "basis": 0.0},
    "shared": {"psi": (0.6, 0.3, 0.1), "basis": 0.0},
    "shared_with_a_wandering_basis": {"psi": (0.6, 0.3, 0.1), "basis": 1.0},
}
SIM_STEPS = 18_000
ADJUSTMENT = 0.1
ERROR_SD = (0.24, 0.20, 0.30)
ERROR_CORRELATION = 0.3
BASIS_HALF_LIFE = 36_000


def share_model(psi) -> tuple[np.ndarray, np.ndarray]:
    """alpha' and Omega of prices that each close a tenth of their distance to
    psi'p per step."""
    psi = np.asarray(psi)
    k = len(psi)
    # p_i − psi'p in terms of z_j = p_1 − p_j, j = 2 … k.
    distance = np.tile(psi[1:, None], (1, k))
    distance[np.arange(k - 1), np.arange(1, k)] -= 1.0
    sd = np.asarray(ERROR_SD)
    corr = np.full((k, k), ERROR_CORRELATION) + (1 - ERROR_CORRELATION) * np.eye(k)
    return -ADJUSTMENT * distance, corr * np.outer(sd, sd)


def simulate_shares(case, rng, steps: int = SIM_STEPS) -> np.ndarray:
    psi = np.asarray(case["psi"])
    _, omega = share_model(psi)
    u = rng.standard_normal((steps, len(psi))) @ np.linalg.cholesky(omega).T
    common = np.cumsum(u @ psi)
    apart = lfilter([1.0], [1.0, -(1.0 - ADJUSTMENT)], u - (u @ psi)[:, None], axis=0)
    p = common[:, None] + apart
    if case["basis"] > 0:
        rho = 0.5 ** (1.0 / BASIS_HALF_LIFE)
        e = rng.standard_normal(steps) * case["basis"] * math.sqrt(1 - rho**2)
        e[0] = rng.standard_normal() * case["basis"]
        p[:, 1] += lfilter([1.0], [1.0, -rho], e)
    return p


def share_run(name: str, seed: int, blocks: int = SIM_BLOCKS) -> dict:
    case = SHARE_CASES[name]
    rng = np.random.default_rng([SEED, 1, seed])
    groups = lag_groups(MAIN_STEP)
    data = np.array(
        [regression_moments(simulate_shares(case, rng), groups) for _ in range(blocks)]
    )
    fit = fit_shares(data.sum(axis=0), 3)
    draws = fit_shares(block_weights(blocks, rng, RESAMPLES) @ data, 3)
    truth = shares(*share_model(case["psi"]))
    ci = np.percentile(draws["component"], [2.5, 97.5], axis=0)
    covered = (ci[0] <= truth["component"]) & (truth["component"] <= ci[1])
    keys = ("component", "information_low", "information_high")
    return {
        "error": {q: (fit[q] - truth[q]).tolist() for q in keys},
        "covered": covered.tolist(),
    }


def chain_run(name: str, seed: int, blocks: int = SIM_BLOCKS) -> dict:
    case = CHAIN_CASES[name]
    rng = np.random.default_rng([SEED, 2, seed])
    groups = lag_groups(MAIN_STEP)
    data = 0.0
    for _ in range(blocks):
        series = simulate_quotes(case, rng)
        grid = np.column_stack([on_grid(t, p, SIM_MS, MAIN_STEP) for t, p in series])
        data = data + regression_moments(grid, groups)
    return {q: v.tolist() for q, v in fit_shares(data, 3).items()}


def _run(job) -> dict:
    kind, name, seed = job
    run = {"lag": lag_run, "share": share_run, "chain": chain_run, "feed": feed_run}
    return run[kind](name, seed)


LAG_RUNS, SHARE_RUNS = 40, 100


def recovery(workers: int) -> dict:
    jobs = [("lag", c, s) for c in LAG_CASES for s in range(LAG_RUNS)]
    jobs += [("share", c, s) for c in SHARE_CASES for s in range(SHARE_RUNS)]
    jobs += [("chain", c, s) for c in CHAIN_CASES for s in range(LAG_RUNS)]
    feeds = [f"{c}/{p}" for c in FEED_CASES for p in SPACINGS]
    jobs += [("feed", c, s) for c in feeds for s in range(LAG_RUNS)]
    with pool(workers) as ex:
        done = list(ex.map(_run, jobs))
    runs: dict = {}
    for (kind, name, _), r in zip(jobs, done, strict=True):
        runs.setdefault((kind, name), []).append(r)
    out: dict = {"lag": {}, "shares": {}, "chain": {}, "feeds": {}}
    for (kind, name), rs in runs.items():
        if kind == "lag":
            out["lag"][name] = {
                "runs": len(rs),
                "mean_lag_ms": float(np.mean([r["lag_ms"] for r in rs])),
                "lag_range_ms": [
                    float(f([r["lag_ms"] for r in rs])) for f in (min, max)
                ],
                "mean_ratio": float(np.mean([r["ratio"] for r in rs])),
                "interval_beyond_tolerance": sum(
                    r["interval"][0] > CLOCK_TOLERANCE_MS
                    or r["interval"][1] < -CLOCK_TOLERANCE_MS
                    for r in rs
                ),
                "first_named": sum(r["leader"] == "first" for r in rs),
                "second_named": sum(r["leader"] == "second" for r in rs),
                "receive_time_alone_names_first": sum(
                    r["receive_time_alone_names_first"] for r in rs
                ),
            }
        elif kind == "share":
            errors = {q: np.array([r["error"][q] for r in rs]) for q in rs[0]["error"]}
            out["shares"][name] = {
                "runs": len(rs),
                "bias": {q: e.mean(axis=0).tolist() for q, e in errors.items()},
                "sd": {q: e.std(axis=0, ddof=1).tolist() for q, e in errors.items()},
                "component_intervals_covering": np.sum(
                    [r["covered"] for r in rs], axis=0
                ).tolist(),
            }
        elif kind == "feed":
            out["feeds"][name] = feed_summary(name, rs)
        else:
            first = np.array([r["component"][0] for r in rs])
            out["chain"][name] = {
                "runs": len(rs),
                "mean": {
                    q: np.mean([r[q] for r in rs], axis=0).tolist() for q in rs[0]
                },
                "first_component_above_0.9": int(np.sum(first > 0.9)),
                "first_component_range": [float(first.min()), float(first.max())],
            }
    return out


# ---------------------------------------------------------------------------


def pool(workers: int) -> ProcessPoolExecutor:
    # One thread each: the sums then do not depend on how threads split them.
    for name in ("OPENBLAS_NUM_THREADS", "OMP_NUM_THREADS", "MKL_NUM_THREADS"):
        os.environ[name] = "1"
    return ProcessPoolExecutor(workers)


def rounded(v, digits: int = 8):
    if isinstance(v, dict):
        return {str(k): rounded(x, digits) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [rounded(x, digits) for x in v]
    if isinstance(v, (float, np.floating)):
        return float(f"{v:.{digits}g}")
    return v


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--raw", type=Path, help="folder of the venues' files")
    ap.add_argument("--price", choices=("trades", "quotes"), default="trades")
    ap.add_argument("--out", type=Path)
    ap.add_argument("--recovery", type=Path, help="check on simulated prices")
    ap.add_argument("--workers", type=int, default=4)
    args = ap.parse_args(argv)
    if args.recovery is None and (args.raw is None or args.out is None):
        ap.error("give --raw and --out, or --recovery")
    if args.recovery is not None:
        write(recovery(args.workers), args.recovery)
    if args.raw is not None and args.out is not None:
        one = partial(day_statistics, raw=args.raw, price=args.price)
        with pool(args.workers) as ex:
            rows = [r for day in ex.map(one, DAYS) for r in day]
        write(analyse(rows, VENUES, args.price), args.out)


def write(result: dict, path: Path) -> None:
    text = json.dumps(rounded(result), indent=1, sort_keys=True)
    path.write_text(text + "\n", encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
