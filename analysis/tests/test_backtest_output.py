"""Parsing of the backtester's `run` output line."""

import pytest

from sentinel_analysis.backtest import CURVE_FIELDS, parse_curve, parse_line


def test_parse_line_collects_the_curve_by_horizon() -> None:
    line = ("strategy=join-touch model=back latency_us=0 equity_at_last_mid=-1e-3 "
            "attributed_total=-1e-3 position_mean=2.5 "
            "curve_100000us=10:500:-1e-4:2e-4:-0.5:-0.5:0:2e-4:0e0:0 "
            "curve_1000000us=9:450:-2e-4:3e-4:-1.25:-1.5:1:2.5e-4:5e-5:1")
    r = parse_line(line)
    assert r["model"] == "back"
    assert r["latency_us"] == 0
    assert r["attributed_total"] == -1e-3
    assert set(r["curve"]) == {"100000", "1000000"}
    c = r["curve"]["1000000"]
    assert c["fills"] == 9 and c["qty"] == 450 and c["censored"] == 1
    assert c["price_markout"] == -1.25
    assert c["price_markout_taker"] == 1.0
    assert c["adverse_selection_taker"] == 5e-5


def test_curve_values_have_every_field() -> None:
    assert len(CURVE_FIELDS) == 10
    with pytest.raises(ValueError):
        parse_curve("1:2:3")
