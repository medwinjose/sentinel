"""Tests of the planned experiment's analysis on numbers whose answer is known."""

from __future__ import annotations

import json
import math
import os

import numpy as np
import pandas as pd
import pytest
from scipy import stats

from sentinel_analysis import confirmatory as c
from sentinel_analysis.depth_trust import find_binary
from sentinel_analysis.informative_depth import RATE


def runs_with(shift: dict, seeds: int = 300, noise: float = 20.0) -> pd.DataFrame:
    """Runs of every setting; `shift` adds to the mean of (setting, spoofer, arm)."""
    rng = np.random.default_rng(1)
    rows = []
    for setting, (_, arms) in c.SETTINGS.items():
        for spoofer in (1, 0):
            level = 200 + 50 * rng.standard_normal(seeds)
            for arm in arms:
                x = level + noise * rng.standard_normal(seeds)
                x += shift.get((setting, spoofer, arm), 0.0)
                rows.append(pd.DataFrame({"setting": setting, "seed": np.arange(seeds) + 5,
                                          "spoofer": spoofer, "arm": arm,
                                          "adverse_selection": x}))
    return pd.concat(rows, ignore_index=True)


def costs_of(share: float = 0.1, seconds: float = 10.0, seeds: int = 300) -> pd.DataFrame:
    rng = np.random.default_rng(2)
    return pd.DataFrame({"honest_discounted_with_spoofer": share + 0.01 * rng.random(seeds),
                         "honest_discounted_without_spoofer": share + 0.01 * rng.random(seeds),
                         "seconds_to_recognise": seconds + rng.random(seeds)})


PLAN = {"first_seed": 5, "seeds": 300, "margin": 20, "t_test_holds": True, "approved": "a date",
        "limits": {"honest_discounted_with_spoofer": 0.15,
                   "honest_discounted_without_spoofer": 0.15, "seconds_to_recognise": 14}}


def test_the_comparisons_are_the_planned_ones_and_every_arm_they_need_runs():
    assert len(c.PRIMARY) == 3 and len(c.SECONDARY) == 13
    for setting, _, arm, other in [*c.PRIMARY.values(), *c.SECONDARY.values()]:
        assert {arm, other} <= set(c.SETTINGS[setting][1])
    assert c.PRIMARY["weights_against_no_depth"] == ("standard", 1, "anonymous", "ignore")
    assert c.PRIMARY[c.NOT_WORSE] == ("standard", 0, "anonymous", "unweighted")


def test_differences_are_paired_by_seed_whatever_the_order_of_the_rows():
    r = pd.DataFrame({"setting": "standard", "spoofer": 1, "seed": [2, 1, 1, 2],
                      "arm": ["a", "b", "a", "b"], "adverse_selection": [5.0, 1.0, 4.0, 7.0]})
    assert c.difference(r, "standard", 1, "a", "b").tolist() == [3.0, -2.0]
    with pytest.raises(ValueError):
        c.difference(r.iloc[:3], "standard", 1, "a", "b")


def test_the_t_test_agrees_with_scipy():
    d = np.random.default_rng(3).normal(1.0, 6.0, 80)
    assert c.paired_t(d) == pytest.approx(stats.ttest_1samp(d, 0).pvalue)
    less = stats.ttest_1samp(d, 2.5, alternative="less").pvalue
    assert c.paired_t(d, 2.5, True) == pytest.approx(2 * less)
    assert c.paired_t(d, -50.0, True) == 1.0


def test_power_and_sample_size_agree_with_simulated_tests():
    rng = np.random.default_rng(4)
    x = rng.normal(5.0, 40.0, (4_000, 400))
    t = x.mean(axis=1) / (x.std(axis=1, ddof=1) / 20)
    seen = (t > stats.t.isf(0.05 / 6, 399)).mean()
    assert c.power(5.0, 40.0, 400, 0.05 / 3) == pytest.approx(seen, abs=0.03)
    n, reached = c.seeds_needed(5.0, 40.0, 0.05 / 3)
    assert reached and n % 100 == 0
    assert c.power(5.0, 40.0, n, 0.05 / 3) >= 0.95 > c.power(5.0, 40.0, n - 100, 0.05 / 3)
    assert c.seeds_needed(500.0, 40.0, 0.05) == (200, True)
    assert c.seeds_needed(0.1, 40.0, 0.05) == (2_000, False)


def test_the_error_rate_is_measured_on_centred_differences():
    rng = np.random.default_rng(5)
    shifted = rng.normal(100.0, 1.0, 100)
    assert 0.04 < c.false_alarms(shifted, 200, rng) < 0.06
    # One seed in a hundred with a huge value: the mean of 20 is far from normal.
    heavy = np.r_[rng.normal(0.0, 1.0, 99), 1_000.0]
    assert c.false_alarms(heavy, 20, rng) > 0.5


def test_intervals_cover_the_mean_and_keep_infinite_times_apart():
    rng = np.random.default_rng(6)
    inside = 0
    for _ in range(200):
        low, high = c.resampled(rng.normal(3.0, 2.0, 60), c.mean_of, rng, 1_000)
        inside += low < 3.0 < high
    assert inside >= 180
    few = np.r_[np.arange(1.0, 90.0), [math.inf] * 11]
    low, high = c.resampled(few, c.median_of, rng, 2_000)
    assert low < 50 < high < math.inf
    many = np.r_[np.arange(1.0, 50.0), [math.inf] * 51]
    assert c.median_of(many[None])[0] == math.inf
    assert c.resampled(many, c.median_of, rng, 2_000)[1] == math.inf


def test_effects_of_either_sign_are_named_and_nothing_is_found_in_noise():
    shift = {("standard", 1, "unweighted"): 30.0, ("standard", 1, "ignore"): -30.0}
    out = c.judge(runs_with(shift), costs_of(), PLAN)
    p = out["primary"]
    assert p["weights_against_full_depth"]["finding"] == "lower"
    assert p["weights_against_full_depth"]["mean"] == pytest.approx(-30, abs=5)
    assert p["weights_against_no_depth"]["finding"] == "higher"
    assert p[c.NOT_WORSE]["finding"] == "not worse"
    s = out["secondary"]
    assert s["owner_against_full_depth"]["finding"] == "lower"
    assert s["owner_against_weights"]["finding"] == "no difference shown"
    assert all(s[k]["finding"] == "no difference shown" for k in s if "leans" in k)
    assert all(h["within"] for h in out["honest_depth"].values())


@pytest.mark.parametrize("extra, finding", [(0.0, "not worse"), (20.0, "not shown"),
                                            (40.0, "not shown")])
def test_no_worse_needs_the_difference_to_be_below_the_margin(extra, finding):
    out = c.judge(runs_with({("standard", 0, "anonymous"): extra}), costs_of(), PLAN)
    assert out["primary"][c.NOT_WORSE]["finding"] == finding


def test_a_difference_the_correction_does_not_support_is_not_found():
    rng = np.random.default_rng(0)
    r = runs_with({})
    d = c.difference(r, "standard", 1, "anonymous", "ignore")
    # A mean 2.2 standard errors below 0: 5 % alone, not in a family of thirteen.
    want = -2.2 * d.std(ddof=1) / math.sqrt(len(d))
    one = (r.setting == "split_layer") & (r.spoofer == 1)
    base = r[one & (r.arm == "ignore")].adverse_selection.to_numpy()
    r.loc[one & (r.arm == "anonymous"), "adverse_selection"] = base + d - d.mean() + want
    name = "split_layer_against_no_depth"
    alone = c.compare(r, {name: c.SECONDARY[name]}, 20, rng)[name]
    assert 0.02 < alone["p"] < 0.04 and alone["finding"] == "lower"
    assert c.compare(r, c.SECONDARY, 20, rng)[name]["finding"] == "no difference shown"


@pytest.mark.parametrize("interval, full, quiet", [
    ([-40.0, 0.5], "no difference shown", "not worse"),
    ([-40.0, 20.0], "no difference shown", "not shown"),
    ([-40.0, -1.0], "lower", "not worse")])
def test_a_finding_needs_the_interval_as_well_as_the_test(monkeypatch, interval, full, quiet):
    monkeypatch.setattr(c, "resampled", lambda *a: interval)
    r = runs_with({("standard", 1, "unweighted"): 30.0})
    out = c.compare(r, c.PRIMARY, 20, np.random.default_rng(0))
    assert out["weights_against_full_depth"]["p"] < 1e-6 and out[c.NOT_WORSE]["p"] < 1e-6
    assert out["weights_against_full_depth"]["finding"] == full
    assert out[c.NOT_WORSE]["finding"] == quiet


def test_a_cost_is_judged_on_the_upper_end_of_its_interval():
    costs = costs_of(seeds=300)
    costs["honest_discounted_with_spoofer"] = np.tile([0.0, 0.29], 150)
    out = c.judge(runs_with({}), costs, PLAN)["honest_depth"]["honest_discounted_with_spoofer"]
    assert out["value"] == pytest.approx(0.145) and out["interval"][1] > 0.15
    assert not out["within"]


def test_costs_over_their_limit_are_said_so():
    out = c.judge(runs_with({}), costs_of(share=0.146, seconds=14.0), PLAN)["honest_depth"]
    assert out["honest_discounted_with_spoofer"]["value"] == pytest.approx(0.151, abs=0.001)
    assert not out["honest_discounted_with_spoofer"]["within"]
    assert not out["seconds_to_recognise"]["within"]


def test_honest_depth_costs_by_hand():
    def order(seed, spoofer, owner, quantity, weight, placed=0, first=1.0):
        return {"seed": seed, "spoofer": spoofer, "owner": owner, "quantity_sum": quantity,
                "weighted_anonymous": quantity * weight, "placed_us": placed,
                "first_us": placed + 100_000, "first_anonymous": first}
    rows = [order(1, 1, 1, 10, 0.5), order(1, 1, 2, 30, 1.0), order(1, 0, 1, 10, 0.9),
            order(1, 1, 3, 500, 0.0, placed=1_000_000, first=0.8),
            order(1, 1, 3, 500, 0.0, placed=5_000_000, first=0.05),
            order(2, 1, 1, 10, 1.0), order(2, 0, 1, 10, 1.0), order(2, 1, 3, 500, 0.9),
            order(3, 1, 1, 10, 1.0), order(3, 0, 1, 10, 1.0)]
    got = c.order_costs(pd.DataFrame(rows))
    assert got["honest_discounted_with_spoofer"].tolist() == pytest.approx([5 / 40, 0, 0])
    assert got["honest_discounted_without_spoofer"].tolist() == pytest.approx([0.1, 0, 0])
    seconds = got["seconds_to_recognise"]
    assert seconds[1] == pytest.approx(4.1) and seconds[2] == math.inf and math.isnan(seconds[3])


def test_the_plan_follows_the_rules():
    shift = {("standard", 1, "unweighted"): 40.0, ("standard", 1, "ignore"): -12.0}
    plan = c.make_plan(runs_with(shift, seeds=100), costs_of(0.1, 10.0, 100), 30_000)
    base = plan["pilot"]["mean_adverse_selection"]["standard"]["without_spoofer"]["unweighted"]
    assert plan["margin"] == math.floor(base / 10)
    p = plan["pilot"]["primary"]
    assert plan["seeds"] == max(x["seeds_needed"] for x in p.values()) > 200
    assert all(x["power_at_n"] >= 0.95 for x in p.values())
    for x in p.values():
        want = c.power(x["powered_for"], x["pilot_sd"], plan["seeds"], 0.05 / 3)
        assert x["power_at_n"] == pytest.approx(want)
        assert (x["seeds_needed"], True) == c.seeds_needed(x["powered_for"], x["pilot_sd"],
                                                           0.05 / 3)
    h2 = p["weights_against_no_depth"]
    assert h2["powered_for"] == pytest.approx(abs(h2["pilot_mean"]) / 2)
    assert p[c.NOT_WORSE]["powered_for"] == plan["margin"]
    # Means near 0.105 and 10.5 s and a third more, rounded up.
    assert plan["limits"]["honest_discounted_with_spoofer"] == 0.14
    assert plan["limits"]["seconds_to_recognise"] == 14
    assert plan["approved"] is None and plan["t_test_holds"] and plan["first_seed"] == 30_000


def test_more_seeds_than_the_rule_gives_change_only_what_depends_on_their_number():
    shift = {("standard", 1, "unweighted"): 40.0, ("standard", 1, "ignore"): -40.0}
    runs, costs = runs_with(shift, seeds=100), costs_of(seeds=100)
    rule, more = c.make_plan(runs, costs, 30_000), c.make_plan(runs, costs, 30_000, 1_500)
    assert rule["seeds"] == rule["seeds_by_rule"] == more["seeds_by_rule"] < more["seeds"] == 1_500
    for name, x in more["pilot"]["primary"].items():
        assert x["power_at_n"] == pytest.approx(
            c.power(x["powered_for"], x["pilot_sd"], 1_500, 0.05 / 3))
        assert x["seeds_needed"] == rule["pilot"]["primary"][name]["seeds_needed"]
    assert (more["margin"], more["limits"]) == (rule["margin"], rule["limits"])
    with pytest.raises(ValueError, match="fewer"):
        c.make_plan(runs, costs, 30_000, rule["seeds_by_rule"] - 1)


def test_a_plan_without_approval_does_not_run(tmp_path, monkeypatch):
    monkeypatch.setattr(c, "simulate", lambda *a: pytest.fail("seeds were used"))
    for change in ({"approved": None}, {"t_test_holds": False}):
        path = tmp_path / "plan.json"
        path.write_text(json.dumps({**PLAN, **change}))
        with pytest.raises(SystemExit):
            c.main(["run", "--plan", str(path), "--runs", str(tmp_path / "r"),
                    "--out", str(tmp_path / "o")])


def test_the_figure_takes_each_setting_s_own_comparison_and_is_reproducible(tmp_path):
    result = {"seeds": 1_000, "mean_adverse_selection": {"standard": {
        s: dict.fromkeys(c.ARM_NAMES, 200.0) for s in ("with_spoofer", "without_spoofer")}}}
    for family, keys in (("primary", c.PRIMARY), ("secondary", c.SECONDARY)):
        result[family] = {n: {"mean": float(i), "interval": [i - 1.0, i + 1.0], "key": k}
                          for i, (n, k) in enumerate(keys.items())}
    for setting in c.SETTINGS:
        for other in ("unweighted", "ignore"):
            assert c.comparison(result, setting, other)["key"] == (setting, 1, "anonymous", other)
    assert set(c.SETTING_NAMES) == set(c.SETTINGS)
    c.plot(result, tmp_path / "a.svg")
    c.plot(result, tmp_path / "b.svg")
    assert (tmp_path / "a.svg").read_bytes() == (tmp_path / "b.svg").read_bytes()


def test_simulated_runs_do_not_depend_on_the_chunks_and_settings_differ():
    try:
        binary = find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip("depth-trust is not built")
    runs, costs = c.simulate(binary, 900, 3, chunk=2)
    assert len(runs) == 3 * 2 * (5 + 5 * 3) and len(costs) == 3
    again, _ = c.simulate(binary, 900, 3)
    key = ["setting", "seed", "spoofer", "arm"]
    a, b = (x.sort_values(key, ignore_index=True) for x in (runs, again))
    pd.testing.assert_frame_equal(a, b)
    by = {s: g.set_index(key[1:])["adverse_selection"] for s, g in runs.groupby("setting")}
    for s in by:
        if s != "standard":
            assert not by[s].equals(by["standard"].loc[by[s].index]), s
    # Without the spoofer a split layer is no different.
    def quiet(s):
        return by[s].xs(0, level="spoofer").sort_index()
    assert quiet("split_layer").equals(quiet("standard").loc[quiet("split_layer").index])


def test_the_informative_market_keeps_the_rules_and_changes_every_setting():
    m = c.MARKETS["informative"]
    assert m.primary == c.PRIMARY
    assert set(m.settings) == {"standard", "split_layer"}
    assert set(m.secondary) == {
        "widening_against_full_depth", "owner_against_full_depth", "owner_against_weights",
        "split_layer_against_full_depth", "split_layer_against_no_depth"}
    for name, (options, arms) in m.settings.items():
        plain, same_arms = c.SETTINGS[name]
        assert options == [*plain, "--informed-quotes", str(RATE)]
        assert arms == same_arms


def test_a_plan_names_its_market_and_is_judged_by_its_comparisons():
    names = ("standard", "split_layer")
    runs = runs_with({("standard", 1, "unweighted"): 50.0})
    runs = runs[runs.setting.isin(names)]
    plan = c.make_plan(runs, costs_of(), 7_000, market="informative")
    assert plan["market"] == "informative"
    families = c.MARKETS["informative"]
    assert set(plan["pilot"]["secondary"]) == set(families.secondary)
    result = c.judge(runs, costs_of(), {**plan, "approved": "a date"})
    assert result["market"] == "informative"
    assert set(result["secondary"]) == set(families.secondary)
    assert result["primary"]["weights_against_full_depth"]["finding"] == "lower"
    # The correction is over these five, not over the standard market's thirteen.
    assert "market" not in c.judge(runs_with({}), costs_of(), PLAN)


def test_a_result_of_the_informative_market_is_drawn_with_its_settings(tmp_path):
    names = ("standard", "split_layer")
    runs = runs_with({})
    result = c.judge(runs[runs.setting.isin(names)], costs_of(), {**PLAN, "market": "informative"})
    c.plot(result, tmp_path / "a.svg")
    text = (tmp_path / "a.svg").read_text(encoding="utf-8")
    assert "honest depth informative" in text and "layer in 25 orders" in text
    assert "noise trader leans" not in text


def test_the_informative_market_is_the_one_run():
    try:
        binary = find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip("depth-trust is not built")
    plain, _ = c.simulate(binary, 40, 2)
    told, costs = c.simulate(binary, 40, 2, market="informative")
    assert set(told.setting) == {"standard", "split_layer"} and len(costs) == 2
    key = ["setting", "seed", "spoofer", "arm"]
    a, b = (x.set_index(key)["adverse_selection"] for x in (plain, told))
    assert not b.equals(a.loc[b.index])
