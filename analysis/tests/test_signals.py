"""Signal research: purged folds, corrections, the deflated Sharpe ratio,
the probability of backtest overfitting and the cost model."""

import math

import numpy as np
import pytest

from sentinel_analysis.empirical import signals as sg

S = 1_000_000


def test_purging_removes_overlapping_labels_and_the_embargo():
    start = np.arange(100, dtype=np.int64) * S
    test = np.arange(40, 50)
    others = np.r_[np.arange(0, 40), np.arange(50, 100)]
    kept = sg.purged_train(start, 5 * S, others, test, embargo_us=3 * S)
    # Labels of 35..39 reach the first test start (40); 50..54 start inside
    # the test labels (last end 49 + 5 = 54); 55..57 are embargoed.
    assert 34 in kept and 35 not in kept and 39 not in kept
    assert 54 not in kept and 57 not in kept and 58 in kept
    assert len(kept) == 100 - 10 - 5 - 5 - 3


def test_each_run_of_test_samples_is_purged_on_its_own():
    start = np.arange(100, dtype=np.int64) * S
    test = np.r_[np.arange(10, 15), np.arange(80, 85)]
    others = np.setdiff1d(np.arange(100), test)
    kept = sg.purged_train(start, 2 * S, others, test, embargo_us=0)
    # Samples between the two runs stay, apart from their edges.
    assert 40 in kept and 50 in kept
    assert 9 not in kept and 15 not in kept and 16 not in kept and 17 in kept
    assert 79 not in kept and 86 not in kept and 87 in kept


def test_walk_forward_folds_train_only_on_the_past():
    start = np.arange(60, dtype=np.int64) * S
    groups = np.repeat(np.arange(3), 20)
    folds = sg.kfold(start, groups, 0, 0, walk_forward=True)
    assert len(folds) == 2
    for f in folds:
        assert f.train.max() < f.test.min()


def test_registry_counts_every_trial():
    r = sg.Registry()
    for i in range(5):
        r.add("a", x=i)
    r.add("b")
    assert r.count("a") == 5 and r.count("b") == 1
    assert [t["index"] for t in r.trials] == list(range(6))


def test_holm_and_benjamini_hochberg_by_hand():
    p = np.array([0.001, 0.02, 0.03, 0.2])
    # Holm: 0.001 ≤ 0.0125; 0.02 > 0.05/3 stops.
    assert sg.holm_reject(p).tolist() == [True, False, False, False]
    # BH: largest k with p(k) ≤ k·0.05/4: k = 3 (0.03 ≤ 0.0375).
    assert sg.bh_reject(p).tolist() == [True, True, True, False]
    assert not sg.bh_reject(np.array([0.5, 0.6])).any()
    # Holm, not Bonferroni: 0.01 ≤ 0.05/3, 0.015 ≤ 0.05/2, 0.04 ≤ 0.05.
    assert sg.holm_reject(np.array([0.04, 0.01, 0.015])).all()
    # BH at its boundary: p(2) = 0.025 = 2·0.05/4 is rejected.
    assert sg.bh_reject(np.array([0.5, 0.025, 0.9, 0.001])).tolist() == [False, True, False, True]


def test_deflated_sharpe_reproduces_the_paper():
    r = sg.check_deflated_sharpe()
    assert r["passed"], r
    # One trial: no deflation, the threshold is 0.
    assert sg.expected_max_sharpe(1, 1.0) == 0.0
    # More trials raise the threshold.
    assert sg.expected_max_sharpe(100, 1.0) > sg.expected_max_sharpe(10, 1.0) > 0


def test_sharpe_moments_use_raw_kurtosis():
    x = np.random.default_rng(1).standard_normal(200_000)
    _, skew, kurt = sg.sharpe_moments(x)
    assert abs(skew) < 0.02 and abs(kurt - 3) < 0.05


def test_pbo_separates_noise_from_an_edge():
    rng = np.random.default_rng(2)
    noise = sg.pbo(rng.standard_normal((256, 10)), 8)
    m = rng.standard_normal((256, 10))
    m[:, 3] += 0.5
    edge = sg.pbo(m, 8)
    assert noise["combinations"] == math.comb(8, 4)
    assert 0.2 < noise["pbo"] < 0.8
    assert edge["pbo"] < 0.05


def test_pbo_relative_rank_by_hand():
    # Two strategies, each best in one half and worst in the other: the
    # one chosen in the training half ranks 1 of 2 in the test half,
    # ω = 1/3 and the logit ln(1/2) < 0 in both combinations.
    wiggle = np.array([0.1, -0.1] * 4)
    first = np.r_[1.0 + wiggle, -1.0 + wiggle]
    m = np.column_stack([first, -first])
    r = sg.pbo(m, 2)
    assert r["combinations"] == 2
    assert r["pbo"] == 1.0
    assert r["logit_median"] == pytest.approx(math.log(0.5))


def test_pbo_rejects_odd_splits():
    with pytest.raises(ValueError):
        sg.pbo(np.zeros((10, 3)), 3)


def test_pooled_ic_finds_a_signal_and_not_noise():
    rng = np.random.default_rng(3)
    y = rng.standard_normal(20_000)
    blocks = np.repeat(np.arange(40), 500)
    good = sg.pooled_ic(0.2 * y + rng.standard_normal(20_000), y, blocks, 300)
    bad = sg.pooled_ic(rng.standard_normal(20_000), y, blocks, 300)
    assert good["ic"] > 0.15 and good["p"] < 1e-6
    assert abs(bad["ic"]) < 0.05 and bad["p"] > 0.001
    assert good["blocks"] == 40


def test_out_of_fold_forecasts_use_only_training_rows():
    x = np.ones(20)
    y = np.r_[np.full(10, 1.0), np.full(10, 5.0)]
    folds = [sg.Fold(np.arange(10), np.arange(10, 20)), sg.Fold(np.arange(10, 20), np.arange(10))]
    fc = sg.out_of_fold(x, y, folds)
    assert fc[:10].tolist() == [5.0] * 10 and fc[10:].tolist() == [1.0] * 10


def test_strategy_costs_by_hand():
    s = np.array([0, 1, 2, 3, 10, 11]) * S
    f = np.array([1, 1, -1, -1, 1, 1.0])
    dp = np.array([2, 1, -3, 0, 1, 1.0])
    spread = np.full(6, 2.0)
    bid = np.full(6, 7.0)
    ask = np.full(6, 9.0)
    r = sg.strategy(f, dp, s, 1, spread, bid, ask)
    assert r["gross"].tolist() == [2, 1, 3, 0, 1, 1]
    # Enter 1, hold, flip 2, close 1 (gap), enter 1, close 1 at the end.
    assert r["cost"].tolist() == [1, 0, 2, 1, 1, 1]
    assert r["turnover"] == 1.0
    # Buys at 0 and 4 take the ask, the flip at 2 sells into the bid.
    assert r["capacity_median_lots"] == 9.0


def test_strategy_positions_only_every_h_seconds():
    s = np.arange(10) * S
    r = sg.strategy(np.ones(10), np.ones(10), s, 5, np.zeros(10), np.ones(10), np.ones(10))
    assert r["start_us"].tolist() == [0, 5 * S]


def test_block_sums_by_hand():
    idx = np.array([0, 1, 3])
    start = np.array([0, 1, sg.BLOCK_US, 3 * sg.BLOCK_US + 5, 2 * sg.BLOCK_US])
    out = sg.block_sums(np.array([1.0, 2, 3, 4, 5]), start, idx)
    assert out.tolist() == [3.0, 3.0, 4.0]


def test_purging_check_finds_leakage_and_its_removal():
    r = sg.check_purging(reps=3)
    assert min(r["plain_ic"]) > 0.5
    assert r["false_wins"] == 0
