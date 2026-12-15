import math

import numpy as np
import pytest
from scipy import stats
from sentinel_analysis.empirical import volatility_forecast as vf


def _day(seed: int) -> vf.Day:
    rng = np.random.default_rng(seed)
    d = vf.Day.empty()
    for b in range(vf.BLOCKS):
        d.put(b, np.cumsum(rng.standard_normal(1801) * (1 + b % 5)))
    return d


def test_measures_by_hand():
    m = vf.measures(np.array([0.0, 2.0, 1.0, 1.0, -3.0]), step=1)
    assert m["rv"] == pytest.approx((4 + 1 + 0 + 16) / 4)
    assert m["up"] == pytest.approx(1.0)
    assert m["down"] == pytest.approx(17 / 4)
    assert m["bv"] == pytest.approx(math.pi / 2 * (2 * 1 + 0 + 0) / 3)


def test_rates_do_not_depend_on_the_return_interval_for_a_random_walk():
    g = np.cumsum(np.random.default_rng(1).standard_normal(200_001) * 3)
    assert vf.measures(g, 1)["rv"] == pytest.approx(9, rel=0.02)
    assert vf.measures(g, 60)["rv"] == pytest.approx(9, rel=0.06)


def test_window_mean_needs_half_of_the_window():
    x = np.array([1.0, np.nan, 3.0, np.nan, np.nan, np.nan])
    assert vf.window_mean(x, 4, 4) == 2.0
    assert math.isnan(vf.window_mean(x, 6, 4))


def test_later_data_do_not_change_a_forecast():
    train, d = [_day(i) for i in range(3)], _day(9)
    fits = vf.fit_all(train)
    b = 20
    before = [vf.forecast(fits, d, b, m) for m in vf.MODELS]
    for k in range(b, vf.BLOCKS):
        d.put(k, np.arange(1801) * 7.0)
    assert [vf.forecast(fits, d, b, m) for m in vf.MODELS] == before
    d.put(b - 1, np.arange(1801) * 7.0)
    after = [vf.forecast(fits, d, b, m) for m in vf.MODELS]
    assert all(x != y for x, y, m in zip(before, after, vf.MODELS, strict=True) if m != "mean")


def test_a_block_without_history_is_not_forecast():
    d = _day(1)
    assert vf.targets(d) == list(range(8, 48))
    d.rv[10] = np.nan
    assert 10 not in vf.targets(d) and 11 not in vf.targets(d)
    d.rv[20:25] = np.nan
    assert 26 not in vf.targets(d) and 29 in vf.targets(d)


def test_garch_forecast_by_iteration():
    g = {"omega": 2.0, "alpha": 0.1, "beta": 0.8}
    d = vf.Day.empty()
    d.returns[0] = np.array([3.0, -1.0])
    v = 20.0
    for r in (3.0, -1.0):
        v = 2.0 + 0.1 * r * r + 0.8 * v
    total = 0.0
    for _ in range(30):
        total += v
        v = 2.0 + 0.9 * v
    assert vf.garch_forecast(g, d, 1) == pytest.approx(total / 1800)


def test_losses_by_hand():
    rv, h = np.array([4.0, 2.0]), np.array([2.0, 2.0])
    assert vf.qlike(rv, h) == pytest.approx([2 - math.log(2) - 1, 0.0])
    assert vf.squared(rv, h) == pytest.approx([4.0, 0.0])


def test_day_test_by_hand():
    d = np.array([1.0, 3.0, 0.0, 2.0, 4.0, 8.0])
    r = vf.day_test(d, np.array([0, 0, 1, 1, 2, 2]))
    m = np.array([2.0, 1.0, 6.0])
    assert r["mean"] == pytest.approx(3.0)
    assert r["t"] == pytest.approx(3.0 / (m.std(ddof=1) / math.sqrt(3)))
    assert r["days_lower"] == 0
    assert r["p"] == pytest.approx(2 * stats.t.sf(r["t"], 2))
    half = stats.t.ppf(0.975, 2) * m.std(ddof=1) / math.sqrt(3)
    assert r["ci"] == pytest.approx([3.0 - half, 3.0 + half])


def test_dm_variance_by_hand_and_not_across_days():
    d = np.array([1.0, 4.0, 1.0, 6.0])
    e = d - 3.0
    one = vf.dm_test(d, np.zeros(4), lags=1)
    s = e @ e + 2 * 0.5 * (e[1] * e[0] + e[2] * e[1] + e[3] * e[2])
    assert one["t"] == pytest.approx(3.0 / (math.sqrt(s) / 4))
    two = vf.dm_test(d, np.array([0, 0, 1, 1]), lags=1)
    s = e @ e + 2 * 0.5 * (e[1] * e[0] + e[3] * e[2])
    assert two["t"] == pytest.approx(3.0 / (math.sqrt(s) / 4))


def test_holm():
    assert vf.holm([0.01, 0.04, 0.03]) == [True, False, False]
    assert vf.holm([0.01, 0.02, 0.04]) == [True, True, True]


def test_resamples_stay_inside_their_day():
    day = np.repeat([0, 1], [10, 7])
    idx = vf.block_resamples(day, np.random.default_rng(0), 50, 4)
    assert idx.shape == (50, 17)
    assert (day[idx] == day).all()
    assert (np.diff(idx[:, :4], axis=1) == 1).all()


def test_confidence_set_drops_a_clearly_worse_model():
    rng = np.random.default_rng(3)
    day = np.repeat(np.arange(6), 40)
    losses = rng.standard_normal((240, 3)) + np.array([0.0, 0.0, 1.5])
    p = vf.confidence_set(losses, day, n=500)
    assert p[2] < 0.01 and p[:2].max() == 1.0


def test_small_recovery_has_every_part():
    r = vf.recovery(har_sets=10, test_sets=50, mcs_sets=5, garch_sets=2)
    assert {"har", "measures", "equal_losses", "confidence_set", "garch", "pass"} == set(r)
    assert r["measures"]["pass"]


def test_confidence_set_p_values_never_fall_along_the_elimination():
    # The noisy third model leaves first with a large p-value; the second is
    # then clearly worse than the first, but keeps the larger p-value.
    rng = np.random.default_rng(5)
    day = np.repeat(np.arange(6), 40)
    base = rng.standard_normal(240)
    noisy = rng.standard_normal(240) * 5
    noisy += 0.4 - noisy.mean()
    second = base + 0.1 + 0.01 * rng.standard_normal(240)
    p = vf.confidence_set(np.column_stack([base, second, noisy]), day, n=500)
    assert p[0] == 1.0
    assert p[1] == p[2] > 0.05


def test_extra_regressors_by_hand():
    d = _day(4)
    b = 12
    har = vf.design(d, b, "har")
    assert har == pytest.approx(
        [1.0, math.log(d.rv[11]), math.log(d.rv[8:12].mean()), math.log(d.rv[4:12].mean())]
    )
    d.rv[11], d.bv[11] = 6.0, 2.0
    assert vf.design(d, b, "har_jump")[-1] == pytest.approx(math.log(3.0))
    d.bv[11] = 9.0
    assert vf.design(d, b, "har_jump")[-1] == 0.0
    # Block 12 of 48 is 06:00, a quarter of the day.
    assert vf.design(d, b, "har_daily")[4:] == pytest.approx([0.0, 1.0, -1.0, 0.0], abs=1e-12)


def test_har_forecast_is_the_mean_of_the_lognormal():
    d = _day(6)
    fits = {"har": {"coef": np.array([0.5, 0.2, 0.0, 0.0]), "s2": 0.6}}
    expected = math.exp(0.5 + 0.2 * math.log(d.rv[9]) + 0.3)
    assert vf.forecast(fits, d, 10, "har") == pytest.approx(expected)
