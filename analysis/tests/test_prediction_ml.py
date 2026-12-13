"""Tests of the gradient-boosted trees and the network in the prediction
benchmark.

They need the optional extra ``ml`` (scikit-learn). Without it they are
skipped, unless SENTINEL_REQUIRE_ML=1 is set (as in CI), when a missing
library fails the run.
"""

import importlib.util
import os

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.empirical import prediction as lin
from sentinel_analysis.empirical.microstructure import US

if importlib.util.find_spec("sklearn") is None:
    if os.environ.get("SENTINEL_REQUIRE_ML") == "1":
        raise RuntimeError("SENTINEL_REQUIRE_ML=1 but scikit-learn is not installed")
    pytest.skip("scikit-learn not installed", allow_module_level=True)

from sentinel_analysis.empirical import prediction_ml as m


@pytest.fixture
def small_grids(monkeypatch):
    """Two settings per family keep the tests fast; the choice logic is the
    same as with the full grids."""
    monkeypatch.setattr(m, "TREE_GRID", m.TREE_GRID[:2])
    monkeypatch.setattr(m, "NET_GRID", m.NET_GRID[:2])


def _frame(rng, n, offset, signal=None):
    x = rng.normal(size=(n, len(lin.FEATURES)))
    df = pd.DataFrame(x, columns=list(lin.FEATURES))
    y = rng.normal(size=n)
    if signal is not None:
        y = y + signal(x)
    df["dp"] = np.round(y)  # some rows without a change
    df["start_us"] = (np.arange(n) * 10 + offset) * US
    df["outside"] = False
    return df


def _sets(seed, signal=None):
    rng = np.random.default_rng(seed)
    return (
        _frame(rng, 3000, 0, signal),
        _frame(rng, 2000, 40_000, signal),
        _frame(rng, 2000, 80_000, signal),
    )


def test_choices_and_fits_do_not_see_the_test_rows(small_grids):
    fit, val, test = _sets(1, lambda x: 0.8 * x[:, 3])
    a = m.benchmark(fit, val, test, n_boot=50)
    rng = np.random.default_rng(2)
    other = test.copy()
    other["dp"] = np.round(rng.normal(size=len(other)) * 10)
    other[list(lin.FEATURES)] = rng.normal(size=(len(other), len(lin.FEATURES))) * 4
    b = m.benchmark(fit, val, other, n_boot=50)
    assert a["chosen"] == b["chosen"]
    assert a["validation_curves"] == b["validation_curves"]
    assert a["mse"] != b["mse"]


def test_trees_and_network_find_a_nonlinear_signal_the_ridge_misses(small_grids):
    fit, val, test = _sets(3, lambda x: 2.0 * np.sin(2.0 * x[:, 0]) + x[:, 1] * x[:, 2])
    r = m.benchmark(fit, val, test, n_boot=100)
    assert r["skill"]["tree"] > r["skill"]["ridge"] + 0.2
    # 5 000 rows give the network 250 Adam steps in 50 epochs: it learns part
    # of the signal only.
    assert r["skill"]["network"] > r["skill"]["ridge"] + 0.02
    assert r["auc"]["tree_classifier"] > r["auc"]["logistic"]
    assert r["auc"]["network_classifier"] > 0.6


def test_network_regression_predicts_on_the_target_scale():
    rng = np.random.default_rng(4)
    x = rng.normal(size=(4000, 3))
    y = 100.0 + 50.0 * x[:, 0]
    net = m.net_fit("reg", {"hidden": 16, "alpha": 1e-4}, x, y)
    assert net.y_mean == pytest.approx(100.0, abs=3.0)
    assert net.y_sd == pytest.approx(50.0, abs=3.0)
    inner = net.model.predict((x - net.mean) / net.sd)
    assert np.allclose(net.predict(x), net.y_mean + net.y_sd * inner)
    p = net.predict(x)
    assert abs(p.mean() - 100.0) < 5.0
    assert np.corrcoef(p, y)[0, 1] > 0.95


def test_network_prediction_of_a_row_does_not_depend_on_other_rows():
    rng = np.random.default_rng(5)
    x = rng.normal(size=(3000, 4)) * [1.0, 3.0, 0.5, 2.0] + [0.0, 5.0, -2.0, 1.0]
    y = x[:, 0] - 0.5 * x[:, 1]
    for kind, target in (("reg", y), ("clf", y > 0)):
        net = m.net_fit(kind, {"hidden": 16, "alpha": 1e-4}, x, target)
        shifted = x[:5] + 10.0  # rows far from the fitting rows' scale
        alone = net.predict(shifted[:1])
        together = net.predict(shifted)[:1]
        assert np.allclose(alone, together, rtol=1e-12, atol=1e-12)


def test_classifiers_are_fitted_on_rows_with_a_change_only(small_grids, monkeypatch):
    fit, val, test = _sets(6, lambda x: 0.8 * x[:, 3])
    seen = []
    real = m.model_fit

    def spy(family, kind, setting, X, y):
        seen.append((kind, len(X)))
        return real(family, kind, setting, X, y)

    monkeypatch.setattr(m, "model_fit", spy)
    m.benchmark(fit, val, test, n_boot=20)
    moved_fit = int((fit["dp"] != 0).sum())
    moved_both = moved_fit + int((val["dp"] != 0).sum())
    clf = {n for k, n in seen if k == "clf"}
    reg = {n for k, n in seen if k == "reg"}
    assert clf == {moved_fit, moved_both}
    assert reg == {len(fit), len(fit) + len(val)}
    assert moved_fit < len(fit)  # the frame has rows without a change


def test_decide_applies_holm_over_the_twelve_nonlinear_comparisons():
    keys = (
        "mse_difference_tree_minus_micro",
        "auc_difference_tree_minus_micro",
        "mse_difference_network_minus_micro",
        "auc_difference_network_minus_micro",
    )
    # 0.004 is below 0.05/12 (rejected first) but not below 0.05/18, so a
    # family that also counted the six linear comparisons would not reject it;
    # 0.03 is below 0.05 but not below 0.05/11 (Holm, not uncorrected tests).
    pvals = iter([0.004, 0.03] + [0.5] * 10)
    hz = {
        h: {
            "tests": {
                k: {"mean": -1.0 if "mse" in k else 1.0, "p_value": next(pvals)}
                for k in keys
            }
        }
        for h in ("1", "10", "60")
    }
    m.decide(hz)
    t1 = hz["1"]["tests"]
    assert t1["mse_difference_tree_minus_micro"]["holm_reject"]
    assert t1["mse_difference_tree_minus_micro"]["favours_model"]
    assert not t1["auc_difference_tree_minus_micro"]["holm_reject"]
    hz["1"]["tests"]["mse_difference_tree_minus_micro"]["mean"] = 1.0
    m.decide(hz)
    assert not hz["1"]["tests"]["mse_difference_tree_minus_micro"]["favours_model"]
