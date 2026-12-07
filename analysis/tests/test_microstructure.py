"""Tests of the microstructure estimators on hand-made and synthetic data with
known answers (criteria D1 and S1–S4, written before the real-data run)."""

import math

import numpy as np
import pandas as pd

from sentinel_analysis.empirical import microstructure as ms

US = ms.US


def _touch():
    # ts (s), seg, bid px (ticks), bid size, ask px, ask size
    rows = [
        (0.9, 0, 10, 5, 11, 7),
        (1.2, 0, 10, 8, 11, 7),  # bid size up 3: e = +3
        (1.5, 0, 11, 2, 12, 4),  # bid and ask up: e = +2 + 7
        (2.5, 0, 10, 6, 11, 3),  # bid and ask down: e = -2 - 3
        (5.0, 1, 20, 4, 21, 2),  # new segment: e = 0
        (7.5, 1, 20, 1, 21, 1),  # bid size -3, ask size -1: e = -3 + 1
        (9.2, 1, 21, 1, 22, 1),  # bid and ask up: e = +1 + 1
    ]
    df = pd.DataFrame(rows, columns=["t", "segment", "bp", "bid_sz", "ap", "ask_sz"])
    df["local_ts_us"] = (df["t"] * US).round().astype(np.int64)
    df["bid_px"] = df["bp"] * ms.TICK
    df["ask_px"] = df["ap"] * ms.TICK
    return ms.Touch.from_frame(df)


def test_d1_ofi_increments_follow_the_formula():
    e = ms.ofi_increments(_touch())
    assert e.tolist() == [0.0, 3.0, 9.0, -5.0, 0.0, -2.0, 2.0]


def test_d1_valid_intervals_stay_inside_a_segment():
    t = _touch()
    assert (ms.valid_starts(t, 1) // US).tolist() == [1, 6, 7, 8]
    assert (ms.valid_starts(t, 10) // US).tolist() == []
    tab = ms.interval_table(t, 1)
    assert tab["ofi"].tolist() == [12.0, 0.0, -2.0, 0.0]
    assert tab["dp"].tolist() == [1.0, 0.0, 0.0, 0.0]
    assert tab["depth"].tolist()[0] == 6.0
    assert math.isclose(tab["imbalance"].tolist()[0], (5 - 7) / 12)


def test_d1_next_mid_direction():
    t = _touch()
    starts = np.array([1, 6, 7, 8], dtype=np.int64) * US
    got = ms.next_mid_direction(t, starts, 60)
    # From 1 s the next mid change (row 2) is up; from 6, 7, 8 s the change at
    # 9.2 s is up; with a 1 s horizon none of 6, 7, 8 s reaches it.
    assert got.tolist() == [1.0, 1.0, 1.0, 1.0]
    short = ms.next_mid_direction(t, starts, 1)
    assert short[0] == 1.0 and np.isnan(short[1:]).all()


def test_s1_ofi_regression_recovers_the_slope():
    rng = np.random.default_rng(1)

    def draw(n):
        x = rng.laplace(0, 50_000, n)
        y = 0.5 + 2e-5 * x + rng.normal(0, 1, n)
        return x, y

    x, y = draw(20_000)
    labels = np.arange(20_000) // 100
    a, b = ms.ols_fit(x, y)
    lo, hi = ms.ols_slope_ci(x, y, labels)
    assert lo <= 2e-5 <= hi
    var_signal = (2e-5) ** 2 * 2 * 50_000**2
    true_r2 = var_signal / (var_signal + 1)
    x2, y2 = draw(20_000)
    assert abs(ms.r2(y2, a + b * x2, y.mean()) - true_r2) < 0.02


def test_s2_logistic_recovers_the_slope():
    rng = np.random.default_rng(2)

    def draw(n):
        x = rng.uniform(-1, 1, n)
        y = (rng.random(n) < 1 / (1 + np.exp(-(0.1 + 1.5 * x)))).astype(float)
        return x, y

    x, y = draw(20_000)
    theta, se = ms.logistic_fit(x, y)
    assert abs(theta[1] - 1.5) < 3 * se[1]
    x2, y2 = draw(20_000)
    assert ms.weighted_auc(x2, y2) > 0.5


def test_weighted_auc_matches_hand_computed_values():
    score = np.array([0.1, 0.2, 0.2, 0.9])
    y = np.array([0.0, 1.0, 0.0, 1.0])
    # Pairs (pos, neg): (0.2, 0.1) 1, (0.2, 0.2) 0.5, (0.9, 0.1) 1, (0.9, 0.2) 1.
    assert ms.weighted_auc(score, y) == 3.5 / 4
    # Doubling a negative's weight counts its pairs twice.
    w = np.array([2.0, 1.0, 1.0, 1.0])
    assert ms.weighted_auc(score, y, w) == (2 + 0.5 + 2 + 1) / 6


def test_s3_geometric_reach():
    rng = np.random.default_rng(3)
    k = rng.geometric(0.6, 20_000) - 1
    p = ms.geometric_fit(k)
    assert abs(p - 0.6) < 0.01
    assert ms.geometric_chi2(k, p)["p_value"] > 0.01


def test_s4_dispersion_test_size_and_power():
    rng = np.random.default_rng(4)
    poisson = [
        ms.dispersion_test(rng.poisson(30, 200).astype(float))["p_value"] < 0.05
        for _ in range(1000)
    ]
    assert 0.03 <= np.mean(poisson) <= 0.07
    mixed = [
        ms.dispersion_test(rng.poisson(rng.gamma(5, 6, 200)).astype(float))["p_value"]
        < 0.05
        for _ in range(1000)
    ]
    assert np.mean(mixed) > 0.9


def test_holm():
    assert ms.holm([0.01, 0.04, 0.03]) == [True, False, False]
    assert ms.holm([0.01, 0.02, 0.03]) == [True, True, True]


def test_reach_ticks():
    ev = pd.DataFrame(
        {
            "side": ["buy", "sell", "buy", "buy"],
            "last_price": [100.5, 99.0, 100.0, 101.0],
            "pre_bid_px": [100.0, 100.0, 100.0, 100.0],
            "pre_ask_px": [100.5, 100.5, 100.5, 101.0],
            "touch_stale": [False, False, False, False],
        }
    )
    got = ms.reach_ticks(ev)
    # The last event has a two-tick spread and is dropped.
    assert got["k"].tolist() == [0, 2, -1]


def test_d1_a_row_at_a_boundary_belongs_to_the_interval_it_starts():
    df = pd.DataFrame(
        {
            "local_ts_us": np.array([0.5, 1.0, 2.0, 3.5]) * US,
            "segment": [0, 0, 0, 0],
            "bid_px": [10.0, 10.5, 11.0, 11.0],
            "bid_sz": [1, 1, 1, 1],
            "ask_px": [10.5, 11.0, 11.5, 11.5],
            "ask_sz": [1, 1, 1, 1],
        }
    )
    df["local_ts_us"] = df["local_ts_us"].astype(np.int64)
    tab = ms.interval_table(ms.Touch.from_frame(df), 1)
    # [1, 2): state at 1 s is the 0.5 s row; the 1.0 s row moves the mid one
    # tick inside it. [2, 3): the 2.0 s row moves it again.
    assert (tab["start_us"] // US).tolist() == [1, 2]
    assert tab["dp"].tolist() == [1.0, 1.0]


def test_d1_next_move_is_not_taken_from_another_segment():
    t = _touch()
    got = ms.next_mid_direction(t, np.array([2_600_000], dtype=np.int64), 60)
    # After 2.5 s segment 0 has no further mid change; the change at 9.2 s
    # is in segment 1.
    assert np.isnan(got[0])


def test_s1_bootstrap_slope_with_a_shifted_regressor():
    rng = np.random.default_rng(5)
    x = 1_000.0 + rng.laplace(0, 10, 20_000)
    y = 3.0 - 0.2 * x + rng.normal(0, 1, 20_000)
    lo, hi = ms.ols_slope_ci(x, y, np.arange(20_000) // 100)
    assert lo <= -0.2 <= hi and hi - lo < 0.01


def test_block_sums_accept_any_value_column_name():
    s = ms._block_sums(np.array([0, 0, 1]), {"b": np.array([1.0, 2.0, 3.0])})
    assert s["b"].tolist() == [3.0, 3.0]
