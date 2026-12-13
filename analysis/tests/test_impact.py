"""Trade impact: sign autocorrelation, response, the propagator regression
and its out-of-sample comparison, on hand-computed cases and simulated data
with a known kernel."""

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.empirical import impact as m


def ev(signs, mids, runs=None, pieces=None, sizes=None):
    n = len(signs)
    return m.Events(
        sign=np.asarray(signs, dtype=np.int8),
        mid=np.asarray(mids, dtype=np.float64),
        size=np.ones(n) if sizes is None else np.asarray(sizes, dtype=np.float64),
        run=np.zeros(n, dtype=np.int64) if runs is None else np.asarray(runs),
        piece=np.zeros(n, dtype=np.int64) if pieces is None else np.asarray(pieces),
    )


def test_events_from_frame_signs_mids_and_runs():
    df = pd.DataFrame(
        {
            "side": ["buy", "sell", "buy", "sell", "buy"],
            "pre_bid_px": [100.0, 100.0, 100.5, 101.0, 101.0],
            "pre_ask_px": [100.5, 101.0, 101.0, 101.5, 101.5],
            "segment": [0, 0, 0, 1, 1],
            "touch_stale": [False, False, False, False, False],
            "size": [1.0, 2.0, 3.0, 4.0, 5.0],
            "local_ts_us": [0, 1, 2, 3, 4],
        }
    )
    e = m.events_from_frame(df)
    assert e.sign.tolist() == [1, -1, 1, -1, 1]
    # Mid in ticks of 0.5 USD.
    assert e.mid.tolist() == [200.5, 201.0, 201.5, 202.5, 202.5]
    assert e.run.tolist() == [1, 1, 1, 2, 2]


def test_a_stale_touch_drops_the_event_and_ends_the_run():
    df = pd.DataFrame(
        {
            "side": ["buy"] * 4,
            "pre_bid_px": [100.0] * 4,
            "pre_ask_px": [100.5] * 4,
            "segment": [0] * 4,
            "touch_stale": [False, True, False, False],
            "size": [1.0] * 4,
            "local_ts_us": [0, 1, 2, 3],
        }
    )
    e = m.events_from_frame(df)
    assert len(e) == 3
    assert e.run.tolist()[0] != e.run.tolist()[1]
    assert e.run.tolist()[1] == e.run.tolist()[2]


def test_lag_pairs_stay_inside_runs():
    e = ev([1, 1, -1, 1, -1], [0, 0, 0, 0, 0], runs=[0, 0, 0, 1, 1])
    assert m.lag_pairs(e, 1).tolist() == [0, 1, 3]
    assert m.lag_pairs(e, 2).tolist() == [0]


def test_autocorrelation_and_response_by_hand():
    signs = [1, 1, -1, -1, 1]
    mids = [0.0, 1.0, 1.0, 0.0, 2.0]
    e = ev(signs, mids)
    c, r = m.corr_response(m.lag_sums(e, lags=[1, 2]))
    mean = 1 / 5
    # Lag 1 products: 1, -1, 1, -1 -> 0; lag 2: -1, -1, -1 -> -1.
    assert c[0] == pytest.approx(0 - mean**2)
    assert c[1] == pytest.approx(-1 - mean**2)
    # Response lag 1: (1)(1) + (0)(1) + (-1)(-1) + (2)(-1) = 0 over 4.
    assert r[0] == pytest.approx(0.0)
    # Lag 2: (1)(1) + (-1)(1) + (1)(-1) = -1 over 3.
    assert r[1] == pytest.approx(-1 / 3)


def test_bootstrap_with_unit_weights_equals_the_sample():
    rng = np.random.default_rng(0)
    n = 4000
    e = ev(
        rng.choice([-1, 1], n),
        np.cumsum(rng.standard_normal(n)),
        pieces=np.arange(n) // 100,
    )
    ls = m.lag_sums(e)
    # One bootstrap unit per 100-event piece, not per event.
    assert len(ls.n) == 40
    c, r = m.corr_response(ls)
    cb, rb = m.corr_response(ls, np.ones((1, len(ls.n))))
    np.testing.assert_allclose(cb[0], c)
    np.testing.assert_allclose(rb[0], r)


def test_power_exponent_recovers_a_power_law():
    lags = np.array(m.LAGS, dtype=float)
    g, used = m.power_exponent(lags, 0.3 * lags**-0.45)
    assert g == pytest.approx(0.45)
    assert used == sum(10 <= x <= 1000 for x in m.LAGS)
    vals = 0.3 * lags**-0.45
    vals[lags == 100] = -0.01
    assert m.power_exponent(lags, vals)[1] == used - 1


def test_binned_signs_by_hand():
    e = ev([1, -1, 1, 1, -1], [0] * 5, runs=[0, 0, 0, 1, 1])
    x = m.binned_signs(e, bins=[(0, 0), (1, 1), (2, 3)])
    # Event 2: own +1, one back -1, two to three back: +1 (only index 0).
    assert x[2].tolist() == [1, -1, 1]
    # Event 4 starts a new run at index 3: one back is index 3 (+1).
    assert x[4].tolist() == [-1, 1, 0]
    assert x[3].tolist() == [1, 0, 0]


def test_kernel_from_binned_increments():
    coef = np.array([1.0, -0.1, -0.05])
    g = m.kernel(coef, bins=[(0, 0), (1, 1), (2, 3)], lags=[1, 2, 3, 4, 5])
    # G(1) = 1; G(2) = 1 - 0.1; G(3) = G(2) - 0.05; G(4) = G(3) - 0.05; then flat.
    np.testing.assert_allclose(g, [1.0, 0.9, 0.85, 0.8, 0.8])


def test_least_squares_recovers_a_known_kernel():
    rng = np.random.default_rng(3)
    e = m.simulate_events(4, 50_000, 1_000, rng, noise=0.2)
    coef = m.solve(m.normal_sums(e))
    g = m.kernel(coef)
    true = m.true_kernel(1000, 0.6, 20.0, 0.25)[np.array(m.LAGS)]
    # Within 2 % at the short lags the bins resolve exactly.
    np.testing.assert_allclose(g[:5], true[:5], rtol=0.02)
    assert g[m.LAGS.index(100)] == pytest.approx(true[m.LAGS.index(100)], rel=0.05)


def test_the_propagator_beats_no_decay_only_where_impact_decays():
    rng = np.random.default_rng(4)
    for beta, should_win in [(0.25, True), (0.0, False)]:
        tr = m.simulate_events(4, 50_000, 1_000, rng, beta=beta)
        te = m.simulate_events(4, 50_000, 1_000, rng, beta=beta)
        coef = m.solve(m.normal_sums(tr))
        g1 = m.fit_no_decay(tr)
        d = m.rsq_difference(m.horizon_sums(te, coef, g1, horizons=[10])[10])
        if should_win:
            assert d > 0.005
        else:
            assert abs(d) < 0.002


def test_no_decay_model_uses_its_own_fit():
    # With persistent signs and a decaying kernel, regressing r on the own
    # sign alone absorbs part of the past signs' effect: it differs from the
    # full model's G(1).
    rng = np.random.default_rng(5)
    e = m.simulate_events(2, 50_000, 1_000, rng)
    coef = m.solve(m.normal_sums(e))
    assert m.fit_no_decay(e) != pytest.approx(coef[0], abs=1e-3)


def test_horizon_sums_by_hand():
    e = ev([1, 1, -1, 1], [0.0, 1.0, 1.5, 1.0])
    coef = np.zeros(len(m.BINS))
    coef[0] = 1.0
    hs = m.horizon_sums(e, coef, g1=0.5, horizons=[1, 2])
    sse_t, sse_n, sst = (a.sum() for a in hs[1])
    y = np.array([1.0, 0.5, -0.5])
    assert sst == pytest.approx((y**2).sum())
    assert sse_t == pytest.approx(((y - np.array([1, 1, -1])) ** 2).sum())
    assert sse_n == pytest.approx(((y - 0.5 * np.array([1, 1, -1])) ** 2).sum())
    sse_t2 = hs[2][0].sum()
    y2 = np.array([1.5, 0.0])
    assert sse_t2 == pytest.approx(((y2 - np.array([2, 0])) ** 2).sum())


def test_size_exponent_of_a_power_law():
    rng = np.random.default_rng(6)
    n = 200_000
    size = np.exp(rng.normal(0, 1.5, n))
    sign = rng.choice([-1, 1], n)
    jump = 0.2 * size**0.4
    mid = np.concatenate([[0.0], np.cumsum(sign * jump)[:-1]])
    e = ev(sign, mid, sizes=size, pieces=np.arange(n) // 1000)
    edges = np.quantile(size, np.linspace(0, 1, 6)[1:-1])
    num, cnt, vol = m.size_response(e, edges)
    delta, r_g, _ = m.size_exponent(num, cnt, vol)
    # The groups' mean size is not the mean of size^0.4: within 0.05.
    assert delta == pytest.approx(0.4, abs=0.05)
    assert np.all(np.diff(r_g) > 0)


def test_predicted_response_without_memory_is_the_kernel():
    # Independent signs: R(l) = G(l) (Bouchaud et al. Eq 14 without volume).
    rng = np.random.default_rng(7)
    n = 300_000
    sign = rng.choice(np.array([-1, 1], dtype=np.int8), n)
    e = ev(sign, np.zeros(n), pieces=np.arange(n) // 1000)
    coef = np.zeros(len(m.BINS))
    coef[0], coef[1], coef[3] = 1.0, -0.2, -0.1
    pred = np.array(m.predicted_response(coef, e))
    g = m.kernel(coef)
    np.testing.assert_allclose(pred, g, atol=0.03)


def test_bootstrap_p_value():
    assert m.bootstrap_p_two_sided(np.array([1.0, 2.0, 3.0])) == 0.0
    assert m.bootstrap_p_two_sided(np.array([-1.0, 1.0])) == 1.0
    assert m.bootstrap_p_two_sided(np.array([-1.0, 1.0, 2.0, 3.0])) == 0.5


def test_simulated_signs_have_long_memory():
    s = m.simulate_signs(500_000, np.random.default_rng(8)).astype(float)
    c = [np.mean(s[:-k] * s[k:]) - s.mean() ** 2 for k in (1, 10, 100)]
    assert c[0] > c[1] > c[2] > 0.005


def test_moments_give_the_same_r2_difference_as_the_direct_sums():
    rng = np.random.default_rng(9)
    tr = m.simulate_events(2, 30_000, 1_000, rng)
    te = m.simulate_events(2, 30_000, 1_000, rng)
    ns = m.normal_sums(tr)
    coef, g1 = m.solve(ns), m.no_decay_from_sums(ns)
    assert g1 == pytest.approx(m.fit_no_decay(tr), rel=1e-12)
    hm = m.horizon_moments(te, horizons=[1, 10])
    hs = m.horizon_sums(te, coef, g1, horizons=[1, 10])
    w = m.resample_weights(len(hm[10].yy), 5, 1)
    for h in (1, 10):
        assert m.rsq_difference_moments(hm[h], coef, g1) == pytest.approx(
            m.rsq_difference(hs[h]), rel=1e-9
        )
        np.testing.assert_allclose(
            m.rsq_difference_moments(hm[h], np.tile(coef, (5, 1)), np.full(5, g1), w),
            m.rsq_difference(hs[h], w),
            rtol=1e-9,
        )


def test_control_trace_counts():
    c = np.array(
        [
            [-1.0, -2.0, -0.5, -3.0, 1.0],
            [0.5, 0.1, 0.9, -0.2, 1.2],
            [0.0, -0.1, 0.1, -0.1, 0.1],
        ]
    )
    t = m.control_trace(c)
    assert t["negative_differences"] == 1
    assert t["test_only_interval"] == {"above_0": 1, "contains_0": 1, "below_0": 1}
    assert t["train_also_resampled_interval"] == {
        "above_0": 0,
        "contains_0": 3,
        "below_0": 0,
    }


def test_decision_uses_holm_and_the_sign():
    # 0.02 is not below 0.05 / 3: Holm rejects nothing.
    assert m.decide([0.02, 0.03, 0.04], [1.0, 1.0, 1.0]) == [(False, False)] * 3
    assert m.decide([0.001, 0.02, 0.5], [1.0, -1.0, 1.0]) == [
        (True, True),
        (True, False),
        (False, False),
    ]
