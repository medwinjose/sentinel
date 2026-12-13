"""Order-flow Hawkes analysis: windows from the processed files, touch-change classification,
the out-of-sample difference and the baseline ladder, on hand-built inputs."""

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.empirical import order_flow_hawkes as o
from sentinel_analysis.hawkes.multivariate import Fit, build_sample, fit

T0 = o.ORIGIN_US


def _book(rows):
    return pd.DataFrame(
        rows,
        columns=[
            "segment",
            "ts_us",
            "local_ts_us",
            "bid_px",
            "bid_sz",
            "ask_px",
            "ask_sz",
        ],
    )


def _events(rows):
    return pd.DataFrame(
        rows, columns=["ts_us", "local_ts_us", "side", "size", "segment"]
    )


def test_day_windows_follow_segments_and_spread_inside_the_millisecond():
    book = _book(
        [
            (0, T0 + 1_000_000, T0 + 1_006_000, 100, 10, 101, 10),
            (0, T0 + 5_000_000, T0 + 5_007_000, 100, 10, 101, 10),
            (1, T0 + 9_000_000, T0 + 9_010_000, 100, 10, 101, 10),
            (1, T0 + 12_000_000, T0 + 12_004_000, 100, 10, 101, 10),
        ]
    )
    ev = _events(
        [
            (T0 + 2_000_000, T0 + 2_005_000, "buy", 10, 0),
            (T0 + 2_000_000, T0 + 2_005_500, "sell", 10, 0),
            (
                T0 + 6_000_000,
                T0 + 6_005_000,
                "sell",
                10,
                0,
            ),  # after its segment's last row
            (T0 + 10_000_000, T0 + 10_005_000, "sell", 10, 1),
            (
                T0 + 10_500_000,
                T0 + 10_505_000,
                "buy",
                10,
                0,
            ),  # labelled segment 0, inside segment 1's window
        ]
    )
    w = o.day_windows(book, ev, 0)
    assert [(x.start, x.end) for x in w] == [(1.0, 5.001), (9.0, 12.001)]
    assert len(w[0].times) == 2 and sorted(w[0].types.tolist()) == [0, 1]
    assert np.all((w[0].times >= 2.0) & (w[0].times < 2.001))
    assert w[1].types.tolist() == [1] and 10.0 <= w[1].times[0] < 10.001
    r = o.day_windows(book, ev, 0, clock="receive")
    assert r[0].start == pytest.approx(1.006) and np.all(r[0].times >= 2.005)
    # seeded: the same call gives the same times
    assert np.array_equal(o.day_windows(book, ev, 0)[0].times, w[0].times)
    assert not np.array_equal(
        o.day_windows(book, ev, 0, seed=o.SECOND_SEED)[0].times, w[0].times
    )


def test_touch_changes_are_classified_by_the_stated_rule():
    ms = 1000
    book = _book(
        [
            (0, 1000 * ms, 0, 100.0, 50, 101.0, 40),
            (0, 1001 * ms, 0, 100.0, 70, 101.0, 40),  # bid addition (size up)
            (0, 1002 * ms, 0, 100.0, 60, 101.0, 40),  # bid -10, sell 10 same ms: fill
            (
                0,
                1003 * ms,
                0,
                100.0,
                50,
                101.0,
                40,
            ),  # bid -10, sell 5 same ms: ambiguous
            (0, 1100 * ms, 0, 100.0, 30, 101.0, 40),  # bid -20, no sell near: cancel
            (0, 1200 * ms, 0, 100.5, 5, 101.0, 40),  # bid price up: addition
            (
                0,
                1300 * ms,
                0,
                100.0,
                30,
                101.0,
                40,
            ),  # bid price down (-5): sell 10 ms later: ambiguous
            (
                0,
                1360 * ms,
                0,
                100.0,
                25,
                101.0,
                40,
            ),  # bid -5, sell 8 ms earlier: ambiguous
            (0, 1400 * ms, 0, 100.0, 25, 101.0, 30),  # ask -10, no buy near: cancel
            (1, 1500 * ms, 0, 90.0, 1, 95.0, 1),  # new segment: no transition
        ]
    )
    ev = _events(
        [
            (1002 * ms, 0, "sell", 10.0, 0),
            (1003 * ms, 0, "sell", 5.0, 0),
            (1310 * ms, 0, "sell", 3.0, 0),
            (1352 * ms, 0, "sell", 2.0, 0),
        ]
    )
    counts, (ts, ty, _seg) = o.touch_events(book, ev)
    assert counts["bid"] == {
        "additions": 2,
        "decreases": 5,
        "fills": 1,
        "cancels": 1,
        "ambiguous": 3,
    }
    assert counts["ask"] == {
        "additions": 0,
        "decreases": 1,
        "fills": 0,
        "cancels": 1,
        "ambiguous": 0,
    }
    got = sorted(zip((ts // ms).tolist(), ty.tolist()))
    assert got == [
        (1001, 2),
        (1002, 1),
        (1003, 1),
        (1100, 4),
        (1200, 2),
        (1310, 1),
        (1352, 1),
        (1400, 5),
    ]


def test_out_of_sample_difference_is_the_per_event_mean():
    rng = np.random.default_rng(0)
    t = np.sort(rng.uniform(0, 7200, 200))
    s = build_sample(
        [o.Window(0.0, 7200.0, t, np.zeros(200, int))], 1, o.BETAS, 0.0, 1800.0, 0.0
    )

    def fake(pp):
        return Fit(
            "B0",
            "M0",
            np.zeros(1),
            np.zeros((1, 1)),
            np.zeros((1, 1, 5)),
            0.0,
            0.0,
            0,
            True,
            0.0,
            pp,
        )

    a = fake(np.zeros(s.n_pieces))
    b = fake(np.linspace(1.0, 2.0, s.n_pieces))
    r = o.oos_difference(s, a, b, n_boot=200)
    assert r["per_event"] == pytest.approx(
        np.linspace(1.0, 2.0, s.n_pieces).sum() / 200
    )
    assert r["p_two_sided"] == 0.0 and r["ci"][0] > 0
    r2 = o.oos_difference(s, b, a, n_boot=200)
    assert r2["per_event"] == pytest.approx(-r["per_event"]) and r2["ci"][1] < 0


def test_baseline_ladder_is_nested_and_poisson_fit_has_no_endogenous_share():
    wins = o.simulate_days(11, 2)
    s = build_sample(wins, 2, o.BETAS, o.BURN_IN, o.BLOCK, o.MIN_PIECE)
    f0 = fit(s, "B0", "M2")
    f1, starts = o.fit_ladder_b1(s, "M2", f0)
    f2 = fit(s, "B2", "M2")
    assert f0.loglik <= f1.loglik + 1e-6 <= f2.loglik + 2e-6
    assert f1.loglik == pytest.approx(max(starts.values()), abs=1e-3)
    p = fit(s, "B2", "M0")
    assert o._endogenous(s, p) == pytest.approx(0.0, abs=1e-6)
    assert 0.2 < o._endogenous(s, f2) < 0.8


def test_simulated_days_have_two_windows_per_day_and_millisecond_events():
    w = o.simulate_days(3, 1)
    assert [(x.start, x.end) for x in w] == [(0.0, 39600.0), (41400.0, 86400.0)]
    for x in w:
        assert np.all(np.diff(x.times) >= 0) and np.all(
            (x.times >= x.start) & (x.times < x.end)
        )
        ms = np.floor(x.times * 1000).astype(np.int64)
        key = ms * 2 + x.types
        assert len(np.unique(key)) == len(key)  # one event per type per millisecond


def test_true_branching_ratio_matches_the_specification():
    from sentinel_analysis.hawkes.multivariate import branching_ratio

    assert branching_ratio(o.true_masses().sum(axis=2)) == pytest.approx(
        0.5482, abs=1e-4
    )
    assert branching_ratio(o.true_masses(zero=True).sum(axis=2)) == 0.0


def test_json_output_accepts_numpy_values(tmp_path):
    path = tmp_path / "x.json"
    o.write_json(
        path,
        {
            "a": np.int64(3),
            "b": np.float64(0.5),
            "c": np.arange(2),
            "d": np.bool_(True),
        },
    )
    assert (
        path.read_text()
        == '{\n "a": 3,\n "b": 0.5,\n "c": [\n  0,\n  1\n ],\n "d": true\n}\n'
    )


def test_bootstrap_intervals_do_not_depend_on_the_number_of_worker_processes():
    s = o._sample(o.simulate_days(21, 1))
    _, one = o.fit_with_ci(s, "B0", "M2", 6, workers=1)
    _, two = o.fit_with_ci(s, "B0", "M2", 6, workers=2)
    _, three = o.fit_with_ci(s, "B0", "M2", 6, workers=3)
    assert one == two == three


def test_analysis_resumes_from_its_checkpoint(tmp_path, monkeypatch):
    calls = []
    monkeypatch.setattr(
        o,
        "_main_stage",
        lambda *a, **k: calls.append("main") or {"sensitivity": 1, "main_rung": "B2"},
    )
    monkeypatch.setattr(
        o, "_by_day_stage", lambda *a, **k: calls.append("day") or {"d": 2}
    )

    def touch(*a, **k):
        calls.append("touch")
        raise RuntimeError("fails late")

    monkeypatch.setattr(o, "touch_extension", touch)
    ck = tmp_path / "ck.json"
    with pytest.raises(RuntimeError):
        o.analyse(tmp_path, 1, log=lambda *a: None, checkpoint=ck)
    monkeypatch.setattr(
        o, "touch_extension", lambda *a, **k: calls.append("touch") or {"t": 3}
    )
    out = o.analyse(tmp_path, 1, log=lambda *a: None, checkpoint=ck)
    assert calls == ["main", "day", "touch", "touch"]
    assert out == {
        "sensitivity": 1,
        "main_rung": "B2",
        "by_day_M2_B2": {"d": 2},
        "touch_extension": {"t": 3},
    }
