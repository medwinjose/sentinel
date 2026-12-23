"""Tests of the order-book prediction benchmark."""

import json
from pathlib import Path

import numpy as np
import pandas as pd
import pytest
from scipy import stats

from sentinel_analysis.empirical import microprice as mpm
from sentinel_analysis.empirical import prediction as m
from sentinel_analysis.empirical.microstructure import US, Touch

S = 1_000 * US  # a start time well inside the synthetic day


def _day(n: int = 8000, seed: int = 1, seg_break: int | None = None) -> Touch:
    """A synthetic day: one row every 0.25 s from 0, a row exactly at S."""
    rng = np.random.default_rng(seed)
    ts = np.arange(n, dtype=np.int64) * (US // 4)
    bp = 1000.0 + np.cumsum(rng.choice([-1.0, 0.0, 0.0, 1.0], size=n))
    spread = rng.choice([1.0, 1.0, 2.0, 3.0], size=n)
    ap = bp + spread
    bq = rng.integers(0, 50, size=n).astype(float)
    aq = rng.integers(0, 50, size=n).astype(float)
    seg = np.zeros(n, dtype=np.int64)
    if seg_break is not None:
        seg[seg_break:] = 1
    return Touch(ts, bp, bq, ap, aq, seg)


def _fitted(t: Touch) -> m.Fitted:
    return m.fit_micro([t])


def _row_at(table: pd.DataFrame, s: int) -> pd.Series:
    return table.loc[table["start_us"] == s].iloc[0]


def test_start_times_need_the_lookback_and_the_horizon_inside_a_segment():
    t = _day(n=2000, seg_break=1000)  # segment 0: 0 … 249.75 s; 1: 250 … 499.75 s
    s = m.start_times(t, 10, lookback_s=60)
    assert s.min() == 61 * US  # first row 0 strictly before s − 60
    assert 239 * US in s and 240 * US not in s  # last row 249.75 ≥ s + 10
    assert 310 * US not in s and 311 * US in s  # segment 1 starts at 250 s
    assert s.max() == 489 * US


def test_features_use_only_rows_received_before_the_start():
    t = _day()
    fitted = _fitted(t)
    base = m.feature_table(t, m.row_state(t, fitted), fitted, 10)
    i = np.searchsorted(t.ts, S)
    assert t.ts[i] == S  # a row exactly at s, which must not be used
    later = Touch(
        t.ts,
        np.where(t.ts >= S, t.bp + 7, t.bp),
        np.where(t.ts >= S, t.bq + 11, t.bq),
        np.where(t.ts >= S, t.ap + 9, t.ap),
        np.where(t.ts >= S, t.aq + 13, t.aq),
        t.seg,
    )
    after = m.feature_table(later, m.row_state(later, fitted), fitted, 10)
    a, b = _row_at(base, S), _row_at(after, S)
    for f in m.FEATURES:
        assert a[f] == b[f], f
    assert a["dp"] != b["dp"]


def test_target_is_the_mid_change_from_before_s_to_before_s_plus_h():
    t = _day()
    fitted = _fitted(t)
    for h in (1, 10, 60):
        row = _row_at(m.feature_table(t, m.row_state(t, fitted), fitted, h), S)
        i0 = np.searchsorted(t.ts, S) - 1
        i1 = np.searchsorted(t.ts, S + h * US) - 1
        assert row["dp"] == pytest.approx(t.mid[i1] - t.mid[i0])


def test_hand_computed_features():
    t = _day()
    fitted = _fitted(t)
    row = _row_at(m.feature_table(t, m.row_state(t, fitted), fitted, 1), S)
    i0 = np.searchsorted(t.ts, S) - 1
    assert row["imbalance"] == pytest.approx(
        t.bq[i0] / (t.bq[i0] + t.aq[i0]) if t.bq[i0] + t.aq[i0] > 0 else 0.5
    )
    assert row["spread_ticks"] == t.ap[i0] - t.bp[i0]
    assert row["log_bid_size"] == pytest.approx(np.log1p(t.bq[i0]))
    # Order-flow imbalance over [s − 10 s, s): rows strictly inside.
    e = mpm.ofi_increments(t)
    j = np.searchsorted(t.ts, S - 10 * US) - 1
    assert row["ofi_10s"] == pytest.approx(e[j + 1 : i0 + 1].sum())
    j60 = np.searchsorted(t.ts, S - 60 * US) - 1
    d = np.diff(t.mid)
    assert row["mid_var_60s"] == pytest.approx((d[j60:i0] ** 2).sum())
    k = i0
    while t.mid[k] == t.mid[k - 1]:
        k -= 1
    assert row["last_mid_change"] == t.mid[k] - t.mid[k - 1]
    assert row["log_time_since_change"] == pytest.approx(np.log1p((S - t.ts[k]) / US))


def test_last_change_does_not_reach_into_an_earlier_segment():
    t = _day(n=2000, seg_break=1000)
    bp = t.bp.copy()
    bp[1000:] = bp[1000]  # no change at all in segment 1
    t = Touch(t.ts, bp, t.bq, bp + 1, t.aq, t.seg)
    fitted = _fitted(t)
    tab = m.feature_table(t, m.row_state(t, fitted), fitted, 1)
    row = _row_at(tab, 400 * US)
    assert row["last_mid_change"] == 0.0
    start = t.ts[1000]
    assert row["log_time_since_change"] == pytest.approx(
        np.log1p((400 * US - start) / US)
    )


def test_all_moves_micro_price_equals_the_original_without_large_moves():
    rng = np.random.default_rng(5)
    n_imb, n_spread = 4, 2
    x = rng.integers(0, n_imb * n_spread, 5000)
    x_next = rng.integers(-1, n_imb * n_spread, 5000)
    dm = rng.choice([-1.0, -0.5, 0.0, 0.0, 0.0, 0.5, 1.0], 5000)
    a = mpm.estimate(x, x_next, dm, n_imb, n_spread)
    b = m.estimate_all_moves(x, x_next, dm, n_imb, n_spread)
    np.testing.assert_allclose(a.g_star, b.g_star, atol=1e-12)


def test_all_moves_micro_price_keeps_large_moves():
    # One state; it stays with probability 1/2 and otherwise moves +3 ticks
    # out of the space (no mirror: two buckets, state 0 mirrors to 1).
    n_imb, n_spread = 2, 1
    x = np.array([0, 0, 0, 0])
    x_next = np.array([0, 0, -1, -1])
    dm = np.array([0.0, 0.0, 3.0, 3.0])
    b = m.estimate_all_moves(x, x_next, dm, n_imb, n_spread)
    # Symmetrised: state 0 has 4 rows (2 stay at 0, 2 move +3), state 1 the
    # mirror. G1 = (1 − Q)^−1 m with Q = 1/2, m = 3·2/4 = 1.5 → 3.
    assert b.g1[0] == pytest.approx(3.0)
    assert b.g1[1] == pytest.approx(-3.0)


def test_ridge_without_penalty_is_least_squares():
    rng = np.random.default_rng(2)
    x = rng.normal(size=(500, 3)) * [1.0, 5.0, 0.2]
    y = 1.0 + x @ [0.3, -0.1, 2.0] + rng.normal(size=500)
    fit = m.ridge_fit(x, y, 0.0)
    coef, *_ = np.linalg.lstsq(np.column_stack([np.ones(500), x]), y, rcond=None)
    np.testing.assert_allclose(fit.raw_coef(), coef[1:], rtol=1e-9)
    np.testing.assert_allclose(
        fit.predict(x), np.column_stack([np.ones(500), x]) @ coef
    )


def test_ridge_penalty_shrinks_the_coefficients():
    rng = np.random.default_rng(3)
    x = rng.normal(size=(500, 3))
    y = x @ [1.0, -1.0, 0.5] + rng.normal(size=500)
    norms = [np.abs(m.ridge_fit(x, y, lam).coef).sum() for lam in (0.0, 1.0, 100.0)]
    assert norms[0] > norms[1] > norms[2]


def test_prediction_of_a_row_does_not_depend_on_other_rows():
    rng = np.random.default_rng(4)
    x = rng.normal(size=(300, 4))
    model = m.ridge_fit(x, x @ [1.0, 2.0, 0.0, -1.0] + rng.normal(size=300), 0.1)
    batch = rng.normal(size=(50, 4)) * 5 + 3
    alone = np.array([model.predict(batch[i : i + 1])[0] for i in range(50)])
    np.testing.assert_allclose(model.predict(batch), alone)


def test_logistic_recovers_its_coefficients():
    rng = np.random.default_rng(6)
    x = rng.normal(size=(40_000, 2)) * [1.0, 2.0]
    up = rng.random(40_000) < m._sigmoid(0.2 + x @ [1.0, -0.5])
    fit = m.logistic_fit(x, up, 0.0)
    np.testing.assert_allclose(fit.raw_coef(), [1.0, -0.5], atol=0.05)


def test_weighted_auc_matches_the_mann_whitney_statistic_with_ties():
    rng = np.random.default_rng(7)
    score = rng.integers(0, 5, 400).astype(float)
    up = rng.random(400) < 0.3 + 0.1 * score
    prep = m.auc_prepare(score, up.astype(float))
    u = stats.mannwhitneyu(score[up], score[~up]).statistic
    assert m.weighted_auc(prep, np.ones(400)) == pytest.approx(
        u / (up.sum() * (~up).sum())
    )
    # Integer weights equal repeating the rows.
    w = rng.integers(0, 3, 400).astype(float)
    rep = np.repeat(np.arange(400), w.astype(int))
    prep_rep = m.auc_prepare(score[rep], up[rep].astype(float))
    assert m.weighted_auc(prep, w) == pytest.approx(
        m.weighted_auc(prep_rep, np.ones(len(rep)))
    )


def test_score_test_skill_and_block_resampling():
    rng = np.random.default_rng(8)
    blocks = np.repeat(rng.normal(size=20), 100)  # 20 constant 30-minute blocks
    start = np.arange(2000) * 18 * US  # 100 rows per 1 800 s block
    y = blocks + 0.01 * rng.normal(size=2000)
    pred = blocks + np.repeat(0.5 * rng.normal(size=20), 100)  # errors by block
    res, _, _ = m.score_test(y, {"half": pred}, start, n_boot=400)
    assert res["mse"]["half"] == pytest.approx(((y - pred) ** 2).mean())
    assert res["skill"]["half"] == pytest.approx(
        1 - ((y - pred) ** 2).mean() / (y * y).mean()
    )
    # Treating rows as independent (1-second blocks) gives a far narrower
    # interval: the resampling must be by block.
    per_row, _, _ = m.score_test(y, {"half": pred}, start, n_boot=400, block_s=1)
    width = np.diff(res["skill_ci"]["half"])[0]
    width_rows = np.diff(per_row["skill_ci"]["half"])[0]
    assert width > 3 * width_rows


def test_decide_applies_holm_over_all_comparisons():
    hz = {}
    pvals = iter([0.04, 0.001, 0.2, 0.3, 0.5, 0.009])
    for h in ("1", "10", "60"):
        hz[h] = {
            "mse_difference_ridge_minus_micro": {"mean": -1.0, "p_value": next(pvals)},
            "auc_difference_logistic_minus_micro": {
                "mean": 1.0,
                "p_value": next(pvals),
            },
        }
    hz["60"]["auc_difference_logistic_minus_micro"]["mean"] = -1.0
    m.decide(hz)
    # 0.04 is below 0.05 but not below 0.05/4 at its rank: not rejected.
    assert not hz["1"]["mse_difference_ridge_minus_micro"]["holm_reject"]
    assert hz["1"]["auc_difference_logistic_minus_micro"]["favours_model"]
    # Rejected, but the difference is against the model.
    assert hz["60"]["auc_difference_logistic_minus_micro"]["holm_reject"]
    assert not hz["60"]["auc_difference_logistic_minus_micro"]["favours_model"]


def _frame(rng, n, offset, signal=0.0):
    x = rng.normal(size=(n, len(m.FEATURES)))
    df = pd.DataFrame(x, columns=list(m.FEATURES))
    df["dp"] = signal * x[:, 3] + rng.normal(size=n)
    df["start_us"] = (np.arange(n) * 10 + offset) * US
    df["outside"] = False
    return df


def test_choices_and_fits_do_not_see_the_test_rows():
    rng = np.random.default_rng(9)
    fit, val = _frame(rng, 3000, 0, 0.3), _frame(rng, 2000, 40_000, 0.3)
    test = _frame(rng, 2000, 80_000, 0.3)
    a = m.benchmark(fit, val, test, 1, n_boot=50)
    other = test.copy()
    other["dp"] = rng.normal(size=len(other)) * 10
    other[list(m.FEATURES)] = rng.normal(size=(len(other), len(m.FEATURES))) * 4
    b = m.benchmark(fit, val, other, 1, n_boot=50)
    for k in (
        "ridge_lambda",
        "logistic_lambda",
        "ridge_coef_standardised",
        "logistic_coef_standardised",
        "ridge_intercept",
        "ofi_slope",
    ):
        assert a[k] == b[k], k


def test_result_file_holds_no_fitted_model():
    kept = {"n_test": 5, "auc": {"ridge": 0.6}}
    full = {"fit_days": 4, "horizons": {"1": kept | {k: [1.0] for k in m.FITTED_MODEL}}}
    assert m.without_models(full) == {"fit_days": 4, "horizons": {"1": kept}}
    published = Path(__file__).parents[2] / "docs" / "evidence" / "prediction.json"
    for r in json.loads(published.read_text(encoding="utf-8"))["horizons"].values():
        assert not set(r) & set(m.FITTED_MODEL)


def test_benchmark_finds_a_real_signal_and_the_micro_price_column():
    rng = np.random.default_rng(10)
    fit, val = _frame(rng, 4000, 0, 0.5), _frame(rng, 2000, 50_000, 0.5)
    test = _frame(rng, 4000, 80_000, 0.5)
    r = m.benchmark(fit, val, test, 1, n_boot=200)
    assert r["skill_ci"]["ridge"][0] > 0
    assert r["skill"]["micro_price"] == pytest.approx(
        1 - ((test["dp"] - test["micro_adj"]) ** 2).mean() / (test["dp"] ** 2).mean()
    )
    assert r["auc"]["logistic"] > 0.55
