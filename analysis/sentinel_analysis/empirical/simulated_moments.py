"""The agent model fitted to the data's joint statistics by the method of simulated moments.

Eight free parameters of the following configuration (the noise trader's touch-join probability,
crossing probability, placement exponent, rate and fraction of following the fundamental and
run exponent of its crossing orders, the informed trader's arrival baseline and the
fundamental's variance) are chosen so that ten statistics of the simulated book match those of the six training days of Deribit BTC-PERPETUAL data: the touch's share of
the depth, the depth, the distance to the next level, the share of wide spreads, the mid's
variance at 1 s and 60 s, the variance order-flow imbalance explains, the rate of aggressive
orders and their sign autocorrelation at lags 1 and 10. The noise trader's arrival baseline and
order lifetime keep their directly measured values. A comparison model, the estimated
configuration whose resting orders do not follow the fundamental, is fitted the same way with
six parameters.

Every statistic is a function of sums over 30-minute pieces of data (a model piece is one run),
so the data's covariance comes from a block bootstrap over pieces and the model's statistics
from the same function. W is the inverse of that covariance; the minimiser is
Levenberg–Marquardt in log, logit or identity coordinates with common random numbers; standard errors and the
over-identification statistic J follow the method of simulated moments with τ = simulated time
over observed time.

    python -m sentinel_analysis.empirical.simulated_moments --recovery \\
        --out docs/evidence/simulated-moments-recovery.json
    python -m sentinel_analysis.empirical.simulated_moments --fit \\
        --processed data/processed/tardis/deribit --out docs/evidence/simulated-moments.json
    python -m sentinel_analysis.empirical.simulated_moments --validate \\
        --raw data/raw/tardis/deribit --processed data/processed/tardis/deribit \\
        --unseen-raw data/raw/tardis/deribit-unseen --unseen data/processed/tardis/deribit-unseen \\
        --fit-result docs/evidence/simulated-moments.json \\
        --out docs/evidence/simulated-moments-validation.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
import time
from concurrent.futures import ProcessPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

import numpy as np
from scipy.optimize import minimize
from scipy.stats import chi2

from sentinel_analysis.empirical import agent_calibration as ac
from sentinel_analysis.empirical import queue_reactive as qr
from sentinel_analysis.empirical.microstructure import TEST_DAYS, TRAIN_DAYS

BLOCK_US = 1800 * 1_000_000
SAMPLE_S = 0.1
LAGS = (1, 10)
STEPS = 400_000
ESTIMATION_SEEDS = tuple(range(7001, 7385))
JACOBIAN_RUNS = 96  # the Jacobian uses the first runs only; moments and objective use all
VALIDATION_SEEDS = tuple(range(3300, 3320))
BOOT = 2000
BOOT_SEED = 63
LM_LAMBDA = 1e-3  # Levenberg–Marquardt: start, divided on success, multiplied on failure
LM_DOWN = 3.0
LM_UP = 4.0
LM_MAX_STEP = 1.0
LM_GAIN_TOL = 1e-3
LM_STEP_TOL = 0.005
LM_MAX_JACOBIANS = 40
LM_MAX_REJECTIONS = 12
NM_STEP = 0.3  # Nelder–Mead, kept as an option (stalls on the tight, rough objective)
NM_MAXFEV = 600
RESTART_STEP = 0.1
RESTART_MAXFEV = 300
NM_XATOL = 0.01
NM_FATOL = 0.01
JACOBIAN_STEP = 0.15
WEAK_SE = 0.5
RECOVERY_REPLICATIONS = 10
RECOVERY_OFFSET = 0.5
COST_LIMIT_S = 45 * 60  # a slower first fit cuts the recovery to COST_REPLICATIONS
COST_REPLICATIONS = 6
PRESET = "following"
COMPARISON_PRESET = "estimated"

MOMENTS = (
    "touch_share",
    "log_depth_lots",
    "log_next_level_gap",
    "wide_spread_share",
    "log_rv_1s",
    "log_rv_60s",
    "ofi_r2_1s",
    "log_aggressive_rate",
    "sign_autocorrelation_1",
    "sign_autocorrelation_10",
)

# Columns of a piece's sums.
(
    C_SAMPLES,  # depth samples (all, for the depth means)
    C_TWO_SIDED,  # two-sided samples (spread)
    C_TOUCH,  # lots at the two best prices, summed over samples
    C_DEPTH,  # lots within 20 ticks, both sides, summed over samples
    C_WIDE,  # samples with a spread of 2 ticks or more
    C_SIDE_SAMPLES,
    C_GAP_FOUND,
    C_GAP_SUM,
    C_RV1_SS,
    C_RV1_SEC,
    C_RV60_SS,
    C_RV60_SEC,
    C_OFI_N,
    C_OFI_SX,
    C_OFI_SY,
    C_OFI_SXX,
    C_OFI_SYY,
    C_OFI_SXY,
    C_SECONDS,  # observed seconds for the aggressive-order rate
    C_AGG_N,
    C_AGG_S,
    C_PAIRS_1,
    C_SS_1,
    C_PAIRS_10,
    C_SS_10,
) = range(25)
COLUMNS = 25


@dataclass(frozen=True)
class Parameter:
    name: str
    transform: str  # "log", "logit" or "identity"

    def to_x(self, v: float) -> float:
        if self.transform == "identity":
            return v
        return math.log(v) if self.transform == "log" else math.log(v / (1.0 - v))

    def from_x(self, x: float) -> float:
        if self.transform == "identity":
            return x
        return math.exp(x) if self.transform == "log" else 1.0 / (1.0 + math.exp(-x))


PARAMETERS = (
    Parameter("touch_join", "logit"),
    Parameter("p_cross", "logit"),
    Parameter("informed_mu", "log"),
    Parameter("sigma_sq", "log"),
    Parameter("follow_rate", "log"),
    Parameter("follow_fraction", "logit"),
    Parameter("placement_exponent", "identity"),
    Parameter("crossing_run_exponent", "log"),
)
COMPARISON_PARAMETERS = (
    Parameter("touch_join", "logit"),
    Parameter("mean_lifetime", "log"),
    Parameter("noise_mu", "log"),
    Parameter("p_cross", "logit"),
    Parameter("informed_mu", "log"),
    Parameter("sigma_sq", "log"),
)
# Starts of the parameters that agent-calibration.json does not give.
STARTS = {"touch_join": 0.5, "informed_mu": 0.1, "follow_rate": 1.0, "follow_fraction": 0.8,
          "placement_exponent": -1.5, "crossing_run_exponent": 1.2}
COMPARISON_STARTS = {"touch_join": 0.2, "informed_mu": 1.0}


def start_values(repo: Path, starts: dict = STARTS) -> dict[str, float]:
    """The estimated configuration's values (agent-calibration.json) and the stated starts."""
    est = json.loads((repo / "docs/evidence/agent-calibration.json").read_text(encoding="utf-8"))
    n = est["noise"]
    return {
        "mean_lifetime": float(n["mean_lifetime_s"]),
        "noise_mu": float(n["hawkes"]["mu"]),
        "p_cross": float(n["p_cross"]),
        "sigma_sq": float(est["fundamental"]["sigma_sq"]),
        **starts,
    }


def to_x(values: dict, params=PARAMETERS) -> np.ndarray:
    return np.array([p.to_x(values[p.name]) for p in params])


def from_x(x, params=PARAMETERS, fixed: dict | None = None) -> dict:
    out = dict(fixed or {})
    out.update({p.name: p.from_x(float(v)) for p, v in zip(params, x)})
    return out


# ---------------------------------------------------------------------------
# Statistics from piece sums
# ---------------------------------------------------------------------------


def moments(sums: np.ndarray) -> np.ndarray:
    """The ten statistics of summed pieces; ``sums`` (..., COLUMNS) gives (..., 10)."""
    s = np.asarray(sums, dtype=np.float64)

    def c(k):
        return s[..., k]

    n = c(C_OFI_N)
    cxy = c(C_OFI_SXY) - c(C_OFI_SX) * c(C_OFI_SY) / n
    cxx = c(C_OFI_SXX) - c(C_OFI_SX) ** 2 / n
    cyy = c(C_OFI_SYY) - c(C_OFI_SY) ** 2 / n
    mean_sign = c(C_AGG_S) / c(C_AGG_N)
    with np.errstate(divide="ignore", invalid="ignore"):
        out = np.stack(
            [
                c(C_TOUCH) / c(C_DEPTH),
                np.log(c(C_DEPTH) / c(C_SAMPLES)),
                np.log(c(C_GAP_SUM) / c(C_GAP_FOUND)),
                c(C_WIDE) / c(C_TWO_SIDED),
                np.log(c(C_RV1_SS) / c(C_RV1_SEC)),
                np.log(c(C_RV60_SS) / c(C_RV60_SEC)),
                cxy * cxy / (cxx * cyy),
                np.log(c(C_AGG_N) / c(C_SECONDS)),
                c(C_SS_1) / c(C_PAIRS_1) - mean_sign**2,
                c(C_SS_10) / c(C_PAIRS_10) - mean_sign**2,
            ],
            axis=-1,
        )
    return out


def sign_sums(signs: np.ndarray) -> np.ndarray:
    """n, Σs, and per lag the pairs and Σ s_t s_{t+l} of one sign sequence."""
    s = np.asarray(signs, dtype=np.float64)
    out = [len(s), s.sum()]
    for lag in LAGS:
        k = max(len(s) - lag, 0)
        out += [k, float((s[:k] * s[lag : lag + k]).sum()) if k else 0.0]
    return np.array(out)


def run_sums(r) -> np.ndarray:
    """The piece sums of one simulated run (a `SimulationResult`)."""
    v = np.zeros(COLUMNS)
    n = len(r.mids)
    v[C_SAMPLES] = n
    v[C_TWO_SIDED] = r.spread_counts.sum()
    v[C_TOUCH] = (r.bid_depth[0] + r.ask_depth[0]) * n
    v[C_DEPTH] = (r.bid_depth.sum() + r.ask_depth.sum()) * n
    v[C_WIDE] = r.spread_counts[2:].sum()
    v[C_SIDE_SAMPLES], v[C_GAP_FOUND], v[C_GAP_SUM] = r.gap_counts
    dp, x = qr.agent_intervals(r.mids, r.ofi)
    v[C_RV1_SS], v[C_RV1_SEC] = (dp**2).sum(), float(len(dp))
    n60 = (n - 1) // 600
    m60 = r.mids[: n60 * 600 + 1 : 600]
    v[C_RV60_SS], v[C_RV60_SEC] = (np.diff(m60) ** 2).sum(), n60 * 60.0
    v[C_OFI_N : C_OFI_SXY + 1] = [len(x), x.sum(), dp.sum(), (x * x).sum(), (dp * dp).sum(),
                                  (x * dp).sum()]
    v[C_SECONDS] = n * SAMPLE_S
    v[C_AGG_N : C_SS_10 + 1] = sign_sums(r.aggressor_signs)
    return v


def depth_piece_sums(series: np.ndarray, lot: float = ac.LOT_USD) -> dict[int, np.ndarray]:
    """Depth columns of each piece of one day's depth series (USD amounts → lots)."""
    if len(series) == 0:
        return {}
    piece = series["ts"] // BLOCK_US
    out = {}
    for p in np.unique(piece):
        s = series[piece == p]
        v = np.zeros(COLUMNS)
        v[C_SAMPLES] = v[C_TWO_SIDED] = len(s)
        v[C_TOUCH] = s["touch"].sum() / lot
        v[C_DEPTH] = s["depth"].sum() / lot
        v[C_WIDE] = (s["spread"] >= 2 - qr.EPS).sum()
        v[C_SIDE_SAMPLES] = 2 * len(s)
        gaps = np.concatenate([s["bid_gap"], s["ask_gap"]])
        v[C_GAP_FOUND] = (gaps > 0).sum()
        v[C_GAP_SUM] = gaps.sum()
        out[int(p)] = v
    return out


def flow_piece_sums(ds: qr.DayStats) -> dict[int, np.ndarray]:
    """Variance, OFI and aggressive-order columns of each piece of one day. As in
    `queue_reactive.statistics`, only pieces with observed two-sided time are kept."""
    out = {int(p): np.zeros(COLUMNS) for p in ds.piece_time}

    def at(p):
        return out.get(int(p))

    for p, sec in ds.piece_time.items():
        out[int(p)][C_SECONDS] += sec
    for p, o in ds.ofi.items():
        if (v := at(p)) is not None:
            v[C_OFI_N : C_OFI_SXY + 1] += o
    for p, r in ds.rv[1].items():
        if (v := at(p)) is not None:
            v[[C_RV1_SS, C_RV1_SEC]] += r[:2]
    for p, r in ds.rv[60].items():
        if (v := at(p)) is not None:
            v[[C_RV60_SS, C_RV60_SEC]] += r[:2]
    if ds.lags is not None:
        ls = ds.lags
        assert list(qr.LAGS) == list(LAGS)
        for j, p in enumerate(ds.lag_pieces):
            v = at(p)
            if v is None:
                continue
            v[C_AGG_N] += ls.n[j]
            v[C_AGG_S] += ls.s[j]
            v[C_PAIRS_1] += ls.pairs[0, j]
            v[C_SS_1] += ls.ss[0, j]
            v[C_PAIRS_10] += ls.pairs[1, j]
            v[C_SS_10] += ls.ss[1, j]
    return out


def _data_day_job(args) -> dict[int, np.ndarray]:
    processed, day = args
    processed = Path(processed)
    series = ac.read_series(ac.depth_paths(processed, day)[1])
    book, events = qr.load_day(processed, day)
    flow = flow_piece_sums(qr.day_stats(book, events))
    out = depth_piece_sums(series)
    for p, v in flow.items():
        out.setdefault(p, np.zeros(COLUMNS))
        out[p] = out[p] + v
    return out


def data_pieces(processed: Path, days, workers: int) -> np.ndarray:
    """(pieces, COLUMNS) sums of the given days, pieces in time order."""
    with ProcessPoolExecutor(max_workers=workers) as ex:
        per_day = list(ex.map(_data_day_job, [(str(processed), d) for d in days]))
    merged: dict[int, np.ndarray] = {}
    for d in per_day:
        for p, v in d.items():
            merged[p] = merged.get(p, np.zeros(COLUMNS)) + v
    return np.array([merged[p] for p in sorted(merged)])


def bootstrap(pieces: np.ndarray, boot: int = BOOT, seed: int = BOOT_SEED):
    """Point statistics and their bootstrap covariance (resampling whole pieces)."""
    n = len(pieces)
    rng = np.random.default_rng(seed)
    idx = rng.integers(0, n, size=(boot, n))
    w = np.zeros((boot, n))
    np.add.at(w, (np.repeat(np.arange(boot), n), idx.ravel()), 1.0)
    point = moments(pieces.sum(axis=0))
    bs = moments(w @ pieces)
    ok = np.all(np.isfinite(bs), axis=1)
    cov = np.cov(bs[ok], rowvar=False)
    return point, cov, int(ok.sum())


# ---------------------------------------------------------------------------
# Simulation side
# ---------------------------------------------------------------------------


def _run_job(args) -> np.ndarray:
    seed, steps, preset, params = args
    from sentinel_analysis import engine

    r = engine.run_simulation(seed=seed, steps=steps, preset=preset, spoofer="absent",
                              params=params)
    return run_sums(r)


def run_seeds(seeds, steps: int, preset: str, params: dict) -> np.ndarray:
    """The piece sums of a run per seed: a job for the scheduler."""
    return np.array([_run_job((s, steps, preset, params)) for s in seeds])


class Simulator:
    """Simulated piece sums for parameter values, with a pool kept across calls."""

    def __init__(self, workers: int, seeds=ESTIMATION_SEEDS, steps: int = STEPS,
                 preset: str = PRESET):
        self.use(seeds)
        self.preset = preset
        self.steps = steps
        self.pool = ProcessPoolExecutor(max_workers=workers)
        self.runs = 0

    def use(self, seeds) -> None:
        """The seeds of every evaluation from now on, and those of the Jacobian."""
        self.seeds = tuple(seeds)
        few = self.seeds[:JACOBIAN_RUNS]
        self.jacobian_seeds = few if len(few) < len(self.seeds) else None

    def pieces(self, params: dict, seeds=None) -> np.ndarray:
        seeds = self.seeds if seeds is None else tuple(seeds)
        jobs = [(s, self.steps, self.preset, params) for s in seeds]
        out = np.array(list(self.pool.map(_run_job, jobs, chunksize=max(1, len(jobs) // 48))))
        self.runs += len(jobs)
        return out

    def close(self):
        self.pool.shutdown()


@dataclass
class Fit:
    x: np.ndarray
    values: dict
    objective: float
    evaluations: int
    converged: bool
    sim_moments: np.ndarray
    sim_seconds: float
    tau: float = 0.0
    jacobian: np.ndarray | None = None
    se: np.ndarray | None = None
    j_stat: float = float("nan")
    j_df: int = 0
    j_p: float = float("nan")
    singular_values: list = field(default_factory=list)
    seconds: float = 0.0


def fit(
    sim: Simulator,
    data: np.ndarray,
    cov: np.ndarray,
    data_seconds: float,
    x0: np.ndarray,
    params=PARAMETERS,
    fixed: dict | None = None,
    log=print,
    moment_fn=None,
    method: str = "lm",
) -> Fit:
    """Minimises gᵀWg over the transformed parameters, then the Jacobian, SEs and J.
    ``moment_fn`` replaces `moments` (tests)."""
    stat = moments if moment_fn is None else moment_fn
    t0 = time.time()
    w = np.linalg.inv(cov)
    cache: dict[tuple, tuple[float, np.ndarray, float]] = {}
    slopes: dict[tuple, np.ndarray] = {}
    few = getattr(sim, "jacobian_seeds", None)

    def nearby(x):
        """Moments for a finite difference, from the first runs if the simulator has more."""
        if few is None:
            return evaluate(x)[1]
        key = tuple(np.round(np.asarray(x, dtype=np.float64), 10))
        if key not in slopes:
            slopes[key] = stat(sim.pieces(from_x(x, params, fixed), seeds=few).sum(axis=0))
        return slopes[key]

    def evaluate(x):
        key = tuple(np.round(np.asarray(x, dtype=np.float64), 10))
        if key not in cache:
            pcs = sim.pieces(from_x(x, params, fixed))
            m = stat(pcs.sum(axis=0))
            g = data - m
            q = float(g @ w @ g) if np.all(np.isfinite(g)) else 1e12
            cache[key] = (q, m, float(pcs[:, C_SAMPLES].sum() * SAMPLE_S))
            if method == "nelder-mead" and len(cache) % 25 == 0:
                log(f"  {len(cache)} evaluations, best {min(v[0] for v in cache.values()):.3f}")
        return cache[key]

    def jacobian(x):
        """Central differences of the simulated moments (common random numbers)."""
        cols = []
        for i in range(k):
            e = np.eye(k)[i] * JACOBIAN_STEP
            cols.append((nearby(x + e) - nearby(x - e)) / (2 * JACOBIAN_STEP))
        return np.nan_to_num(np.array(cols).T)

    k = len(x0)
    x = np.asarray(x0, dtype=np.float64)
    if method == "nelder-mead":
        simplex = np.vstack([x] + [x + NM_STEP * np.eye(k)[i] for i in range(k)])
        r1 = minimize(lambda z: evaluate(z)[0], x, method="Nelder-Mead",
                      options={"initial_simplex": simplex, "maxfev": NM_MAXFEV,
                               "xatol": NM_XATOL, "fatol": NM_FATOL})
        simplex = np.vstack([r1.x] + [r1.x + RESTART_STEP * np.eye(k)[i] for i in range(k)])
        r2 = minimize(lambda z: evaluate(z)[0], r1.x, method="Nelder-Mead",
                      options={"initial_simplex": simplex, "maxfev": RESTART_MAXFEV,
                               "xatol": NM_XATOL, "fatol": NM_FATOL})
        x = np.array(min(cache, key=lambda kk: cache[kk][0]))
        converged = bool(r1.success and r2.success)
        g_mat = jacobian(x)
    else:
        # Levenberg–Marquardt on the moments.
        q = evaluate(x)[0]
        g_mat = jacobian(x)
        lam, jacobians, rejections, converged = LM_LAMBDA, 1, 0, False
        while jacobians <= LM_MAX_JACOBIANS and rejections < LM_MAX_REJECTIONS:
            m = evaluate(x)[1]
            a = g_mat.T @ w @ g_mat
            b = g_mat.T @ w @ (data - m)
            damp = lam * np.diag(np.maximum(np.diag(a), 1e-12 * max(np.trace(a), 1.0)))
            try:
                step = np.linalg.solve(a + damp, b)
            except np.linalg.LinAlgError:
                lam *= LM_UP
                rejections += 1
                continue
            length = float(np.linalg.norm(step))
            if length > LM_MAX_STEP:
                step *= LM_MAX_STEP / length
                length = LM_MAX_STEP
            qn = evaluate(x + step)[0]
            if qn < q:
                gain = (q - qn) / q
                x, q = x + step, qn
                lam /= LM_DOWN
                rejections = 0
                log(f"  step {jacobians}: objective {q:.3f}, length {length:.4f}, "
                    f"{len(cache) + len(slopes)} evaluations")
                if gain < LM_GAIN_TOL or length < LM_STEP_TOL:
                    converged = True
                    g_mat = jacobian(x)
                    break
                g_mat = jacobian(x)
                jacobians += 1
            else:
                lam *= LM_UP
                rejections += 1
        if not converged:
            g_mat = jacobian(x)
    q, m, secs = evaluate(x)
    out = Fit(x=x, values=from_x(x, params, fixed), objective=q,
              evaluations=len(cache) + len(slopes),
              converged=converged, sim_moments=m, sim_seconds=secs)
    out.tau = secs / data_seconds
    out.jacobian = g_mat
    scale = 1.0 + 1.0 / out.tau
    info = g_mat.T @ w @ g_mat
    try:
        var = scale * np.linalg.inv(info)
        out.se = np.sqrt(np.clip(np.diag(var), 0.0, None))
    except np.linalg.LinAlgError:
        out.se = np.full(k, np.inf)
    g = data - m
    out.j_stat = float(g @ np.linalg.inv(scale * cov) @ g)
    out.j_df = len(data) - k
    out.j_p = float(chi2.sf(out.j_stat, out.j_df)) if out.j_df > 0 else float("nan")
    root = np.linalg.cholesky(w)
    out.singular_values = [float(s) for s in np.linalg.svd(root.T @ g_mat, compute_uv=False)]
    out.seconds = time.time() - t0
    return out


def fit_json(f: Fit, data: np.ndarray, params=PARAMETERS) -> dict:
    return {
        "values": f.values,
        "transformed": {p.name: float(v) for p, v in zip(params, f.x)},
        "standard_errors_transformed": {p.name: float(s) for p, s in zip(params, f.se)},
        "intervals_95": {
            p.name: [p.from_x(float(v - 1.96 * s)), p.from_x(float(v + 1.96 * s))]
            for p, v, s in zip(params, f.x, f.se)
        },
        "weakly_identified": [p.name for p, s in zip(params, f.se) if not s < WEAK_SE],
        "objective": f.objective,
        "evaluations": f.evaluations,
        "converged": f.converged,
        "tau": f.tau,
        "simulated_hours": f.sim_seconds / 3600,
        "j_statistic": f.j_stat,
        "j_degrees_of_freedom": f.j_df,
        "j_p_value": f.j_p,
        "singular_values": f.singular_values,
        "jacobian": {m: {p.name: float(f.jacobian[i, j]) for j, p in enumerate(params)}
                     for i, m in enumerate(MOMENTS)},
        "moments": {m: {"data": float(data[i]), "model": float(f.sim_moments[i])}
                    for i, m in enumerate(MOMENTS)},
        "wall_seconds": f.seconds,
    }


# ---------------------------------------------------------------------------
# Recovery, real-data fit and validation
# ---------------------------------------------------------------------------


def runs_for(seconds: float, per_run_seconds: float) -> int:
    return max(2, round(seconds / per_run_seconds))


def replication_seeds(r: int) -> tuple[range, int]:
    """Estimation seeds of replication r, and the number its data seeds follow. Each
    replication has its own, so that the chance error of the simulated runs is not shared."""
    first = 10_000_000 * r + 1
    return range(first, first + len(ESTIMATION_SEEDS)), 20_000_000 + 100_000 * r


def recovery(repo: Path, processed: Path | None, workers: int, replications: int,
             data_seconds: float, log=print, partial=None) -> dict:
    truth = start_values(repo)
    x_true = to_x(truth)
    fixed = {k: v for k, v in truth.items() if k not in {p.name for p in PARAMETERS}}
    sim = Simulator(workers)
    try:
        probe = sim.pieces(truth, seeds=[100_000 + j for j in range(1, 13)])
        per_run = float(probe[:, C_SAMPLES].mean() * SAMPLE_S)
        n_runs = runs_for(data_seconds, per_run)
        log(f"recovery: {n_runs} runs per pseudo-data set ({per_run:.0f} s each)")
        reps = []
        r = 0
        while r < replications:
            r += 1
            own, base = replication_seeds(r)
            sim.use(own)
            pcs = sim.pieces(truth, seeds=[base + j for j in range(1, n_runs + 1)])
            point, cov, ok = bootstrap(pcs)
            secs = float(pcs[:, C_SAMPLES].sum() * SAMPLE_S)
            f = fit(sim, point, cov, secs, x_true + RECOVERY_OFFSET, fixed=fixed, log=log)
            log(f"replication {r}: {f.evaluations} evaluations, {f.seconds / 60:.1f} min, "
                f"J {f.j_stat:.2f}")
            reps.append({"replication": r, "bootstrap_valid": ok, "fit": fit_json(f, point)})
            if r == 1 and f.seconds > COST_LIMIT_S and replications > COST_REPLICATIONS:
                replications = COST_REPLICATIONS
                log(f"first fit took {f.seconds / 60:.1f} min: {replications} replications")
            if partial is not None:
                partial({"replications_done": r, "replications_planned": replications,
                         "runs_per_data_set": n_runs, "replications": reps})
    finally:
        sim.close()
    return {"truth": truth, "truth_transformed": dict(zip([p.name for p in PARAMETERS],
                                                          map(float, x_true))),
            "runs_per_data_set": n_runs, "data_seconds": data_seconds,
            "replications": reps, "criteria": recovery_criteria(reps, x_true)}


def recovery_criteria(reps: list[dict], x_true: np.ndarray, params=PARAMETERS) -> dict:
    names = [p.name for p in params]
    est = np.array([[r["fit"]["transformed"][n] for n in names] for r in reps])
    se = np.array([[r["fit"]["standard_errors_transformed"][n] for n in names] for r in reps])
    j = np.array([r["fit"]["j_statistic"] for r in reps])
    df = reps[0]["fit"]["j_degrees_of_freedom"]
    n = len(reps)
    need_cover = 8 if n >= 10 else 5
    max_reject = 3 if n >= 10 else 2
    bias = est.mean(axis=0) - x_true
    mean_se = se.mean(axis=0)
    covered = (np.abs(est - x_true) <= 1.96 * se).sum(axis=0)
    rejected = int((j > chi2.ppf(0.95, df)).sum())
    out = {
        "replications": n,
        "bias": {nm: {"bias": float(b), "mean_se": float(s), "pass": bool(abs(b) <= s)}
                 for nm, b, s in zip(names, bias, mean_se)},
        "coverage": {nm: {"covered": int(c), "required": need_cover, "pass": bool(c >= need_cover)}
                     for nm, c in zip(names, covered)},
        "test_size": {"rejected": rejected, "allowed": max_reject,
                      "pass": bool(rejected <= max_reject)},
    }
    out["bias_pass"] = all(v["pass"] for v in out["bias"].values())
    out["coverage_pass"] = all(v["pass"] for v in out["coverage"].values())
    return out


def real_fit(repo: Path, processed: Path, workers: int, log=print) -> dict:
    pcs = data_pieces(processed, TRAIN_DAYS, workers)
    point, cov, ok = bootstrap(pcs)
    secs = float(pcs[:, C_SAMPLES].sum() * SAMPLE_S)
    start = start_values(repo)
    start0 = start_values(repo, COMPARISON_STARTS)
    out = {"train_days": TRAIN_DAYS, "pieces": len(pcs), "data_seconds": secs,
           "bootstrap_valid": ok, "data_moments": dict(zip(MOMENTS, map(float, point))),
           "data_standard_errors": dict(zip(MOMENTS, map(float, np.sqrt(np.diag(cov))))),
           "start": start, "comparison_start": start0}
    sim, sim0 = Simulator(workers), Simulator(workers, preset=COMPARISON_PRESET)
    fixed = {k: v for k, v in start.items() if k not in {p.name for p in PARAMETERS}}
    out["fixed"] = fixed
    try:
        log("fitting M1 (following, eight parameters)")
        f1 = fit(sim, point, cov, secs, to_x(start), fixed=fixed, log=log)
        out["m1"] = fit_json(f1, point)
        log(f"M1: J {f1.j_stat:.2f} on {f1.j_df}, {f1.evaluations} evaluations")
        params0 = COMPARISON_PARAMETERS
        log("fitting M0 (orders that do not follow, six parameters)")
        f0 = fit(sim0, point, cov, secs, to_x(start0, params0), params=params0, log=log)
        out["m0"] = fit_json(f0, point, params0)
        log(f"M0: J {f0.j_stat:.2f} on {f0.j_df}, {f0.evaluations} evaluations")
    finally:
        sim.close()
        sim0.close()
    return out


def _validation_job(args):
    seed, steps, params = args
    from sentinel_analysis import engine

    r = engine.run_simulation(seed=seed, steps=steps, preset=PRESET, spoofer="absent",
                              params=params)
    return run_sums(r), (r.bid_depth + r.ask_depth) * len(r.mids)


def validate(repo: Path, raw: Path, processed: Path, fit_result: dict, workers: int,
             unseen_raw: Path | None = None, unseen: Path | None = None) -> dict:
    values = fit_result["m1"]["values"]
    ac.ensure_depth(raw, processed, TRAIN_DAYS + TEST_DAYS, workers)
    base = ac.validation_data(processed, repo)
    with ProcessPoolExecutor(max_workers=workers) as ex:
        res = list(ex.map(_validation_job, [(s, STEPS, values) for s in VALIDATION_SEEDS]))
    pcs = np.array([r[0] for r in res])
    profile = sum(r[1] for r in res)
    model = model_summary(pcs)
    model["depth_profile"] = (profile / profile.sum()).tolist()
    model["seeds"] = [VALIDATION_SEEDS[0], VALIDATION_SEEDS[-1]]
    test = data_pieces(processed, TEST_DAYS, workers)
    point, cov, ok = bootstrap(test)
    m = moments(pcs.sum(axis=0))
    tau = float(pcs[:, C_SAMPLES].sum() / test[:, C_SAMPLES].sum())
    g = point - m
    j_test = float(g @ np.linalg.inv((1 + 1 / tau) * cov) @ g)
    out = {
        "fit": "docs/evidence/simulated-moments.json (m1)",
        "values": values,
        "data": base,
        "model": model,
        "criteria_test": ac.criteria(model, base["train"], base["test"]),
        "criteria_train": ac.criteria(model, base["train"], base["train"]),
        "held_out_moments": {mm: {"test": float(point[i]), "model": float(m[i])}
                             for i, mm in enumerate(MOMENTS)},
        "held_out_j": {"statistic": j_test, "degrees_of_freedom": len(MOMENTS),
                       "p_value": float(chi2.sf(j_test, len(MOMENTS))), "tau": tau,
                       "bootstrap_valid": ok},
        "note": "simulation (model) against Deribit test days; nothing fitted on them",
    }
    if unseen is not None and unseen_raw is not None:
        data = ac.unseen_data(unseen_raw, unseen, repo, workers)
        out["unseen_days"] = ac.UNSEEN_DAYS
        out["data"]["unseen"] = data
        # the limits' values as used on the test days, fixed before these days were downloaded
        out["criteria_unseen"] = ac.criteria_at(model, data, out["criteria_test"])
    return out


def model_summary(pcs: np.ndarray) -> dict:
    """The eight checks' statistics from simulated piece sums, without the depth profile
    (not kept per piece; the validation adds it from the runs' means)."""
    s = pcs.sum(axis=0)
    m = moments(s)
    return {
        "simulated_hours": float(s[C_SAMPLES] * SAMPLE_S / 3600),
        "touch_share": float(m[0]),
        "total_depth_lots": float(math.exp(m[1])),
        "mean_next_level_gap": float(math.exp(m[2])),
        "next_level_share": float(s[C_GAP_FOUND] / s[C_SIDE_SAMPLES]),
        "wide_spread_share": float(m[3]),
        "rv_1s": float(math.exp(m[4])),
        "rv_60s": float(math.exp(m[5])),
        "ofi_r2_1s": float(m[6]),
    }


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    mode = ap.add_mutually_exclusive_group(required=True)
    mode.add_argument("--recovery", action="store_true")
    mode.add_argument("--fit", action="store_true")
    mode.add_argument("--validate", action="store_true")
    ap.add_argument("--raw", type=Path, default=Path("data/raw/tardis/deribit"))
    ap.add_argument("--processed", type=Path, default=Path("data/processed/tardis/deribit"))
    ap.add_argument("--repo", type=Path, default=Path("."))
    ap.add_argument("--fit-result", type=Path)
    ap.add_argument("--unseen-raw", type=Path, help="validation: folder of the raw unseen days")
    ap.add_argument("--unseen", type=Path, help="validation: folder of the processed unseen days")
    ap.add_argument("--replications", type=int, default=RECOVERY_REPLICATIONS)
    ap.add_argument("--data-seconds", type=float,
                    help="observed seconds of the training data (recovery); "
                         "computed from --processed when omitted")
    ap.add_argument("--partial", type=Path, help="recovery: file rewritten after each replication")
    ap.add_argument("--workers", type=int, default=os.cpu_count() or 4)
    ap.add_argument("--out", type=Path, required=True)
    a = ap.parse_args(argv)
    if a.recovery:
        secs = a.data_seconds
        if secs is None:
            secs = float(data_pieces(a.processed, TRAIN_DAYS, a.workers)[:, C_SAMPLES].sum()
                         * SAMPLE_S)
        part = None if a.partial is None else (lambda d: ac.write_json(a.partial, d))
        result = recovery(a.repo, a.processed, a.workers, a.replications, secs, partial=part)
    elif a.fit:
        result = real_fit(a.repo, a.processed, a.workers)
    else:
        if a.fit_result is None:
            ap.error("--validate needs --fit-result")
        fr = json.loads(a.fit_result.read_text(encoding="utf-8"))
        if (a.unseen is None) != (a.unseen_raw is None):
            ap.error("--unseen and --unseen-raw go together")
        result = validate(a.repo, a.raw, a.processed, fr, a.workers, a.unseen_raw, a.unseen)
    ac.write_json(a.out, result)


if __name__ == "__main__":
    main()
