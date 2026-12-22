"""Delay tables, paired tests and the units of the latency study."""

import itertools

import numpy as np
import pytest

from sentinel_analysis import latency as lt


def test_delays_pool_the_passes_of_a_configuration(tmp_path):
    (tmp_path / "n3always-200-1.q").write_text("1000\n3000\n")
    (tmp_path / "n3always-200-2.q").write_text("2000\n4000\n")
    (tmp_path / "n3always-50-1.q").write_text("9000\n")
    d = lt.read_delays(tmp_path)
    assert d["n3always@200"].tolist() == [1.0, 2.0, 3.0, 4.0]
    assert d["n3always@50"].tolist() == [9.0]
    assert lt.describe_delays(d)["n3always@200"]["median_ms"] == 2.5
    (tmp_path / "other.q").write_text("1\n")
    with pytest.raises(ValueError):
        lt.read_delays(tmp_path)


def test_sign_flip_enumerates_every_pattern_for_few_pairs():
    d = np.array([3.0, -1.0, 2.0, 5.0])
    means = [abs(sum(s * x for s, x in zip(signs, d))) / 4
             for signs in itertools.product((1, -1), repeat=4)]
    want = sum(m >= abs(d.mean()) - 1e-12 for m in means) / 16
    assert lt.sign_flip(d) == want
    # All twelve days on one side: only the two extreme patterns are as large.
    assert lt.sign_flip(np.arange(1.0, 13.0)) == 2 / 4096


def test_sign_flip_by_sampling_agrees_with_enumeration():
    d = np.random.default_rng(1).normal(0.4, 1.0, 16)
    exact = lt.sign_flip(d)
    # A 17th pair of zero changes no pattern's sum but switches to sampling.
    sampled = lt.sign_flip(np.append(d, 0.0))
    assert abs(sampled - exact) < 4 * np.sqrt(exact * (1 - exact) / lt.FLIPS) + 1e-5


def test_paired_reports_x_minus_y():
    y = np.random.default_rng(2).normal(10, 3, 40)
    r = lt.paired(y + 1.0, y)
    assert r["difference"] == pytest.approx(1.0) and r["pairs_above_zero"] == 40
    assert r["interval"] == pytest.approx([1.0, 1.0]) and r["baseline"] == pytest.approx(y.mean())


def study(tmp_path, shift=0):
    cols = ["pnl", "cancels_not_found"] + [
        f"{w}_{f}" for w in ("all", "noise", "informed", "spoofer")
        for f in ("fills", "matured_lots", "effective_spread", "adverse_selection")]
    lines = [",".join(["arm", "seed", *cols])]
    for arm, bump in (("exchange:none", 0), ("mm:20", 10)):
        for seed in (2, 1):
            v = [seed + bump + k for k in range(len(cols))]
            lines.append(",".join(map(str, [arm, seed + (shift if bump else 0), *v])))
    path = tmp_path / "study.csv"
    path.write_text("\n".join(lines) + "\n")
    return path


def test_study_is_read_in_seed_order_with_equal_seeds(tmp_path):
    s = lt.read_study(study(tmp_path))
    assert s["mm:20"]["seed"].tolist() == [1, 2] and s["mm:20"]["pnl"].tolist() == [11, 12]
    with pytest.raises(ValueError):
        lt.read_study(study(tmp_path, shift=5))


def test_loss_is_adverse_selection_less_spread_and_per_lot_handles_no_lots():
    arm = {"informed_adverse_selection": np.array([9.0, 1.0]),
           "informed_effective_spread": np.array([4.0, 3.0]),
           "informed_matured_lots": np.array([3.0, 0.0])}
    assert lt.loss_to(arm, "informed").tolist() == [5.0, -2.0]
    assert lt.per_lot(arm, "informed", "adverse_selection").tolist() == [3.0, 0.0]


def test_replay_amounts_are_in_bp_of_the_value_traded():
    row = {"day": "d", "mean_mid_usd": 50_000.0, "maker_fills": 1, "taker_fills": 0,
           "maker_qty": 90_000, "taker_qty": 10_000, "spread_capture": 0.0004,
           "adverse_selection": 0.0006, "equity_at_last_mid": -0.001}
    data = {"days": ["d"], "latencies_us": [0], "rows": [
        row | {"name": n, "latency_us": 0} for n in ("S0", "S2")]}
    t = lt.replay_table(data)["S2", 0]
    # 100 000 USD at 50 000 is 2 BTC.
    assert t["qty"][0] == 100_000 and t["pnl_btc"][0] == -0.001
    assert t["spread_capture_bp"][0] == pytest.approx(2.0)
    assert t["adverse_selection_bp"][0] == pytest.approx(3.0)


def test_report_compares_the_right_arms():
    rng = np.random.default_rng(3)
    cols = [f"{w}_{f}" for w in ("all", "noise", "informed", "spoofer")
            for f in ("fills", "matured_lots", "effective_spread", "adverse_selection")]

    def arm(extra):
        a = {c: rng.uniform(1, 2, 20) for c in cols}
        a |= {f"{w}_matured_lots": np.full(20, 10.0) for w in ("all", "noise", "informed",
                                                               "spoofer")}
        a["informed_effective_spread"] = np.full(20, 5.0)
        a["informed_adverse_selection"] = np.full(20, 5.0 + extra)
        return a | {"seed": np.arange(20.0), "pnl": np.zeros(20),
                    "cancels_not_found": np.zeros(20)}

    arms = {"exchange:none": arm(0), "exchange:n3always": arm(10), "mm:1": arm(0),
            "mm:20": arm(20)}
    rows = [{"name": n, "day": d, "latency_us": lat, "mean_mid_usd": 100.0, "maker_fills": 1,
             "taker_fills": 0, "maker_qty": 100 * (1 + (lat == 10_000)), "taker_qty": 0,
             "spread_capture": 0.0, "adverse_selection": 1e-4 * (1 + 3 * (lat == 10_000)),
             "equity_at_last_mid": -1.0}
            for n in ("S0", "S2") for d in lt.DAYS for lat in (0, 10_000)]
    out = lt.report({}, arms, {"days": lt.DAYS, "latencies_us": [0, 10_000], "rows": rows})
    d = [t["difference"] for t in out["tests"].values()]
    assert d == pytest.approx([1.0, 2.0, 1.0, 100.0, 10.0, 20.0])
    assert all(t["holm_reject"] for t in out["tests"].values())
    assert set(out["simulation"]["against_no_delay"]) == {"exchange:n3always", "mm:20"}


def test_a_sampled_p_value_is_never_zero():
    # 40 pairs on one side: no sampled pattern is as large, and p counts the data's own.
    assert lt.sign_flip(np.ones(40)) == 1 / (lt.FLIPS + 1)


def test_series_keep_their_order_and_count_stalls_by_stretch(tmp_path):
    (tmp_path / "n3always-1.ser").write_text("2000\n100000\n80000\n1000\n")
    (tmp_path / "n3always-2.ser").write_text("20000\n30000\n")
    s = lt.read_series(tmp_path)["n3always"]
    assert s.tolist() == [2.0, 100.0, 80.0, 1.0, 20.0, 30.0]
    assert lt.stalls(s) == (3, 2)
    assert lt.stalls(np.array([50.0, 1.0])) == (1, 1)
    d = lt.describe_series({"a": s})["a"]
    assert (d["requests"], d["slower_than_20_ms"], d["stretches"]) == (6, 3, 2)
    (tmp_path / "x.ser").write_text("1\n")
    with pytest.raises(ValueError):
        lt.read_series(tmp_path)
