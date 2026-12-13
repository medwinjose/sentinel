"""Multivariate Hawkes estimator: states, likelihood, gradient, windows, bins, bootstrap
weights and the branching ratio against independent hand or brute-force computations."""

import math

import numpy as np
import pytest

from sentinel_analysis.hawkes.kernels import Kernel
from sentinel_analysis.hawkes.model import HawkesProcess
from sentinel_analysis.hawkes.multivariate import (
    Baseline,
    Window,
    block_weights,
    branching_ratio,
    build_sample,
    fit,
    kernel_mask,
    loglik_and_grad,
    loglik_given_kernel,
    rescaled_residuals,
    simulate,
    to_millisecond_events,
    window_states,
)

BETAS = np.array([2.0, 0.5, 0.05])


class SumExp(Kernel):
    def __init__(self, masses, betas):
        self.a = np.asarray(masses, dtype=float)
        self.b = np.asarray(betas, dtype=float)

    def eval(self, dt):
        dt = max(0.0, float(dt))
        return float(np.sum(self.a * self.b * np.exp(-self.b * dt)))

    def integrate(self, dt):
        dt = max(0.0, float(dt))
        return float(np.sum(self.a * (1.0 - np.exp(-self.b * dt))))


def _events(rng, n, d, t0, t1):
    t = np.sort(rng.uniform(t0, t1, n))
    return t, rng.integers(0, d, n)


def test_states_match_brute_force():
    rng = np.random.default_rng(1)
    t, y = _events(rng, 300, 3, 0.0, 200.0)
    probes = np.sort(np.r_[rng.uniform(0, 210, 20), t[[5, 50]]])  # two probes on events
    ev, pr = window_states(t, y, 3, BETAS, probes)
    K = len(BETAS)
    for idx in (0, 1, 77, 299):
        for j in range(3):
            for k in range(K):
                m = (t < t[idx]) & (y == j)
                want = np.sum(np.exp(-BETAS[k] * (t[idx] - t[m])))
                assert ev[idx, j * K + k] == pytest.approx(want, rel=1e-9, abs=1e-12)
    for q, p in enumerate(probes):
        for j in range(3):
            for k in range(K):
                m = (t < p) & (
                    y == j
                )  # strictly before: an event at the probe is excluded
                want = np.sum(np.exp(-BETAS[k] * (p - t[m])))
                assert pr[q, j * K + k] == pytest.approx(want, rel=1e-9, abs=1e-12)


def _params(d, K, rng):
    A = rng.uniform(0.0, 0.15, size=(d, d, K))
    return A


def test_loglik_matches_reference_class():
    rng = np.random.default_rng(2)
    d, K = 2, len(BETAS)
    t, y = _events(rng, 400, d, 0.0, 3000.0)
    A = _params(d, K, rng)
    mu = np.array([0.05, 0.08])
    s = build_sample(
        [Window(0.0, 3000.0, t, y)], d, BETAS, burn_in=0.0, block=1800.0, min_piece=0.0
    )
    assert s.n_bins == 1 and s.n_pieces == 2
    base = Baseline(s, "B2")
    mask = kernel_mask(d, K, "M2")
    x = np.concatenate([mu, A.reshape(d, d * K)[mask]])
    ll, _, per_piece = loglik_and_grad(s, base, mask, x)
    ref = HawkesProcess(
        mu, [[SumExp(A[i, j], BETAS) for j in range(d)] for i in range(d)]
    )
    want = ref.log_likelihood([(float(a), int(b)) for a, b in zip(t, y)], T_end=3000.0)
    assert ll == pytest.approx(want, rel=1e-8)
    assert per_piece.sum() == pytest.approx(ll, rel=1e-12)


def _brute_ll(windows, d, A, mu_fn, burn_in, block, min_piece):
    total = 0.0
    for w in windows:
        t, y = np.asarray(w.times), np.asarray(w.types)
        s0 = w.start + burn_in
        b = math.floor(s0 / block)
        while b * block < w.end:
            s, e = max(b * block, s0), min((b + 1) * block, w.end)
            b += 1
            if e <= s or e - s < min_piece:
                continue
            for n in np.flatnonzero((t >= s) & (t < e)):
                i = y[n]
                lam = mu_fn(i, t[n])
                for m in np.flatnonzero(t < t[n]):
                    lam += np.sum(A[i, y[m]] * BETAS * np.exp(-BETAS * (t[n] - t[m])))
                total += math.log(lam)
            for i in range(d):
                total -= mu_fn(i, s) * (e - s)
                for m in np.flatnonzero(t < e):
                    lo = max(0.0, s - t[m])
                    total -= np.sum(
                        A[i, y[m]] * (np.exp(-BETAS * lo) - np.exp(-BETAS * (e - t[m])))
                    )
    return total


def test_loglik_with_windows_burn_in_and_hour_bins_matches_brute_force():
    rng = np.random.default_rng(3)
    d, K = 2, len(BETAS)
    # two windows; the second spans an hour boundary and a day boundary
    t1, y1 = _events(rng, 150, d, 100.0, 1900.0)
    t2, y2 = _events(rng, 200, d, 84000.0, 88000.0)
    wins = [Window(100.0, 1900.0, t1, y1), Window(84000.0, 88000.0, t2, y2)]
    A = _params(d, K, rng)
    s = build_sample(wins, d, BETAS, burn_in=300.0, block=900.0, min_piece=120.0)
    assert list(zip(s.bin_day, s.bin_hour)) == [(0, 0), (0, 23), (1, 0)]
    rates = {(0, 0): [0.03, 0.04], (0, 23): [0.05, 0.02], (1, 0): [0.06, 0.07]}
    x_mu = np.array([[rates[k][i] for k in sorted(rates)] for i in range(d)]).ravel()

    def mu_fn(i, tt):
        return rates[(math.floor(tt / 86400), math.floor((tt % 86400) / 3600))][i]

    base = Baseline(s, "B2")
    mask = kernel_mask(d, K, "M2")
    ll, _, _ = loglik_and_grad(
        s, base, mask, np.concatenate([x_mu, A.reshape(d, -1)[mask]])
    )
    want = _brute_ll(wins, d, A, mu_fn, 300.0, 900.0, 120.0)
    assert ll == pytest.approx(want, rel=1e-9)
    # burn-in and dropped short pieces are accounted for
    assert s.burn_in_events == int(np.sum(t1 < 400.0) + np.sum(t2 < 84300.0))
    assert s.dropped_seconds == pytest.approx(100.0)  # [1800, 1900) is 100 s < 120 s


def test_history_does_not_cross_windows():
    t = np.array([10.0, 20.0])
    y = np.array([0, 0])
    a = build_sample(
        [Window(0.0, 15.0, t[:1], y[:1]), Window(15.0, 30.0, t[1:], y[1:])],
        1,
        BETAS,
        0.0,
        900.0,
        0.0,
    )
    assert np.all(a.R[1] == 0.0)  # the second event sees no history
    b = build_sample([Window(0.0, 30.0, t, y)], 1, BETAS, 0.0, 900.0, 0.0)
    assert np.all(b.R[1] > 0.0)


@pytest.mark.parametrize(
    "rung,model", [("B0", "M2"), ("B1", "M2"), ("B2", "M1"), ("B2", "M0")]
)
def test_gradient_matches_finite_differences(rung, model):
    rng = np.random.default_rng(4)
    d, K = 2, len(BETAS)
    t, y = _events(rng, 500, d, 0.0, 3 * 86400.0)
    s = build_sample([Window(0.0, 3 * 86400.0, t, y)], d, BETAS, 300.0, 1800.0, 60.0)
    base = Baseline(s, rung)
    mask = kernel_mask(d, K, model)
    x = np.concatenate(
        [rng.uniform(0.001, 0.01, base.size), rng.uniform(0.01, 0.2, int(mask.sum()))]
    )
    w = rng.integers(0, 3, s.n_pieces).astype(float)
    _, g, _ = loglik_and_grad(s, base, mask, x, w)
    for q in rng.choice(len(x), size=min(12, len(x)), replace=False):
        h = 1e-6 * max(abs(x[q]), 1e-3)
        xp, xm = x.copy(), x.copy()
        xp[q] += h
        xm[q] -= h
        num = (
            loglik_and_grad(s, base, mask, xp, w)[0]
            - loglik_and_grad(s, base, mask, xm, w)[0]
        ) / (2 * h)
        assert g[q] == pytest.approx(num, rel=1e-5, abs=1e-6)


def test_branching_ratio_by_hand():
    assert branching_ratio(np.array([[0.4, 0.1], [0.2, 0.3]])) == pytest.approx(0.5)
    assert branching_ratio(np.array([[0.44, 0.13], [0.09, 0.44]])) == pytest.approx(
        0.44 + math.sqrt(0.13 * 0.09)
    )


def test_block_weights_weight_every_piece_of_a_block_alike():
    t = np.array([10.0, 2000.0, 4000.0])
    s = build_sample(
        [Window(0.0, 5400.0, t, np.zeros(3, int))], 1, BETAS, 0.0, 900.0, 0.0
    )
    assert s.n_pieces == 6
    s.piece_block[:] = [0, 0, 1, 1, 2, 2]
    w = block_weights(s, 50, seed=1)
    assert np.all(w[:, 0] == w[:, 1]) and np.all(w[:, 2] == w[:, 3])
    assert np.all(w[:, ::2].sum(axis=1) == 3)


def test_millisecond_events_merge_same_type_ties_only():
    rng = np.random.default_rng(0)
    t = np.array([1.0001, 1.0004, 1.0006, 1.0021])
    y = np.array([0, 0, 1, 0])
    tt, yy = to_millisecond_events(t, y, rng)
    assert sorted(yy.tolist()) == [0, 0, 1]
    assert np.all((tt >= 1.0) & (tt < 1.003)) and np.all(np.diff(tt) >= 0)


def _sim(seed, A, mu, T):
    rng = np.random.default_rng(seed)
    t, y = simulate(lambda h: mu, A, BETAS, 0.0, T, rng)
    return Window(0.0, T, t, y)


def test_simulation_and_fit_recover_the_branching_ratio():
    A = np.zeros((2, 2, 3))
    A[0, 0] = [0.15, 0.15, 0.1]
    A[1, 1] = [0.15, 0.15, 0.1]
    A[0, 1] = [0.05, 0.05, 0.0]
    A[1, 0] = [0.0, 0.05, 0.05]
    w = _sim(7, A, np.array([0.3, 0.3]), 40000.0)
    s = build_sample([w], 2, BETAS, 300.0, 1800.0, 60.0)
    f = fit(s, "B0", "M2")
    assert f.converged
    assert f.rho == pytest.approx(branching_ratio(A.sum(axis=2)), abs=0.04)
    assert f.N[0, 1] == pytest.approx(0.1, abs=0.04)
    # the profile likelihood at the fitted kernel reproduces the fit
    g = loglik_given_kernel(s, "B0", "M2", f.A)
    assert g.loglik == pytest.approx(f.loglik, abs=1e-3 * s.n_events / 1000)
    # residuals at the true parameters are Exp(1)
    f.A[...] = A
    f.mu[...] = 0.3
    r = rescaled_residuals([w], s, f, 300.0)
    allr = np.concatenate(r)
    assert allr.mean() == pytest.approx(1.0, abs=0.03)


def test_no_spurious_excitation_without_it():
    w = _sim(8, np.zeros((2, 2, 3)), np.array([0.4, 0.3]), 30000.0)
    f = fit(build_sample([w], 2, BETAS, 300.0, 1800.0, 60.0), "B0", "M2")
    assert f.converged and f.rho < 0.03
