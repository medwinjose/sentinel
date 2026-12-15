"""Out-of-sample forecasts of the next half hour's realised variance of the
Deribit BTC-PERPETUAL mid: intraday HAR regressions (with jumps, semivariances
or a daily pattern), GARCH(1,1), the last value and the training mean.

The days are not consecutive, so every forecast uses earlier blocks of its own
day only; there is no daily or weekly lag. Variances are rates in ticks² per
second. Models are fitted once on the six training days and judged on the six
test days by QLIKE and squared error, with a test whose unit is the day, a
Diebold-Mariano test and a model confidence set.

    python -m sentinel_analysis.empirical.volatility_forecast --recovery recovery.json
    python -m sentinel_analysis.empirical.volatility_forecast \
        --processed data/processed/tardis/deribit --out volatility-forecast.json
"""

from __future__ import annotations

import argparse
import json
import math
from dataclasses import dataclass
from pathlib import Path

import numpy as np
from scipy import optimize, stats

from .microstructure import BLOCK_SECONDS, TEST_DAYS, TRAIN_DAYS, US, _load
from .volatility import pieces

STEP = 60  # seconds between the prices of one return
BLOCKS = 86_400 // BLOCK_SECONDS
MIN_SECONDS = 1500
WINDOWS = (1, 4, 8)
HISTORY = max(WINDOWS)
STEPS_AHEAD = BLOCK_SECONDS // STEP
MODELS = ("last", "mean", "har", "har_jump", "har_semi", "har_daily", "garch")
COMPARISONS = (
    ("har", "last"),
    ("har", "mean"),
    ("har", "garch"),
    ("har_jump", "har"),
    ("har_semi", "har"),
    ("har_daily", "har"),
)
CONSTANTS = {"sigma2_1": 1.0, "sigma2_204": 204.46}
HAC_LAGS = 4
MCS_BLOCK = 8
MCS_RESAMPLES = 5000
MCS_LEVEL = 0.10
SEED = 72


def measures(grid: np.ndarray, step: int = STEP) -> dict:
    """Realised variance, bipower variation and semivariances of a price on a
    one-second grid, as rates, from overlapping returns over `step` seconds."""
    r = grid[step:] - grid[:-step]
    up, down = np.where(r > 0, r, 0.0), np.where(r < 0, r, 0.0)
    pairs = np.abs(r[step:]) * np.abs(r[:-step])
    return {
        "rv": float(np.mean(r * r)) / step,
        "bv": math.pi / 2 * float(np.mean(pairs)) / step,
        "up": float(np.mean(up * up)) / step,
        "down": float(np.mean(down * down)) / step,
    }


@dataclass
class Day:
    """One day's blocks: each measure per block (NaN where the block does not
    count) and the minute returns inside it."""

    rv: np.ndarray
    bv: np.ndarray
    up: np.ndarray
    down: np.ndarray
    returns: list[np.ndarray]

    @classmethod
    def empty(cls) -> Day:
        nan = [np.full(BLOCKS, np.nan) for _ in range(4)]
        return cls(*nan, [np.empty(0) for _ in range(BLOCKS)])

    def put(self, block: int, grid: np.ndarray) -> None:
        for k, v in measures(grid).items():
            getattr(self, k)[block] = v
        self.returns[block] = np.diff(grid[::STEP])


def load_day(processed: Path, day: str) -> Day:
    out = Day.empty()
    longest: dict[int, float] = {}
    touch, _ = _load(processed, day)
    for p in pieces(touch)[0]:
        b = int(p.block % BLOCKS)
        if p.seconds >= MIN_SECONDS and p.seconds > longest.get(b, 0.0):
            longest[b] = p.seconds
            out.put(b, p.grid)
    return out


def window_mean(x: np.ndarray, end: int, n: int) -> float:
    """Mean of the valid values among x[end - n : end]; NaN if fewer than half
    are valid."""
    w = x[end - n : end]
    ok = np.isfinite(w)
    return float(w[ok].mean()) if 2 * ok.sum() >= n else math.nan


def targets(day: Day) -> list[int]:
    """The blocks of a day that are forecast: they and the block before count,
    and every window of history is at least half valid."""
    return [
        b
        for b in range(HISTORY, BLOCKS)
        if np.isfinite(day.rv[b])
        and np.isfinite(day.rv[b - 1])
        and day.rv[b] > 0
        and all(np.isfinite(window_mean(day.rv, b, n)) for n in WINDOWS)
    ]


def design(day: Day, block: int, model: str) -> np.ndarray:
    """The regressors of a HAR model for `block`, from earlier blocks only."""
    tiny = 1e-6
    means = [math.log(max(window_mean(day.rv, block, n), tiny)) for n in WINDOWS]
    last = block - 1
    if model == "har_semi":
        semi = [math.log(max(x[last], tiny)) for x in (day.up, day.down)]
        return np.array([1.0, *semi, *means[1:]])
    x = [1.0, *means]
    if model == "har_jump":
        bv = max(day.bv[last], tiny)
        x.append(math.log(max(day.rv[last], bv) / bv))
    if model == "har_daily":
        a = 2 * math.pi * block / BLOCKS
        x += [math.cos(a), math.sin(a), math.cos(2 * a), math.sin(2 * a)]
    return np.array(x)


def fit_har(days: list[Day], model: str) -> dict:
    x = np.array([design(d, b, model) for d in days for b in targets(d)])
    y = np.array([math.log(d.rv[b]) for d in days for b in targets(d)])
    coef, *_ = np.linalg.lstsq(x, y, rcond=None)
    resid = y - x @ coef
    return {"coef": coef, "s2": float(resid @ resid) / (len(y) - x.shape[1]), "n": len(y)}


# ---------------------------------------------------------------------------
# GARCH(1,1) on minute returns
# ---------------------------------------------------------------------------


def garch_filter(r: np.ndarray, start: float, omega: float, alpha: float, beta: float):
    """Conditional variances of r, and the variance after its last value."""
    h = np.empty(len(r) + 1)
    h[0] = start
    v = start
    for i, x in enumerate((r * r).tolist()):
        v = omega + alpha * x + beta * v
        h[i + 1] = v
    return h[:-1], v


def _garch_parameters(theta: np.ndarray) -> tuple[float, float, float]:
    level = math.exp(theta[0])
    persistence = 1 / (1 + math.exp(-theta[1]))
    share = 1 / (1 + math.exp(-theta[2]))
    return level * (1 - persistence), persistence * share, persistence * (1 - share)


def fit_garch(series: list[np.ndarray]) -> dict:
    """Gaussian quasi-likelihood over several days; each starts at the
    model's own long-run variance."""
    pooled = float(np.mean(np.concatenate(series) ** 2))

    def nll(theta: np.ndarray) -> float:
        o, a, b = _garch_parameters(theta)
        total = 0.0
        for r in series:
            h, _ = garch_filter(r, math.exp(theta[0]), o, a, b)
            total += float(np.sum(np.log(h) + r * r / h))
        return total / sum(len(r) for r in series)

    best = None
    for persistence, share in ((3.0, -2.0), (4.5, -2.0), (2.0, -1.0)):
        res = optimize.minimize(
            nll,
            np.array([math.log(pooled), persistence, share]),
            method="Nelder-Mead",
            options={"xatol": 1e-4, "fatol": 1e-8, "maxiter": 1000},
        )
        if best is None or res.fun < best.fun:
            best = res
    o, a, b = _garch_parameters(best.x)
    return {"omega": o, "alpha": a, "beta": b, "converged": bool(best.success)}


def garch_forecast(g: dict, day: Day, block: int) -> float:
    """Expected variance rate over the next block given the day so far."""
    past = np.concatenate(day.returns[:block])
    a, b = g["alpha"], g["beta"]
    level = g["omega"] / (1 - a - b)
    _, v = garch_filter(past, level, g["omega"], a, b)
    p = a + b
    total = STEPS_AHEAD * level + (v - level) * (1 - p**STEPS_AHEAD) / (1 - p)
    return total / (STEPS_AHEAD * STEP)


# ---------------------------------------------------------------------------
# Forecasts and losses
# ---------------------------------------------------------------------------


def fit_all(days: list[Day]) -> dict:
    har = {m: fit_har(days, m) for m in MODELS if m.startswith("har")}
    mean = float(np.mean([d.rv[b] for d in days for b in targets(d)]))
    return {**har, "mean": mean, "garch": fit_garch([np.concatenate(d.returns) for d in days])}


def forecast(fits: dict, day: Day, block: int, model: str) -> float:
    if model == "last":
        return max(float(day.rv[block - 1]), 1e-6)
    if model == "mean":
        return fits["mean"]
    if model == "garch":
        return garch_forecast(fits["garch"], day, block)
    f = fits[model]
    return math.exp(float(design(day, block, model) @ f["coef"]) + f["s2"] / 2)


def qlike(rv: np.ndarray, h: np.ndarray) -> np.ndarray:
    x = rv / h
    return x - np.log(x) - 1


def squared(rv: np.ndarray, h: np.ndarray) -> np.ndarray:
    return (rv - h) ** 2


LOSSES = {"qlike": qlike, "mse": squared}


# ---------------------------------------------------------------------------
# Tests
# ---------------------------------------------------------------------------


def day_test(d: np.ndarray, day: np.ndarray) -> dict:
    """t test of a zero mean loss difference with the day as the unit."""
    m = np.array([d[day == k].mean() for k in np.unique(day)])
    se = m.std(ddof=1) / math.sqrt(len(m))
    t = float(m.mean() / se) if se > 0 else 0.0
    half = float(stats.t.ppf(0.975, len(m) - 1) * se)
    return {
        "mean": float(m.mean()),
        "ci": [float(m.mean() - half), float(m.mean() + half)],
        "t": t,
        "p": float(2 * stats.t.sf(abs(t), len(m) - 1)),
        "days_lower": int((m < 0).sum()),
    }


def dm_test(d: np.ndarray, day: np.ndarray, lags: int = HAC_LAGS) -> dict:
    """Diebold-Mariano: autocovariances within days, Bartlett weights."""
    e, n = d - d.mean(), len(d)
    s = float(e @ e)
    for k in range(1, lags + 1):
        same = day[k:] == day[:-k]
        s += 2 * (1 - k / (lags + 1)) * float(np.sum(e[k:] * e[:-k] * same))
    se = math.sqrt(max(s, 0.0)) / n
    t = float(d.mean() / se) if se > 0 else 0.0
    return {"mean": float(d.mean()), "t": t, "p": float(2 * stats.norm.sf(abs(t)))}


def holm(p: list[float], level: float = 0.05) -> list[bool]:
    order = np.argsort(p)
    out = [False] * len(p)
    for rank, i in enumerate(order):
        if p[i] > level / (len(p) - rank):
            break
        out[i] = True
    return out


def block_resamples(day: np.ndarray, rng: np.random.Generator, n: int, size: int) -> np.ndarray:
    """(n, len(day)) indices: each day resampled by moving blocks of its own."""
    parts = []
    for k in np.unique(day):
        idx = np.flatnonzero(day == k)
        m, s = len(idx), min(size, len(idx))
        starts = rng.integers(0, m - s + 1, size=(n, -(-m // s)))
        take = (starts[:, :, None] + np.arange(s)).reshape(n, -1)[:, :m]
        parts.append(idx[take])
    return np.concatenate(parts, axis=1)


def confidence_set(
    losses: np.ndarray, day: np.ndarray, seed: int = SEED, n: int = MCS_RESAMPLES
) -> np.ndarray:
    """p-value of each model (column) in the model confidence set: T_max, the
    model with the largest t statistic eliminated first, running maximum."""
    idx = block_resamples(day, np.random.default_rng(seed), n, MCS_BLOCK)
    mean = losses.mean(axis=0)
    boot = losses[idx].mean(axis=1) - mean
    alive = list(range(losses.shape[1]))
    p = np.ones(losses.shape[1])
    running = 0.0
    while len(alive) > 1:
        rel = mean[alive] - mean[alive].mean()
        b = boot[:, alive] - boot[:, alive].mean(axis=1, keepdims=True)
        se = np.sqrt(np.mean(b * b, axis=0))
        t = rel / se
        running = max(running, float(np.mean((b / se).max(axis=1) >= t.max())))
        out = int(np.argmax(t))
        p[alive[out]] = running
        del alive[out]
    return p


# ---------------------------------------------------------------------------
# The study
# ---------------------------------------------------------------------------


def evaluate(train: list[Day], test: list[Day]) -> dict:
    fits = fit_all(train)
    where = [(i, b) for i, d in enumerate(test) for b in targets(d)]
    day = np.array([i for i, _ in where])
    rv = np.array([test[i].rv[b] for i, b in where])
    h = {m: np.array([forecast(fits, test[i], b, m) for i, b in where]) for m in MODELS}
    h |= {k: np.full(len(rv), v) for k, v in CONSTANTS.items()}
    out: dict = {
        "n_train": fits["har"]["n"],
        "n_test": len(rv),
        "n_test_by_day": [int((day == i).sum()) for i in range(len(test))],
        "har_r2_log_train": har_r2(train, fits["har"]),
        "garch_persistence": fits["garch"]["alpha"] + fits["garch"]["beta"],
        "garch_converged": fits["garch"]["converged"],
        "mean_rv_train": fits["mean"],
        "mean_rv_test": float(rv.mean()),
        "mean_forecast": {m: float(v.mean()) for m, v in h.items()},
        "losses": {},
    }
    for name, loss in LOSSES.items():
        table = {m: loss(rv, v) for m, v in h.items()}
        tests = {}
        for a, b in COMPARISONS:
            d = table[a] - table[b]
            tests[f"{a} - {b}"] = {"day": day_test(d, day), "dm": dm_test(d, day)}
        if name == "qlike":
            reject = holm([t["day"]["p"] for t in tests.values()])
            for t, r in zip(tests.values(), reject, strict=True):
                t["holm_rejects"] = r
        p = confidence_set(np.column_stack([table[m] for m in MODELS]), day)
        out["losses"][name] = {
            "mean": {m: float(v.mean()) for m, v in table.items()},
            "by_day": {
                m: [float(table[m][day == i].mean()) for i in range(len(test))] for m in MODELS
            },
            "comparisons": tests,
            "confidence_set_p": {m: float(x) for m, x in zip(MODELS, p, strict=True)},
            "confidence_set": [m for m, x in zip(MODELS, p, strict=True) if x >= MCS_LEVEL],
        }
    return out


def har_r2(days: list[Day], fit: dict) -> float:
    x = np.array([design(d, b, "har") for d in days for b in targets(d)])
    y = np.array([math.log(d.rv[b]) for d in days for b in targets(d)])
    return float(1 - np.var(y - x @ fit["coef"]) / np.var(y))


def analyse(processed: Path) -> dict:
    train = [load_day(processed, d) for d in TRAIN_DAYS]
    test = [load_day(processed, d) for d in TEST_DAYS]
    return {
        "settings": {
            "block_seconds": BLOCK_SECONDS,
            "return_seconds": STEP,
            "min_seconds": MIN_SECONDS,
            "windows_blocks": WINDOWS,
            "hac_lags": HAC_LAGS,
            "confidence_set_level": MCS_LEVEL,
            "confidence_set_resamples": MCS_RESAMPLES,
            "seed": SEED,
        },
        "train_days": TRAIN_DAYS,
        "test_days": TEST_DAYS,
        **evaluate(train, test),
    }


# ---------------------------------------------------------------------------
# Checks on simulated data
# ---------------------------------------------------------------------------

TRUE_HAR = (0.6, 0.35, 0.25, 0.25)  # constant, then the three windows
TRUE_SD = 0.5


def simulate_har_day(rng: np.random.Generator) -> Day:
    """A day whose block variances follow a known log-HAR (no prices)."""
    burn = 200
    x = np.full(burn + BLOCKS, math.exp(TRUE_HAR[0] / (1 - sum(TRUE_HAR[1:]))))
    for i in range(HISTORY, len(x)):
        means = [math.log(x[i - n : i].mean()) for n in WINDOWS]
        x[i] = math.exp(
            TRUE_HAR[0] + float(np.dot(TRUE_HAR[1:], means)) + TRUE_SD * rng.standard_normal()
        )
    d = Day.empty()
    d.rv = x[burn:]
    return d


def simulate_garch(rng: np.random.Generator, n: int, o: float, a: float, b: float):
    z = rng.standard_normal(n)
    r = np.empty(n)
    v = o / (1 - a - b)
    for i in range(n):
        r[i] = math.sqrt(v) * z[i]
        v = o + a * r[i] ** 2 + b * v
    return r


def recovery(har_sets=200, test_sets=1000, mcs_sets=300, garch_sets=100) -> dict:
    out: dict = {}
    est = []
    for s in range(har_sets):
        rng = np.random.default_rng([SEED, 1, s])
        est.append(fit_har([simulate_har_day(rng) for _ in range(6)], "har")["coef"])
    est = np.array(est)
    err, sd = est.mean(axis=0) - TRUE_HAR, est.std(axis=0, ddof=1)
    out["har"] = {
        "true": TRUE_HAR,
        "mean_error": err.tolist(),
        "sd": sd.tolist(),
        "pass": bool((np.abs(err) <= sd).all()),
    }

    rng = np.random.default_rng([SEED, 2])
    plain, jumps = [], []
    for _ in range(400):
        path = np.cumsum(rng.standard_normal(BLOCK_SECONDS + 1) * 2.0)
        plain.append(measures(path))
        at = rng.integers(BLOCK_SECONDS // 4, 3 * BLOCK_SECONDS // 4)
        jumps.append(measures(path + 80.0 * (np.arange(len(path)) >= at)))
    mean = {k: float(np.mean([m[k] for m in plain])) for k in plain[0]}
    jmean = {k: float(np.mean([m[k] for m in jumps])) for k in jumps[0]}
    split = max(abs(m["up"] + m["down"] - m["rv"]) for m in plain + jumps)
    out["measures"] = {
        "true_variance": 4.0,
        "plain": mean,
        "one_jump": jmean,
        "largest_split_error": split,
        "pass": bool(
            abs(mean["bv"] / mean["rv"] - 1) <= 0.02
            and abs(jmean["bv"] - 4) < abs(jmean["rv"] - 4)
            and split < 1e-9
        ),
    }

    day = np.repeat(np.arange(6), BLOCKS - HISTORY)
    wrong_day = wrong_dm = 0
    for s in range(test_sets):
        rng = np.random.default_rng([SEED, 3, s])
        d = ar_noise(rng, day, 0.5) + 0.3 * rng.standard_normal(6)[day]
        wrong_day += day_test(d, day)["p"] < 0.05
        wrong_dm += dm_test(d, day)["p"] < 0.05
    out["equal_losses"] = {
        "sets": test_sets,
        "day_test_rejects": wrong_day / test_sets,
        "dm_test_rejects": wrong_dm / test_sets,
        "pass": bool(wrong_day / test_sets <= 0.07),
    }

    kept = size = 0
    excess = np.array([0.0, 0.0, 0.1, 0.2, 0.4, 0.8])
    for s in range(mcs_sets):
        rng = np.random.default_rng([SEED, 4, s])
        losses = np.column_stack([ar_noise(rng, day, 0.5) for _ in excess]) + excess
        p = confidence_set(losses, day, seed=s, n=1000)
        kept += bool((p[:2] >= MCS_LEVEL).all())
        size += int((p >= MCS_LEVEL).sum())
    out["confidence_set"] = {
        "sets": mcs_sets,
        "holds_both_best": kept / mcs_sets,
        "mean_size": size / mcs_sets,
        "pass": bool(kept / mcs_sets >= 0.86),
    }

    persistence = []
    for s in range(garch_sets):
        rng = np.random.default_rng([SEED, 5, s])
        g = fit_garch([simulate_garch(rng, 1440, 20.0, 0.08, 0.90) for _ in range(6)])
        persistence.append(g["alpha"] + g["beta"])
    error = float(np.mean(persistence) - 0.98)
    out["garch"] = {
        "sets": garch_sets,
        "true_persistence": 0.98,
        "mean_error": error,
        "sd": float(np.std(persistence, ddof=1)),
        "pass": bool(abs(error) <= 0.02),
    }
    out["pass"] = all(v["pass"] for v in out.values())
    return out


def ar_noise(rng: np.random.Generator, day: np.ndarray, rho: float) -> np.ndarray:
    """Unit-variance first-order autoregression, independent between days."""
    z = rng.standard_normal(len(day))
    x = np.empty(len(day))
    for i in range(len(day)):
        new = i == 0 or day[i] != day[i - 1]
        x[i] = z[i] if new else rho * x[i - 1] + math.sqrt(1 - rho * rho) * z[i]
    return x


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--processed", type=Path)
    ap.add_argument("--out", type=Path)
    ap.add_argument("--recovery", type=Path, help="write the checks on simulated data here")
    a = ap.parse_args(argv)
    if a.recovery:
        res, path = recovery(), a.recovery
    elif a.processed and a.out:
        res, path = analyse(a.processed), a.out
    else:
        ap.error("give --recovery, or --processed and --out")
    path.write_text(json.dumps(res, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(res, indent=1))


if __name__ == "__main__":
    main()
