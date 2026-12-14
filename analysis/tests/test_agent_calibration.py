"""Estimators of the estimated configuration, on hand-made and simulated inputs."""

from __future__ import annotations

import json
from pathlib import Path

import numpy as np
import pytest

from sentinel_analysis.empirical import agent_calibration as c

REPO = Path(__file__).resolve().parents[2]


def test_parse_depth_reads_counts_lists_and_histograms():
    text = "samples=4\nbid_depth=1,2.5\nincrease_sizes=10:3,20:1\nimbalance_regression=1,0.5,0.25,1,0.5\n"
    s = c.parse_depth(text)
    assert s["samples"] == 4.0
    assert s["bid_depth"].tolist() == [1.0, 2.5]
    assert s["increase_sizes"] == {10: 3, 20: 1}
    assert s["imbalance_regression"].tolist() == [1.0, 0.5, 0.25, 1.0, 0.5]


def test_power_law_mle_recovers_the_exponent():
    p = c.power_law_probabilities(0.6)
    assert c.power_law_mle(1e6 * p) == pytest.approx(0.6, abs=1e-6)
    rng = np.random.default_rng(1)
    counts = rng.multinomial(200_000, c.power_law_probabilities(1.3))
    assert c.power_law_mle(counts) == pytest.approx(1.3, abs=0.03)


def test_quantile_table_is_the_inverse_cdf_in_lots():
    # Sizes in USD; 10 USD per lot: 1, 2, 2, 3 lots.
    assert c.quantile_table({10: 1, 20: 2, 30: 1}, points=5) == [1, 1, 2, 2, 3]
    # Rounded up to whole lots, at least one.
    assert c.quantile_table({5: 1, 25: 1}, points=3) == [1, 1, 3]


def test_table_draw_is_a_step_below_the_last_point():
    t = [1, 3, 10]
    assert c.table_draw(t, 0.0) == 1
    assert c.table_draw(t, 0.49) == 1
    assert c.table_draw(t, 0.5) == 3
    assert c.table_draw(t, 1.0 - 1e-12) == 3


def test_mean_lifetime_is_resting_over_cancelled_per_second():
    stats = {"samples": 10, "bid_depth": np.array([20.0, 10.0]), "ask_depth": np.array([20.0, 0.0]),
             "decreased_within": 12.0, "traded": 2.0}
    # 10 samples of 0.1 s = 1 s; resting 5 per sample; cancelled 10 per second.
    assert c.mean_lifetime(stats) == pytest.approx(0.5)


def test_imbalance_reaction_recovers_theta():
    rng = np.random.default_rng(7)
    x = rng.uniform(-1, 1, 400_000)
    y = (rng.random(len(x)) < 0.5 + 0.6 * x / 2).astype(float)
    assert c.imbalance_reaction(c.slope_sums(x, y)) == pytest.approx(0.6, abs=0.01)


def test_lagged_pairs_stay_inside_a_segment_and_skip_gaps():
    us = c.SAMPLE_US
    s = np.zeros(6, dtype=c.SERIES_DTYPE)
    s["ts"] = [0, us, 2 * us, 4 * us, 5 * us, 6 * us]
    s["segment"] = [0, 0, 0, 0, 1, 1]
    s["mid"] = [10, 11, 13, 20, 30, 34]
    s["imbalance"] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]
    x, y = c.lagged_pairs(s, horizon_s=0.1)
    # Pairs (0, 1), (1, 2), (5 us, 6 us); 2 → 3 is a gap, 4 → 5 a segment change.
    assert x.tolist() == [0.1, 0.2, 0.5]
    assert y.tolist() == [1.0, 2.0, 4.0]


def test_pass_rules_widen_with_the_train_test_shift():
    assert c.ratio_pass(1.9, 1.0, 1.0)["pass"]
    assert not c.ratio_pass(2.1, 1.0, 1.0)["pass"]
    # Train / test = 3: limit 2 |ln 3| = 2.2; a ratio of 5 passes.
    assert c.ratio_pass(5.0, 3.0, 1.0)["pass"]
    assert c.difference_pass(0.39, 0.3, 0.3)["pass"]
    assert not c.difference_pass(0.41, 0.3, 0.3)["pass"]
    assert c.difference_pass(0.65, 0.5, 0.3)["pass"]  # limit 0.4


def test_rust_constants_match_the_committed_parameters():
    params = REPO / "docs/evidence/agent-calibration.json"
    rust = REPO / "engine/crates/agents/src/estimated.rs"
    if not params.exists() or not rust.exists():
        pytest.skip("estimated parameters not generated")
    p = json.loads(params.read_text(encoding="utf-8"))
    assert rust.read_text(encoding="utf-8") == c.rust_constants(p)
