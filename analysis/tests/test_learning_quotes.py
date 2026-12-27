"""Selection, comparison and wiring of the quoter that learns from trades."""

import json

import numpy as np
import pytest

from sentinel_analysis import learning_quotes as lq
from sentinel_analysis import market_making as mm


def test_the_base_quotes_are_the_published_ones():
    half, skew = lq.base_quotes()
    i = mm.inputs()
    assert (half, skew) == pytest.approx(mm.avellaneda_stoikov(0.1, i["sigma2"], i["k"]), rel=1e-12)


def test_the_grids_are_the_ones_written_down():
    grids = lq.candidates(10.0, 18.0)
    fixed = [float(o[o.index("--half-spread-ticks") + 1]) for o in grids["fixed"].values()]
    assert fixed == [10, 12, 14, 18, 26, 42, 74]
    assert len(grids["rule"]) == 9
    for o in grids["rule"].values():
        assert o[o.index("--half-spread-ticks") + 1] == "10.0" and "--table-memory" in o
        assert o[-4] == "--width-step" and o[-2] == "--width-fade"


def test_compare_matches_hand_values():
    # Differences 1, 2, 3: mean 2, se 1/sqrt(3), t = 3.4641 on 2 degrees of freedom.
    r = lq.compare(np.array([2.0, 4.0, 6.0]), np.array([1.0, 2.0, 3.0]))
    assert r["mean"] == 2.0 and r["days_better"] == 3
    assert r["p"] == pytest.approx(0.0741799, rel=1e-5)
    assert r["interval"] == pytest.approx([2 - 2.484138, 2 + 2.484138], rel=1e-6)


def test_settings_are_chosen_on_the_training_days_and_judged_on_the_others(monkeypatch, tmp_path):
    seen = []

    def fake(raw, days, strategies, extra, workers):
        rows = []
        for name, options in strategies.items():
            for i, day in enumerate(days):
                value = dict(zip(options[::2], options[1::2]))
                half = float(value["--half-spread-ticks"])
                # Best 8 ticks further out; the rule best at step 0.3 and fade 0.5.
                result = -abs(half - lq.base_quotes()[0] - 8)
                if "--width-step" in value:
                    result += 5 * (value["--width-step"] == "0.3") + (value["--width-fade"] == "0.5")
                if day in lq.TEST_DAYS:
                    result = {"rule": 3.0}.get(name, 1.0) + 0.1 * i * (name == "rule")
                rows.append({"name": name, "day": day, **dict.fromkeys(lq.SHOWN, 2.0), **lq.MAIN,
                             "equity_at_last_mid": result, "maker_fee_bp": 0.0, "maker_qty": 100})
            seen.append((name, tuple(days)))
        return rows

    monkeypatch.setattr(lq, "run_grid", fake)
    out = tmp_path / "r.json"
    assert lq.main(["--raw", "x", "--out", str(out)]) == 0
    r = json.loads(out.read_text())
    assert r["training_mean_result"]["fixed"]["chosen"] == "fixed +8"
    assert r["training_mean_result"]["rule"]["chosen"] == "rule step=0.3 fade=0.5"
    assert r["options"]["width alone"][-4:] == ["--width-step", "0.3", "--width-fade", "0.5"]
    assert "--table-memory" not in r["options"]["width alone"]
    assert {n for n, days in seen if days == tuple(lq.TEST_DAYS)} == set(r["options"])
    assert all(t["finding"] == "higher" and t["mean"] == pytest.approx(2.25)
               for t in r["tests"].values())
    # Results over what was traded: 6 x 1 BTC on 6 x 100 USD.
    mids = json.loads((mm.EVIDENCE / "market-making.json").read_text())["mean_mid_usd"]
    want = 1e4 * 6 / sum(100 / mids[d] for d in lq.TEST_DAYS)
    assert r["test"]["base"]["result_per_traded_bp"] == pytest.approx(want)
    # Two tests with p = 0.04 need 0.025 each.
    monkeypatch.setattr(lq, "compare", lambda x, y: {"mean": 1.0, "p": 0.04})
    assert all(t["finding"] == "no difference shown" for t in lq.analyse(tmp_path, 1)["tests"].values())
