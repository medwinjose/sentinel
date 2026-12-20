"""Quote formulas, selection and the paired test of the market-making comparison."""

import math

import numpy as np
import pytest

from sentinel_analysis import market_making as mm


def test_glft_matches_hand_values():
    # gamma 0.01, sigma2 100, k 1, A 0.5: (1 + 0.01)^(1 + 100) = e^(101 ln 1.01);
    # w = sqrt(100 * 0.01 / (2 * 1 * 0.5) * that) and h = ln(1.01)/0.01 + w/2.
    growth = math.exp(101 * math.log(1.01))
    w = math.sqrt(1.0 * growth)
    h, w_got = mm.glft(0.01, 100.0, 1.0, 0.5)
    assert w_got == pytest.approx(w, rel=1e-12)
    assert h == pytest.approx(math.log(1.01) / 0.01 + w / 2, rel=1e-12)
    # The paper's spread: (2/gamma) ln(1 + gamma/k) + w equals the bid plus ask distance 2h.
    assert 2 * h == pytest.approx(2 / 0.01 * math.log(1.01) + w, rel=1e-12)


def test_glft_bid_and_ask_distances_follow_the_paper():
    # delta_b(q) = c + (2q + 1)/2 w and delta_a(q) = c - (2q - 1)/2 w, with c = ln(1+g/k)/g.
    g, s2, k, a = 0.03, 180.0, 1.05, 0.47
    h, w = mm.glft(g, s2, k, a)
    c = math.log1p(g / k) / g
    for q in (-3, 0, 2):
        assert h + q * w == pytest.approx(c + (2 * q + 1) / 2 * w, rel=1e-12)
        assert h - q * w == pytest.approx(c - (2 * q - 1) / 2 * w, rel=1e-12)


def test_avellaneda_stoikov_matches_hand_values():
    # gamma 0.1, sigma2 50, k 2, H 1: w = 5, h = 2.5 + ln(1.05)/0.1.
    h, w = mm.avellaneda_stoikov(0.1, 50.0, 2.0)
    assert w == pytest.approx(5.0)
    assert h == pytest.approx(2.5 + math.log(1.05) / 0.1)


def _rows(values):
    return [{"name": n, "day": d, "model": "proportional", "latency_us": 10_000,
             "maker_fee_bp": 0.0, "equity_at_last_mid": v}
            for n, per_day in values.items() for d, v in zip(mm.TRAIN_DAYS, per_day)]


def test_selection_takes_the_highest_training_mean_and_breaks_ties_to_the_first():
    rows = _rows({"a": [1, 1, 1, 1, 1, 1], "b": [0, 0, 0, 0, 0, 12], "c": [2] * 6})
    best, means = mm.select(rows, ["a", "b", "c"])
    assert means == {"a": 1.0, "b": 2.0, "c": 2.0}
    assert best == "b"


def test_pnl_refuses_missing_or_duplicate_rows():
    rows = _rows({"a": [1] * 6})
    with pytest.raises(ValueError):
        mm.pnl(rows + rows[:1], "a", mm.TRAIN_DAYS)
    with pytest.raises(ValueError):
        mm.pnl(rows[1:], "a", mm.TRAIN_DAYS)


def test_paired_test_matches_a_hand_computation():
    x = np.array([3.0, 1.0, 2.0, 4.0])
    y = np.array([1.0, 1.0, 1.0, 1.0])
    r = mm.paired(x, y)
    d = x - y  # 2, 0, 1, 3: mean 1.5, sd sqrt(5/3)
    se = math.sqrt(5 / 3) / 2
    assert r["mean"] == pytest.approx(1.5)
    assert r["t"] == pytest.approx(1.5 / se)
    assert r["days_better"] == 3
    half = 3.182446305284263 * se  # t(0.975, 3)
    assert r["ci"] == pytest.approx([1.5 - half, 1.5 + half], rel=1e-9)
    assert d.sum() == 6


def test_holm_steps_down():
    assert mm.holm([0.01, 0.04, 0.03]) == [True, False, False]
    assert mm.holm([0.01, 0.02, 0.04]) == [True, True, True]
    assert mm.holm([0.2, 0.01, 0.03]) == [False, True, False]


def test_simulator_summary_is_parsed():
    text = ("market maker: pnl -17.50 ticks x lots, inventory -1 lots, bid fills 30, ask fills 39 "
            "(maker 69, taker 0)\n"
            "market maker: pnl attribution -17.50 = spread capture 63.00 - adverse selection "
            "102.50 + revaluation 22.00 - fees 0.00 (ticks x lots, horizon 5 s, 0 censored)\n")
    assert mm.parse_sim(text) == {"pnl": -17.5, "inventory": -1, "fills": 69,
                                  "spread_capture": 63.0, "adverse_selection": 102.5,
                                  "inventory_revaluation": 22.0}
    with pytest.raises(ValueError):
        mm.parse_sim("no market maker here")
