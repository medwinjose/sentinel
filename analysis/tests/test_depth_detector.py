"""The detector's counts and rates on tables small enough to count by hand."""

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis import depth_detector as dd


def brute(weight, spoof):
    """AUC over pairs, and average precision over thresholds, counted one by one."""
    pos, neg = weight[spoof], weight[~spoof]
    wins = sum((p < n) + 0.5 * (p == n) for p in pos for n in neg)
    ap = before = 0.0
    for t in np.unique(weight):
        hit = weight <= t
        recall = (hit & spoof).sum() / spoof.sum()
        ap += (recall - before) * (hit & spoof).sum() / hit.sum()
        before = recall
    return wins / (len(pos) * len(neg)), ap


def test_areas_equal_counting():
    rng = np.random.default_rng(1)
    for n in (2, 3, 8, 40, 40):
        weight = rng.integers(0, 6, n) / 5  # many ties
        spoof = rng.random(n) < 0.4
        spoof[:2] = True, False
        times = rng.integers(0, 3, (4, n))
        times[:, :2] += 1
        right, wrong, _ = dd.counts_by_weight(weight, spoof)
        assert (right[0, -1], wrong[0, -1]) == (spoof.sum(), (~spoof).sum())
        roc, ap = dd.areas(right, wrong)
        assert (roc[0], ap[0]) == pytest.approx(brute(weight, spoof))
        roc, ap = dd.areas(*dd.counts_by_weight(weight, spoof, times)[:2])
        for i, t in enumerate(times):
            assert (roc[i], ap[i]) == pytest.approx(brute(weight.repeat(t), spoof.repeat(t)))


def test_drawn_areas_equal_those_of_repeated_orders():
    rng = np.random.default_rng(2)
    for _ in range(20):
        seat = rng.integers(0, 4, 60)
        weight, spoof = rng.integers(0, 9, 60) / 8, rng.random(60) < 0.4
        boot = np.vstack([dd.draw_seeds(4, 6, seed=3), [[1, 1, 1, 1]]])
        roc, ap = dd.drawn_areas(weight, spoof, seat, boot)
        want = dd.areas(*dd.counts_by_weight(weight, spoof, boot[:, seat])[:2])
        np.testing.assert_allclose(roc, want[0], atol=1e-12)
        np.testing.assert_allclose(ap, want[1], atol=1e-12)


def test_the_threshold_lets_at_most_the_allowed_share_through():
    w = np.array([0.5, 0.1, 0.9, 0.2, 0.2, 0.8, 0.7, 0.6, 0.4, 0.3])
    assert dd.threshold(w, 0.0) == 0.1
    assert dd.threshold(w, 0.1) == 0.2  # one of ten lies below 0.2, three below 0.3
    assert dd.threshold(w, 0.29) == 0.2
    assert dd.threshold(w, 0.3) == 0.3
    assert dd.threshold(np.ones(10), 0.05) == 1.0


def orders() -> pd.DataFrame:
    rows = [
        # seed, spoofer, owner, placed, first seen, quantity_sum, weight
        (1, 1, 1, 0, 0, 10.0, 1.0),
        (1, 1, 1, 0, 0, 30.0, 0.1),
        (1, 1, 2, 0, 0, 60.0, 0.6),
        (1, 1, 3, 1_000_000, 1_000_000, 100.0, 0.5),
        (1, 1, 3, 1_000_000, 1_000_000, 100.0, 0.4),
        (1, 1, 3, 5_000_000, 5_500_000, 100.0, 0.1),
        (1, 1, 3, 5_000_000, 5_250_000, 100.0, 0.2),
        (2, 1, 1, 0, 0, 100.0, 0.2),
        (2, 1, 2, 0, 0, 100.0, 0.9),
        (2, 1, 3, 2_000_000, 2_000_000, 50.0, 0.8),
        (1, 0, 1, 0, 0, 40.0, 0.9),
        (2, 0, 1, 0, 0, 40.0, 0.2),
        (2, 0, 1, 0, 0, 40.0, 0.7),
    ]
    d = pd.DataFrame(rows, columns=["seed", "spoofer", "owner", "placed_us", "first_us",
                                    "quantity_sum", "w"])
    for s in dd.SCORES:
        d[f"first_{s}"] = d[f"mean_{s}"] = d["w"]
    return d


def test_rates_by_hand():
    boot = np.array([[1, 1], [2, 0], [0, 2]])
    r = dd.at_threshold(orders(), "first_anonymous", 0.3, boot)
    value = {k: v["value"] for k, v in r.items() if isinstance(v, dict) and "value" in v}
    assert value == pytest.approx({
        "true_positive_rate": 2 / 5,
        "false_positive_rate": 2 / 5,
        "false_positive_rate_noise": 2 / 3,
        "false_positive_rate_informed": 0.0,
        "false_positive_rate_no_spoofer": 1 / 3,
        "precision": 2 / 4,
        "honest_quantity_flagged": 130 / 300,
    })
    # Seed 1 alone flags 2 of 4 layer orders, seed 2 alone 0 of 1.
    lo, hi = np.percentile([2 / 5, 2 / 4, 0.0], [2.5, 97.5])
    assert r["true_positive_rate"]["ci"] == pytest.approx([lo, hi])
    # The first one flagged is the order seen first, of the second layer.
    assert r["delay"] == {"seconds_median": 4.25, "seconds_max": 4.25, "layer_median": 2.0,
                          "runs_never": 1}


def test_an_order_at_the_threshold_is_not_flagged():
    r = dd.at_threshold(orders(), "first_owner", 0.2, np.array([[1, 1]]))
    assert r["true_positive_rate"]["value"] == pytest.approx(1 / 5)


def test_judge_uses_spoofer_runs_and_the_given_thresholds():
    t = {f"{w}_{s}": 0.3 for w in dd.WHEN for s in dd.SCORES}
    t["mean_owner"] = 0.05
    r = dd.judge(orders(), t, draws=200)
    assert (r["orders"], r["layer_orders"]) == (10, 5)
    d = orders()[lambda d: d.spoofer == 1]
    auc, ap = brute(d.w.to_numpy(), (d.owner == dd.SPOOFER).to_numpy())
    s = r["scores"]
    assert s["first_anonymous"]["auc"]["value"] == pytest.approx(auc)
    assert s["mean_owner"]["average_precision"]["value"] == pytest.approx(ap)
    assert s["mean_owner"]["pilot_threshold"]["true_positive_rate"]["value"] == 0.0
    assert s["mean_owner"]["half"]["true_positive_rate"]["value"] == pytest.approx(3 / 5)
    c = s["first_owner"]["curve"]
    assert (c["fpr"][0], c["tpr"][0], c["fpr"][-1], c["tpr"][-1]) == (0, 0, 1, 1)
    assert len(c["precision"]) == len(c["tpr"]) - 1
    assert c["precision"][-1] == pytest.approx(0.5)


def test_change_is_paired_by_seed():
    a, b = orders(), orders()
    b.loc[(b.owner == 3) & (b.seed == 1), "first_anonymous"] = 0.9
    c = dd.change(a, b, "first_anonymous", 0.3)
    assert c["value"] == pytest.approx(-2 / 5)
    assert c["ci"][0] >= -0.5 - 1e-12 and c["ci"][1] <= 1e-12
    same = dd.change(a, a, "first_anonymous", 0.3)
    assert same == {"value": 0.0, "ci": [0.0, 0.0]}


def test_thresholds_come_from_honest_orders_beside_a_spoofer():
    d = orders()
    d.loc[(d.owner == 3) | (d.spoofer == 0), [f"first_{s}" for s in dd.SCORES]] = 0.05
    t = dd.pilot_thresholds(d)
    assert set(t.values()) == {0.1}
    assert len(t) == len(dd.SCORES) * len(dd.WHEN)


def test_a_setting_is_judged_on_its_own_orders(monkeypatch):
    changed = orders()
    changed.loc[changed.owner == 3, "first_anonymous"] = 0.9
    asked = []

    def run(binary, seeds, options):
        asked.append((seeds, options))
        return changed if options else orders()

    monkeypatch.setattr(dd, "orders_of", run)
    t = {f"{w}_{s}": 0.3 for w in dd.WHEN for s in dd.SCORES}
    name, result, against = dd._setting(("binary", "size x4", t))
    rate = result["scores"]["first_anonymous"]["pilot_threshold"]["true_positive_rate"]
    assert (name, rate["value"]) == ("size x4", 0.0)
    assert against["first_anonymous"]["value"] == pytest.approx(-2 / 5)
    assert sorted(asked) == [(dd.HELD_OUT, []), (dd.HELD_OUT, ["--layer-size", "4"])]
    assert dd._setting(("binary", "standard", t))[2] == {}


def test_the_figure_is_drawn_the_same_twice(tmp_path):
    t = {f"{w}_{s}": 0.3 for w in dd.WHEN for s in dd.SCORES}
    r = dd._tidy({"settings": {n: dd.judge(orders(), t, draws=100)
                               for n in ("standard", "25 orders")}})
    dd.plot(r, tmp_path / "a.svg")
    dd.plot(r, tmp_path / "b.svg")
    assert (tmp_path / "a.svg").read_bytes() == (tmp_path / "b.svg").read_bytes()
