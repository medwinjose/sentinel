"""Checks of the volatility estimators on hand-computed paths and on
simulated prices with a known integrated variance."""

import math

import numpy as np
import pandas as pd

from sentinel_analysis.empirical.microstructure import US, Touch
from sentinel_analysis.empirical.volatility import (
    RATE_KEYS,
    SIGNATURE_DELTAS,
    autocov,
    bootstrap,
    calendar_rv,
    pieces,
    preaveraged,
    psi_constants,
    realised_kernel,
    recovery,
    recovery_summary,
    rk_bandwidth,
    subsampled_noise,
    th2,
    tsrv,
)


def test_autocovariances_by_hand():
    r = np.array([1.0, -2.0, 3.0])
    assert autocov(r, 0) == 14.0
    assert autocov(r, 1) == -8.0
    assert autocov(r, -1) == -8.0
    assert autocov(r, 2) == 3.0
    assert autocov(r, 3) == 0.0


def test_kernel_weights_and_flat_top_kernel():
    assert th2(0.0) == 1.0
    assert abs(th2(1.0)) < 1e-15
    assert abs(th2(0.5) - math.sin(math.pi / 8) ** 2) < 1e-15
    r = np.array([1.0, -2.0, 3.0])
    # H = 1: γ0 + k(0)(γ1 + γ−1); H = 2 adds k(1/2)(γ2 + γ−2).
    assert realised_kernel(r, 1) == 14.0 - 16.0
    expect = 14.0 - 16.0 + 6.0 * math.sin(math.pi / 8) ** 2
    assert abs(realised_kernel(r, 2) - expect) < 1e-12


def test_tsrv_by_hand():
    y = np.array([0.0, 1.0, 0.0, 2.0, 1.0])
    # all = 7; K = 2: (0 − 0)² + (2 − 1)² + (1 − 0)² = 2, avg 1;
    # n̄ = 3/2, n = 4: (1 − 0.375·7)/(1 − 0.375) = −2.6.
    assert abs(tsrv(y, 2) - (-2.6)) < 1e-12


def test_psi_constants():
    assert psi_constants(4) == (1.0, 0.09375)
    p1, p2 = psi_constants(3)
    assert abs(p1 - 2.0 / 3.0) < 1e-15
    assert abs(p2 - 2.0 / 27.0) < 1e-15
    p1, p2 = psi_constants(400)
    assert abs(p1 - 1.0) < 1e-12 and abs(p2 - 1.0 / 12.0) < 1e-3


def test_preaveraged_matches_the_formula_written_out():
    rng = np.random.default_rng(3)
    r = rng.normal(0.0, 1.0, 37)
    n, theta = len(r), 0.6
    kn = math.ceil(theta * math.sqrt(n))
    th = kn / math.sqrt(n)

    def g(x):
        return min(x, 1.0 - x)

    psi1 = kn * sum((g(j / kn) - g((j - 1) / kn)) ** 2 for j in range(1, kn + 1))
    psi2 = sum(g(j / kn) ** 2 for j in range(1, kn)) / kn
    # r_{i+j} with returns numbered 1 … n; window i = 0 … n − kn + 1.
    v = 0.0
    for i in range(n - kn + 2):
        z = sum(g(j / kn) * r[i + j - 1] for j in range(1, kn) if i + j <= n)
        v += z * z
    rv = float(np.sum(r**2))
    c = psi1 / (2 * th**2 * psi2 * n)
    expect = (n * v / ((n - kn + 2) * math.sqrt(n) * th * psi2) - c * rv) / (1 - c)
    assert abs(preaveraged(r, theta) - expect) < 1e-10


def test_preaveraging_window_is_at_least_three():
    # n = 20, θ = 0.4: ⌈0.4 √20⌉ = 2, where the finite-sample factor is
    # singular; the window is 3 instead (ψ1 = 2/3, ψ2 = 2/27, factor 1/2).
    r = np.array([1.0, -1.0] * 10)
    kn, n = 3, 20
    th = kn / math.sqrt(n)
    zbar = np.convolve(r, np.array([1.0, 1.0]) / 3.0, mode="valid")
    first = n / ((n - kn + 2) * math.sqrt(n) * th * (2 / 27)) * float(zbar @ zbar)
    expect = (first - 0.5 * 20.0) / 0.5
    assert abs(preaveraged(r, 0.4) - expect) < 1e-9


def test_calendar_rv_overlapping_returns():
    grid = np.array([0.0, 1.0, 3.0, 3.0])
    assert calendar_rv(grid, 1) == (5.0, 3)
    assert calendar_rv(grid, 2) == (13.0, 2)
    assert calendar_rv(grid, 4) == (0.0, 0)


def _touch():
    """Two segments: segment 0 from 1 790 s to 2 400 s (crosses the block
    boundary at 1 800 s), segment 1 from 2 405 s to 2 500 s (too short).
    The mid changes by one tick every two seconds."""
    ts, mids, seg = [], [], []
    for s in range(1790, 2401):
        ts.append(s * US)
        mids.append(100.0 + (s // 2))
        seg.append(0)
    for s in range(2405, 2501):
        ts.append(s * US)
        mids.append(5000.0 + s)
        seg.append(1)
    m = np.array(mids)
    return Touch(
        np.array(ts, dtype=np.int64),
        m - 0.5,
        np.ones(len(m)),
        m + 0.5,
        np.ones(len(m)),
        np.array(seg, dtype=np.int64),
    )


def test_pieces_respect_segments_and_blocks():
    ps, kept, dropped = pieces(_touch())
    # 1 790–1 800 s is too short; 1 800–2 400 s is kept; segment 1 is short.
    assert len(ps) == 1
    p = ps[0]
    assert (p.start_us, p.end_us) == (1800 * US, 2400 * US)
    assert kept == 600.0 and dropped == 10.0 + 95.0
    # First observation: the mid at the start; then one per change, all in
    # segment 0 (so below 5 000).
    assert p.y[0] == 100.0 + 900
    assert np.all(np.diff(p.y) == 1.0) and p.y.max() < 5000
    assert len(p.y) == 1 + 300
    # Previous-tick grid: the row at each whole second.
    assert len(p.grid) == 601 and p.grid[1] == 100.0 + 900 and p.grid[2] == 901.0 + 100
    assert p.median_spread == 1.0


def test_bootstrap_pooled_rates_from_block_sums():
    cols = ["seconds", "n", "lag1_sum", "lag1_n", "sq_sum", *RATE_KEYS]
    cols += [f"rv_{d}_sum" for d in SIGNATURE_DELTAS]
    cols += [f"rv_{d}_count" for d in SIGNATURE_DELTAS]
    b = pd.DataFrame(1.0, index=range(3), columns=cols)
    b["seconds"] = [100.0, 200.0, 300.0]
    b["rk"] = [100.0, 800.0, 900.0]
    b["lag1_sum"] = [-1.0, -2.0, -3.0]
    out = bootstrap(b)
    assert abs(out["rk"]["value"] - 1800.0 / 600.0) < 1e-12
    assert out["rk"]["ci"][0] <= out["rk"]["value"] <= out["rk"]["ci"][1]
    assert abs(out["omega2_ac"]["value"] - 2.0) < 1e-12
    assert abs(out["rv_10"]["value"] - 0.1) < 1e-12
    # Identical blocks: the interval collapses to the estimate.
    same = pd.DataFrame(1.0, index=range(4), columns=cols)
    s = bootstrap(same)["rk"]
    assert s["ci"] == [s["value"], s["value"]]


def test_bandwidth_rule_by_hand():
    y = np.array([0.0, 1.0, 3.0, 2.0, 3.0, 4.0, 6.0])
    # n = 6 over 360 s: q = round(6 · 120/360) = 2. Offset 0: 0, 3, 3, 6,
    # RV 18 over 2 non-zero returns; offset 1: 1, 2, 4, RV 5 over 2.
    alpha2 = (18.0 / 4.0 + 5.0 / 4.0) / 2.0
    assert abs(subsampled_noise(y, 2) - alpha2) < 1e-12
    # Every observation (q = 1) would give α² = 12/12 = 1 and other H.
    assert subsampled_noise(y, 1) == 1.0
    for iv, h in ((100.0, 3), (400.0, 2), (10_000.0, 1)):
        want = min(max(1, math.ceil(5.74 * math.sqrt(alpha2 / iv) * math.sqrt(6))), 3)
        assert want == h
        assert rk_bandwidth(y, 360.0, iv) == h


def test_recovery_with_iid_noise():
    # Per-piece SD of the relative error is at most 0.19 (pilot), so over
    # 200 pieces the SE is at most 0.014; the robust estimators must be
    # within 0.06 (about 4 SE) and RV over all observations biased by about
    # +0.20 (SE 0.003).
    df = recovery("B", range(500, 700))
    for k in ("rk", "tsrv", "pa"):
        assert abs(df[k].mean()) < 0.06, k
    assert df["rv_tick"].mean() > 0.15
    assert df["rho1"].mean() < 0
    assert abs(df["omega2_ac"].mean() / df["noise_var"].mean() - 1) < 0.15


def test_recovery_with_stale_quotes():
    # Positively dependent returns: RV at 1 s and TSRV far too low, the
    # realised kernel close (mean −0.021 over 1 600 pieces, SE 0.003).
    df = recovery("C", range(500, 700))
    assert abs(df["rk"].mean()) < 0.06
    assert df["rv_1"].mean() < -0.4
    assert df["tsrv"].mean() < -0.4
    assert df["rho1"].mean() > 0.5
    assert df["omega2_ac"].mean() < 0


def test_recovery_summary_shape():
    out = recovery_summary(pieces_per_case=3, first_seed=7)
    assert set(out["cases"]) == {"A", "B", "C", "D"}
    for row in out["cases"].values():
        for k in ("rk", "tsrv", "pa", "rv_tick", "rv_1"):
            assert set(row[k]) == {"mean_relative_error", "se"}
    assert out["cases"]["A"]["noise_var_mean"] == 0.0
