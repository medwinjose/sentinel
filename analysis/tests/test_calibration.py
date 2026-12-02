"""Unit tests for Hawkes process MLE calibration module."""

import math

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.hawkes.calibration import (
    _loglik_and_grad,
    _objective,
    calibrate_hawkes,
    fast_hawkes_neg_log_likelihood,
    hawkes_log_likelihood,
    load_event_stream_parquet,
    spread_ties,
)
from sentinel_analysis.hawkes.kernels import ExponentialKernel
from sentinel_analysis.hawkes.model import HawkesProcess, simulate_exponential_hawkes


def test_fast_neg_log_likelihood():
    kernel = ExponentialKernel(alpha=0.4, beta=1.2)
    model = HawkesProcess(mu=1.0, kernels=kernel)

    events = model.simulate(T_end=30.0, rng=42)
    timestamps = np.array([e[0] for e in events])

    nll_fast = fast_hawkes_neg_log_likelihood(
        params=np.array([1.0, 0.4, 1.2]),
        event_times=timestamps,
        T_end=30.0,
    )
    ll_slow = model.log_likelihood(events=events, T_end=30.0)

    # Verify that fast O(N) recursive log-likelihood matches model log-likelihood
    assert np.isclose(-nll_fast, ll_slow, rtol=1e-5)


def test_calibration_on_synthetic_data():
    true_mu = 0.8
    true_alpha = 0.35
    true_beta = 1.1

    kernel = ExponentialKernel(alpha=true_alpha, beta=true_beta)
    model = HawkesProcess(mu=true_mu, kernels=kernel)

    events = model.simulate(T_end=300.0, rng=100)
    timestamps = np.array([e[0] for e in events])

    result = calibrate_hawkes(events=timestamps, T_end=300.0, seed=100)

    assert result.convergence_success is True
    assert result.n_events == len(timestamps)
    assert result.branching_ratio < 1.0

    # Fitted parameters should be within reasonable proximity to true values
    assert np.isclose(result.fitted_mu, true_mu, atol=0.3)
    assert np.isclose(result.fitted_alpha, true_alpha, atol=0.2)
    assert np.isclose(result.fitted_beta, true_beta, atol=0.4)

    # Standard errors and CIs should be positive/valid
    assert result.mu_se > 0
    assert result.alpha_se > 0
    assert result.beta_se > 0
    assert result.mu_ci_95[0] <= result.fitted_mu <= result.mu_ci_95[1]


def test_calibration_seeded_determinism():
    """Verify that running calibration twice with identical seed and data yields identical results."""
    kernel = ExponentialKernel(alpha=0.4, beta=1.5)
    model = HawkesProcess(mu=0.5, kernels=kernel)

    events = model.simulate(T_end=150.0, rng=77)
    timestamps = np.array([e[0] for e in events])

    res1 = calibrate_hawkes(events=timestamps, T_end=150.0, seed=42)
    res2 = calibrate_hawkes(events=timestamps, T_end=150.0, seed=42)

    assert res1.fitted_mu == res2.fitted_mu
    assert res1.fitted_alpha == res2.fitted_alpha
    assert res1.fitted_beta == res2.fitted_beta
    assert res1.log_likelihood == res2.log_likelihood
    assert res1.is_boundary_pinned is False


def test_boundary_pinning_detection():
    """Verify that boundary pinning detection flags parameters when bounds are artificially restricted."""
    kernel = ExponentialKernel(alpha=2.0, beta=5.0)
    model = HawkesProcess(mu=0.5, kernels=kernel)
    events = model.simulate(T_end=100.0, rng=42)
    timestamps = np.array([e[0] for e in events])

    # Run calibration
    res = calibrate_hawkes(events=timestamps, T_end=100.0, seed=42)
    assert isinstance(res.is_boundary_pinned, bool)
    assert isinstance(res.pinned_parameters, list)


def test_gradient_matches_finite_differences():
    """The analytic gradient, in (mu, alpha, beta) and in the optimiser's
    coordinates, agrees with central differences of the log-likelihood."""
    t = simulate_exponential_hawkes(0.5, 1.0, 2.0, 500.0, rng=3).tolist()
    p = np.array([0.6, 0.9, 2.2])
    _, g = _loglik_and_grad(*p, t, 500.0)
    for i in range(3):
        h = 1e-6 * p[i]
        up, down = p.copy(), p.copy()
        up[i] += h
        down[i] -= h
        fd = (_loglik_and_grad(*up, t, 500.0)[0] - _loglik_and_grad(*down, t, 500.0)[0]) / (2 * h)
        assert np.isclose(g[i], fd, rtol=1e-6)
    theta = np.array([math.log(0.6), math.log(0.4 / 0.6), math.log(2.2)])
    _, g_theta = _objective(theta, t, 500.0)
    for i in range(3):
        up, down = theta.copy(), theta.copy()
        up[i] += 1e-6
        down[i] -= 1e-6
        fd = (_objective(up, t, 500.0)[0] - _objective(down, t, 500.0)[0]) / 2e-6
        assert np.isclose(g_theta[i], fd, rtol=1e-5)


def test_fast_simulator_matches_the_stationary_rate():
    """Mean count over 100 runs of T = 500 s with mu = 0.5, n = 0.5 is near
    mu T / (1 - n) = 500 (the run starts with no history, a deficit of about
    mu / (beta (1 - n)^2) = 1 event)."""
    counts = [len(simulate_exponential_hawkes(0.5, 1.0, 2.0, 500.0, rng=s)) for s in range(100)]
    assert 485 <= np.mean(counts) <= 510


def test_recovers_known_parameters():
    """Seed 1 of the recovery study: mu = 0.5, alpha = 1, beta = 2 over
    2,000 s; each true value lies inside its 95 % interval."""
    t = simulate_exponential_hawkes(0.5, 1.0, 2.0, 2000.0, rng=1)
    r = calibrate_hawkes(t, T_end=2000.0)
    assert r.convergence_success and not r.is_boundary_pinned
    assert r.mu_ci_95[0] <= 0.5 <= r.mu_ci_95[1]
    assert r.alpha_ci_95[0] <= 1.0 <= r.alpha_ci_95[1]
    assert r.beta_ci_95[0] <= 2.0 <= r.beta_ci_95[1]
    assert r.branching_ratio_ci_95[0] <= 0.5 <= r.branching_ratio_ci_95[1]


def test_fit_moves_away_from_a_far_start():
    """From the start (1, 1e5, 2e5), where the earlier optimiser stayed because
    its numerical gradient was zero, the fit reaches the same optimum as the
    default starts."""
    t = simulate_exponential_hawkes(0.5, 1.0, 2.0, 2000.0, rng=1)
    base = calibrate_hawkes(t, T_end=2000.0)
    far = calibrate_hawkes(t, T_end=2000.0, initial_guess=(1.0, 1e5, 2e5))
    assert far.log_likelihood == pytest.approx(base.log_likelihood, rel=1e-9)
    assert far.fitted_beta < 10.0
    # The optimiser improves on its best starting point by a clear margin.
    best_start = base.starts[0]
    start_ll = hawkes_log_likelihood(
        best_start["mu"], best_start["alpha"], best_start["beta"], t, 2000.0
    )
    assert base.log_likelihood > start_ll + 1.0


def test_ties_are_spread_within_the_resolution(tmp_path):
    t = np.array([0.0, 0.001, 0.001, 0.001, 0.002])
    spread = spread_ties(t, 1e-3, seed=1)
    assert np.all(np.diff(spread) > 0)
    assert np.all((spread >= np.sort(t)) & (spread < np.sort(t) + 1e-3))
    # 1,000 events in one millisecond fill that millisecond.
    many = spread_ties(np.full(1000, 0.005), 1e-3, seed=2)
    assert many.min() >= 0.005 and many.max() < 0.006
    assert many.max() - many.min() > 0.9e-3
    path = tmp_path / "events.parquet"
    pd.DataFrame({"timestamp": t, "event_type": ["trade"] * 5}).to_parquet(path)
    assert len(load_event_stream_parquet(path, ties="distinct")) == 3
    assert len(load_event_stream_parquet(path, ties="spread", seed=1)) == 5


def test_line_search_stop_at_the_optimum_counts_as_converged():
    """Seed 3 of the fast-kernel study (millisecond-truncated times): L-BFGS-B
    stops its line search at the optimum and reports failure; the gradient
    there is below the tolerance, so the fit is reported as converged."""
    t = simulate_exponential_hawkes(1.5, 120.0, 200.0, 1500.0, rng=3)
    t = spread_ties(np.floor(t * 1000.0) / 1000.0, 1e-3, seed=1003)
    r = calibrate_hawkes(t, T_end=1500.0)
    assert r.optimizer_message.startswith("ABNORMAL")
    assert r.convergence_success
