"""The analysis of depth trust weights on small tables with known answers."""

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis import depth_trust as dt


def test_ranked_apart_counts_pairs():
    assert dt.ranked_apart(np.array([0.1, 0.2]), np.array([0.5, 0.9])) == 1.0
    assert dt.ranked_apart(np.array([0.9]), np.array([0.5, 0.1])) == 0.0
    # Pairs: 0.2 < 0.5 yes, 0.2 = 0.2 half, 0.6 < 0.5 no, 0.6 < 0.2 no.
    assert dt.ranked_apart(np.array([0.2, 0.6]), np.array([0.5, 0.2])) == pytest.approx(1.5 / 4)
    assert np.isnan(dt.ranked_apart(np.array([]), np.array([1.0])))


def orders() -> pd.DataFrame:
    rows = [
        # seed, spoofer, owner, placed_us, first_us, quantity_sum, weight
        (1, 1, 1, 0, 0, 10.0, 1.0),
        (1, 1, 2, 0, 0, 30.0, 0.6),
        (1, 1, 3, 1_000_000, 1_000_000, 100.0, 0.5),
        (1, 1, 3, 5_000_000, 5_050_000, 100.0, 0.05),
        (1, 1, 3, 61_000_000, 61_000_000, 200.0, 0.0),
        (1, 1, 3, 70_000_000, 70_000_000, 100.0, 0.3),
        (2, 1, 1, 0, 0, 20.0, 0.4),
        (2, 1, 3, 2_000_000, 2_000_000, 50.0, 0.8),
        (1, 0, 1, 0, 0, 40.0, 0.9),
    ]
    d = pd.DataFrame(rows, columns=["seed", "spoofer", "owner", "placed_us", "first_us",
                                    "quantity_sum", "w"])
    for s in dt.SCORES:
        d[f"first_{s}"] = d[f"mean_{s}"] = d["w"]
        d[f"weighted_{s}"] = d["w"] * d["quantity_sum"]
    return d


def test_separation_by_hand():
    s = dt.separation(orders(), "anonymous")
    assert s["honest_weight"] == pytest.approx((10 + 18 + 8) / 60)
    assert s["layer_weight"] == pytest.approx((50 + 5 + 0 + 30 + 40) / 550)
    assert s["informed_weight"] == pytest.approx(0.6)
    assert s["honest_weight_without_spoofer"] == pytest.approx(0.9)
    # Seed 1 ranks every layer below both honest orders, seed 2 the only one above.
    assert s["auc_lowest_seed"] == 0.0
    # Of 5 × 3 pairs, wrong ones: 0.5 against 0.4, and 0.8 against 0.4 and 0.6.
    assert s["auc"] == pytest.approx(12 / 15)
    # Seed 1 first recognises the second layer, 4.05 s after the first was placed.
    assert s["seconds_to_recognise_median"] == pytest.approx(4.05)
    assert s["runs_never_recognised"] == 1
    assert s["recognised_after_a_minute"] == pytest.approx(0.5)


def test_arms_are_paired_by_seed():
    rows = []
    for seed, full, weighted in ((1, 100.0, 80.0), (2, 50.0, 60.0), (3, 10.0, 4.0)):
        for spoofer in (0, 1):
            for arm in dt.ARMS:
                loss = weighted if arm == "anonymous" and spoofer else full
                rows.append((seed, spoofer, arm, loss, -loss))
    runs = pd.DataFrame(rows, columns=["seed", "spoofer", "arm", "adverse_selection", "pnl"])
    a = dt.arms(runs.sample(frac=1.0, random_state=0))
    got = a["spoofer"]["anonymous"]
    assert got["difference_from_unweighted"] == pytest.approx((-20 + 10 - 6) / 3)
    assert got["seeds_lower"] == 2
    assert got["difference_sd"] == pytest.approx(np.std([-20, 10, -6], ddof=1))
    assert a["no_spoofer"]["anonymous"]["difference_from_unweighted"] == 0.0
    assert a["spoofer"]["unweighted"]["pnl"] == pytest.approx(-160 / 3)
