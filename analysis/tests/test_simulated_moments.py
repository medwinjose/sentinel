"""The simulated-moments estimator: statistics of piece sums by hand, the bootstrap, the
minimiser, standard errors and J on a linear model with a known answer, the recovery criteria,
and the model side's agreement with the estimated configuration's validation statistics."""

import itertools
import math
import os

import numpy as np
import pytest

from sentinel_analysis.empirical import agent_calibration as ac
from sentinel_analysis.empirical import queue_reactive as qr
from sentinel_analysis.empirical import simulated_moments as sm


def piece(**cols) -> np.ndarray:
    v = np.zeros(sm.COLUMNS)
    for k, x in cols.items():
        v[getattr(sm, k)] = x
    return v


def test_moments_by_hand():
    s = piece(
        C_SAMPLES=10, C_TWO_SIDED=8, C_TOUCH=30, C_DEPTH=120, C_WIDE=2, C_SIDE_SAMPLES=20,
        C_GAP_FOUND=4, C_GAP_SUM=12, C_RV1_SS=50, C_RV1_SEC=5, C_RV60_SS=600, C_RV60_SEC=120,
        C_SECONDS=40, C_AGG_N=8, C_AGG_S=2, C_PAIRS_1=7, C_SS_1=3, C_PAIRS_10=2, C_SS_10=-2,
    )
    # OFI: x = (1, 2, 3), y = (2, 4, 7) — R² of y on x.
    x, y = np.array([1.0, 2, 3]), np.array([2.0, 4, 7])
    s[sm.C_OFI_N : sm.C_OFI_SXY + 1] = [3, x.sum(), y.sum(), (x * x).sum(), (y * y).sum(),
                                        (x * y).sum()]
    r2 = np.corrcoef(x, y)[0, 1] ** 2
    want = [30 / 120, math.log(12.0), math.log(3.0), 2 / 8, math.log(10.0), math.log(5.0), r2,
            math.log(0.2), 3 / 7 - 0.0625, -1.0 - 0.0625]
    assert np.allclose(sm.moments(s), want)
    # Works on a stack of sums too.
    assert np.allclose(sm.moments(np.stack([s, s])), [want, want])


def test_sign_sums():
    got = sm.sign_sums(np.array([1, 1, -1, 1]))
    # n, Σs, lag 1: 3 pairs with products 1, −1, −1; lag 10: none.
    assert list(got) == [4, 2, 3, -1, 0, 0]
    long = np.tile([1, -1], 10)
    g = sm.sign_sums(long)
    assert list(g[4:]) == [10, 10]  # lag 10 is even: every product +1


def test_depth_piece_sums():
    s = np.zeros(4, dtype=ac.SERIES_DTYPE)
    s["ts"] = [0, 100_000, sm.BLOCK_US, sm.BLOCK_US + 1]
    s["touch"] = [20, 40, 10, 10]
    s["depth"] = [100, 100, 50, 30]
    s["spread"] = [1, 2, 3, 1]
    s["bid_gap"] = [1, 0, 2, 0]
    s["ask_gap"] = [3, 0, 0, 0]
    out = sm.depth_piece_sums(s, lot=10)
    assert sorted(out) == [0, 1]
    a = out[0]
    assert (a[sm.C_SAMPLES], a[sm.C_TOUCH], a[sm.C_DEPTH], a[sm.C_WIDE]) == (2, 6, 20, 1)
    assert (a[sm.C_SIDE_SAMPLES], a[sm.C_GAP_FOUND], a[sm.C_GAP_SUM]) == (4, 2, 4)
    b = out[1]
    assert (b[sm.C_WIDE], b[sm.C_GAP_FOUND], b[sm.C_GAP_SUM]) == (1, 1, 2)


def test_bootstrap_matches_the_variance_of_a_mean():
    rng = np.random.default_rng(1)
    n = 400
    pcs = np.zeros((n, sm.COLUMNS))
    pcs[:, sm.C_DEPTH] = 1.0
    pcs[:, sm.C_TOUCH] = rng.normal(0.5, 0.1, n)
    # The other statistics need non-degenerate sums; fill them with noise.
    for c in (sm.C_SAMPLES, sm.C_TWO_SIDED, sm.C_GAP_FOUND, sm.C_RV1_SEC, sm.C_RV60_SEC,
              sm.C_SECONDS, sm.C_PAIRS_1, sm.C_PAIRS_10, sm.C_AGG_N):
        pcs[:, c] = 10.0
    for c in (sm.C_WIDE, sm.C_GAP_SUM, sm.C_RV1_SS, sm.C_RV60_SS, sm.C_SS_1, sm.C_SS_10):
        pcs[:, c] = rng.uniform(1, 5, n)
    x, y = rng.normal(size=(2, n, 5))
    pcs[:, sm.C_OFI_N] = 5
    pcs[:, sm.C_OFI_SX], pcs[:, sm.C_OFI_SY] = x.sum(1), (x + y).sum(1)
    pcs[:, sm.C_OFI_SXX], pcs[:, sm.C_OFI_SYY] = (x * x).sum(1), ((x + y) ** 2).sum(1)
    pcs[:, sm.C_OFI_SXY] = (x * (x + y)).sum(1)
    point, cov, ok = sm.bootstrap(pcs, boot=2000, seed=3)
    assert ok == 2000
    assert point[0] == pytest.approx(pcs[:, sm.C_TOUCH].mean())
    want = pcs[:, sm.C_TOUCH].var(ddof=1) / n
    assert cov[0, 0] == pytest.approx(want, rel=0.15)


class LinearSim:
    """Pieces whose statistics (columns 15–24, summed over runs) are A·x + b plus noise that
    depends on the seed only (common random numbers)."""

    def __init__(self, a, b, params, seeds=20, noise=0.0):
        self.a, self.b, self.params, self.seeds = a, b, params, list(range(seeds))
        rng = np.random.default_rng(7)
        self.eps = noise * rng.normal(size=(len(self.seeds), len(b)))
        self.calls = 0

    def pieces(self, values, seeds=None):
        self.calls += 1
        x = sm.to_x(values, self.params)
        m = self.a @ x + self.b
        out = np.zeros((len(self.seeds), sm.COLUMNS))
        out[:, sm.C_SAMPLES] = 36_000  # one simulated hour per run at 0.1 s
        out[:, 15:25] = (m + self.eps) / len(self.seeds)
        return out


def linear_problem(k=3, seed=2):
    rng = np.random.default_rng(seed)
    params = tuple(sm.PARAMETERS[i] for i in range(1, 1 + k))
    a = rng.normal(size=(10, k))
    b = rng.normal(size=10)
    truth = {p.name: v for p, v in zip(params, (0.8, 25.0, 0.03))}
    return params, a, b, truth


def stat(s):
    return s[..., 15:25]


def test_fit_recovers_a_linear_model_with_its_standard_errors():
    params, a, b, truth = linear_problem()
    sim = LinearSim(a, b, params)
    data = a @ sm.to_x(truth, params) + b
    cov = np.diag(np.linspace(0.01, 0.05, 10))
    data_seconds = 10 * 3600.0
    x0 = sm.to_x(truth, params) + 0.5
    f = sm.fit(sim, data, cov, data_seconds, x0, params=params, log=lambda *_: None,
               moment_fn=stat)
    assert np.allclose(f.x, sm.to_x(truth, params), atol=0.02)
    assert f.tau == pytest.approx(2.0)  # 20 simulated hours against 10 observed
    w = np.linalg.inv(cov)
    want = np.sqrt(np.diag(1.5 * np.linalg.inv(a.T @ w @ a)))
    assert np.allclose(f.se, want, rtol=1e-6)
    assert np.allclose(f.jacobian, a, atol=1e-8)
    assert f.j_stat < 0.05 and f.j_df == 7
    js = sm.fit_json(f, data, params)
    assert set(js["values"]) == {p.name for p in params}
    assert js["weakly_identified"] == [p.name for p, s in zip(params, want) if s >= sm.WEAK_SE]


def test_fit_with_a_fixed_parameter_and_a_wrong_model():
    params, a, b, truth = linear_problem()
    sim = LinearSim(a, b, params)
    data = a @ sm.to_x(truth, params) + b
    data[0] += 3.0  # no parameter value reaches this: J must be large
    cov = np.eye(10) * 0.01
    f = sm.fit(sim, data, cov, 10 * 3600.0, sm.to_x(truth, params), params=params,
               fixed={"touch_join": 0.0}, log=lambda *_: None, moment_fn=stat)
    assert f.values["touch_join"] == 0.0
    assert f.j_p < 1e-6


def test_recovery_criteria():
    params, _, _, truth = linear_problem()
    x0 = sm.to_x(truth, params)

    def rep(shift, se, j):
        return {"fit": {"transformed": {p.name: float(v) for p, v in zip(params, x0 + shift)},
                        "standard_errors_transformed": {p.name: se for p in params},
                        "j_statistic": j, "j_degrees_of_freedom": 7}}

    good = [rep(np.full(3, 0.1 * (-1) ** i), 0.2, 3.0) for i in range(10)]
    c = sm.recovery_criteria(good, x0, params)
    assert c["bias_pass"] and c["coverage_pass"] and c["test_size"]["pass"]
    biased = [rep(np.full(3, 0.3), 0.2, 20.0) for _ in range(10)]
    c = sm.recovery_criteria(biased, x0, params)
    assert not c["bias_pass"]
    assert c["coverage"][params[0].name]["covered"] == 10  # 0.3 < 1.96 · 0.2
    assert not c["test_size"]["pass"]
    far = [rep(np.full(3, 0.5), 0.2, 1.0) for _ in range(6)]
    c = sm.recovery_criteria(far, x0, params)
    assert c["coverage"][params[0].name]["required"] == 5 and not c["coverage_pass"]


def test_transforms_round_trip():
    v = {"touch_join": 0.3, "mean_lifetime": 0.6, "noise_mu": 34.5, "p_cross": 0.01,
         "informed_mu": 1.0, "sigma_sq": 204.0}
    back = sm.from_x(sm.to_x(v))
    assert all(back[k] == pytest.approx(v[k]) for k in v)


def _engine_available():
    from sentinel_analysis import engine

    try:
        engine.load_library()
        return True
    except engine.EngineUnavailable:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        return False


def test_run_sums_agree_with_the_validation_statistics():
    if not _engine_available():
        pytest.skip("engine library not built")
    from sentinel_analysis import engine

    r = engine.run_simulation(seed=3100, steps=60_000, preset="estimated", spoofer="absent")
    s = sm.run_sums(r)
    m = sm.moments(s)
    dp, x = qr.agent_intervals(r.mids, r.ofi)
    assert math.exp(m[4]) == pytest.approx((dp**2).sum() / len(dp))
    assert m[6] == pytest.approx(np.corrcoef(x, dp)[0, 1] ** 2)
    assert m[3] == pytest.approx(r.spread_counts[2:].sum() / r.spread_counts.sum())
    m60 = r.mids[::600]
    assert math.exp(m[5]) == pytest.approx((np.diff(m60) ** 2).sum() / ((len(m60) - 1) * 60.0))
    assert m[0] == pytest.approx(
        (r.bid_depth[0] + r.ask_depth[0]) / (r.bid_depth.sum() + r.ask_depth.sum()))
    assert math.exp(m[1]) == pytest.approx(r.bid_depth.sum() + r.ask_depth.sum())
    assert math.exp(m[2]) == pytest.approx(r.gap_counts[2] / r.gap_counts[1])
    signs = r.aggressor_signs
    assert math.exp(m[7]) == pytest.approx(len(signs) / (len(r.mids) * 0.1))
    c1 = (signs[:-1] * signs[1:]).mean() - signs.mean() ** 2
    assert m[8] == pytest.approx(c1)


class CurvedSim(LinearSim):
    """Statistics that are a nonlinear (exponential and quadratic) function of the parameters,
    with a small seed-fixed roughness, as common random numbers give."""

    def pieces(self, values, seeds=None):
        self.calls += 1
        x = sm.to_x(values, self.params)
        m = np.concatenate([np.exp(0.5 * self.a[:5] @ x), (self.a[5:] @ x) ** 2]) + self.b
        m = m + 1e-4 * np.sin(1e3 * x.sum())
        out = np.zeros((len(self.seeds), sm.COLUMNS))
        out[:, sm.C_SAMPLES] = 36_000
        out[:, 15:25] = m / len(self.seeds)
        return out


def test_fit_reaches_the_minimum_of_a_curved_model_from_a_distant_start():
    params, a, b, truth = linear_problem(seed=5)
    sim = CurvedSim(a * 0.3, b, params)
    x_true = sm.to_x(truth, params)
    data = sim.pieces(truth)[:, 15:25].sum(axis=0)
    cov = np.diag(np.full(10, 1e-6))  # tight, as in the real moments
    lines = []
    f = sm.fit(sim, data, cov, 10 * 3600.0, x_true + 0.5, params=params, log=lines.append,
               moment_fn=stat)
    # Every accepted step lowers the objective.
    accepted = [float(x.split("objective ")[1].split(",")[0]) for x in lines]
    assert len(accepted) >= 2
    assert all(b < a for a, b in itertools.pairwise(accepted))
    start = sim.pieces(sm.from_x(x_true + 0.5, params))[:, 15:25].sum(axis=0) - data
    assert accepted[0] < start @ np.linalg.inv(cov) @ start
    assert f.converged
    assert np.allclose(f.x, x_true, atol=0.01)
    assert f.objective < 1.0


class SteepSim(LinearSim):
    """One parameter whose statistics grow as exp(4x): from below, the linearised step
    overshoots the minimum."""

    def pieces(self, values, seeds=None):
        x = sm.to_x(values, self.params)
        m = np.exp(4 * x[0]) * self.a[:, 0] + self.b
        out = np.zeros((len(self.seeds), sm.COLUMNS))
        out[:, sm.C_SAMPLES] = 36_000
        out[:, 15:25] = m / len(self.seeds)
        return out


def test_a_step_that_raises_the_objective_is_rejected():
    params = (sm.PARAMETERS[5],)
    a = np.abs(np.random.default_rng(4).normal(size=(10, 1))) + 0.5
    sim = SteepSim(a, np.zeros(10), params)
    truth = {"sigma_sq": 1.0}
    data = sim.pieces(truth)[:, 15:25].sum(axis=0)
    lines = []
    f = sm.fit(sim, data, np.eye(10) * 1e-4, 36_000.0, sm.to_x(truth, params) - 0.5,
               params=params, log=lines.append, moment_fn=stat)
    accepted = [float(x.split("objective ")[1].split(",")[0]) for x in lines]
    assert all(b < a for a, b in itertools.pairwise(accepted))
    assert abs(f.x[0]) < 0.01
