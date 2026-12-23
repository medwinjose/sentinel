"""Tests of the measure of how well depth foretells the price, on numbers with a known answer."""

from __future__ import annotations

import json
import os
from pathlib import Path

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis import informative_depth as m
from sentinel_analysis.depth_trust import find_binary
from sentinel_analysis.empirical.agent_calibration import SERIES_DTYPE

EVIDENCE = Path(__file__).parents[2] / "docs/evidence"


def test_auc_and_slope_agree_with_counting_and_least_squares():
    rng = np.random.default_rng(1)
    x = rng.integers(-3, 4, 300) / 3.0
    move = np.where(rng.random(300) < 0.5 + 0.3 * x, 1, -1)
    move[::10] = 0
    change = 2.0 * x + rng.normal(0, 1, 300)
    change[:7] = np.nan
    r = m.quality(x, move, change, np.arange(300) // 10, draws=200)
    up, down = x[move == 1], x[move == -1]
    pairs = np.sign(up[:, None] - down[None, :])
    assert r["auc"] == pytest.approx(((pairs + 1) / 2).mean())
    assert r["slope"] == pytest.approx(np.polyfit(x[7:], change[7:], 1)[0])
    assert (r["samples"], r["groups"]) == (270, 30)
    assert r["dropped"] == pytest.approx(0.1)
    for v in ("auc", "slope"):
        low, high = r[f"{v}_interval"]
        assert low < r[v] < high


def test_the_interval_resamples_groups_not_rows():
    # Ten groups, each repeated 100 times: as uncertain as ten rows, not a thousand.
    rng = np.random.default_rng(2)
    x, up = rng.normal(size=10), np.array([1, -1] * 5)
    few = m.quality(x, up, x, np.arange(10), draws=400)
    many = m.quality(np.repeat(x, 100), np.repeat(up, 100), np.repeat(x, 100),
                     np.repeat(np.arange(10), 100), draws=400)
    assert many["auc_interval"] == pytest.approx(few["auc_interval"])


def test_missing_imbalances_are_left_out():
    x = np.array([0.5, np.nan, -0.5, 0.2])
    x, move = np.tile(x, 10), np.tile([1, -1, -1, 1], 10)
    r = m.quality(x, move, np.zeros(40), np.arange(40), draws=20)
    assert (r["samples"], r["auc"]) == (30, 1.0)


def test_next_moves_by_hand():
    s = 1_000_000
    ts = np.array([0, 1, 2, 3, 80, 81, 82]) * s
    segment = np.array([0, 0, 0, 0, 0, 1, 1])
    mid = np.array([10.0, 10.0, 11.0, 10.5, 12.0, 13.0, 13.0])
    # The fourth waits 77 s; the fifth would have to look into another segment.
    assert m.next_moves(ts, segment, mid).tolist() == [1, 1, -1, 0, 0, 0, 0]


def test_data_seconds_takes_whole_seconds_and_changes_inside_a_segment():
    n = 120
    a = np.zeros(n, dtype=SERIES_DTYPE)
    a["ts"] = np.arange(n) * 100_000
    a["segment"] = (np.arange(n) >= 80).astype(int)
    a["mid"] = np.arange(n) // 10
    a["imbalance"] = np.arange(n)
    d = m.data_seconds(a, 3)
    assert d["near"].tolist() == list(range(0, 120, 10))
    assert d["change"].iloc[:3].tolist() == [5.0, 5.0, 5.0]
    assert d["change"].iloc[3:].isna().all(), "5 s ahead lies in the next segment or past the end"
    assert d["next_move"].tolist() == [1] * 7 + [0] + [1] * 3 + [0]
    assert set(d["group"]) == {3_000}


def test_the_rate_is_where_the_line_first_reaches_the_target():
    assert m.rate_for((0, 1, 2, 3), [0.5, 0.6, 0.7, 0.6], 0.65) == 1.5
    assert m.rate_for((0, 1, 2), [0.5, 0.6, 0.7], 0.6) == 1.0
    assert m.rate_for((0, 1), [0.5, 0.6], 0.65) is None


@pytest.mark.parametrize("gain, noise, passed", [(12, 1, True), (8, 1, False), (12, 200, False),
                                                 (-12, 1, False)])
def test_the_gate_needs_a_tenth_and_an_interval_below_zero(gain, noise, passed):
    rng = np.random.default_rng(4)
    level = 100 + rng.normal(0, 30, 200)
    level += 100 - level.mean()
    e = rng.normal(0, noise, 200)
    read = level - gain + e - e.mean()
    rows = [pd.DataFrame({"seed": np.arange(200), "arm": arm, "adverse_selection": x, "pnl": -x})
            for arm, x in (("unweighted", read), ("ignore", level))]
    r = m.judge_gate(pd.concat(rows).sample(frac=1, random_state=1))
    assert r["passed"] is passed
    assert r["needed"] == pytest.approx(-10)
    assert r["adverse_selection"]["difference"] == pytest.approx(-gain)
    assert r["pnl"]["difference"] == pytest.approx(gain)


def test_the_published_market_is_the_one_the_rules_gave():
    r = json.loads((EVIDENCE / "informative-depth.json").read_text(encoding="utf-8"))
    match = r["match"]
    assert m.rate_for(m.GRID, [g["touch"]["auc"] for g in match["grid"]], m.ANCHOR) == m.RATE
    assert match["rate"] == match["check"]["rate"] == r["gate"]["rate"] == m.RATE
    low, high = m.ANCHOR_INTERVAL
    assert match["check"]["matched"] and low <= match["check"]["touch"]["auc"] <= high
    assert r["gate"]["passed"]
    anchor = json.loads((EVIDENCE / "microstructure.json").read_text(encoding="utf-8"))
    d = anchor["imbalance_next_move"]
    assert round(d["test_auc"], 3) == m.ANCHOR
    assert [round(x, 3) for x in d["test_auc_ci_200_resamples"]] == list(m.ANCHOR_INTERVAL)


def binary() -> Path:
    try:
        return find_binary()
    except FileNotFoundError as e:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip(str(e))


def test_informed_quotes_make_the_imbalance_foretell_the_price():
    b = binary()
    plain = m.measure(m.signal([], 40, 30, binary=b), draws=20)
    told = m.measure(m.signal(["--informed-quotes", str(m.RATE)], 40, 30, binary=b), draws=20)
    for name in m.MEASURES:
        assert told[name]["auc"] > plain[name]["auc"] + 0.05


def test_the_change_ahead_is_the_mid_five_seconds_later():
    s = m.signal([], 40, 2, binary=binary())
    one = s[s.seed == 41].set_index("second")
    assert one.index.tolist() == list(range(1, len(one) + 1))
    assert one.loc[3, "change"] == one.loc[8, "mid"] - one.loc[3, "mid"]
    assert one["change"].iloc[-5:].isna().all()
