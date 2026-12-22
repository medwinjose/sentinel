"""Schedules, cost model, paired statistics and the plan and output formats of the execution
study."""

import gzip
import math
import os

import numpy as np
import pyarrow as pa
import pyarrow.parquet as pq
import pytest

from sentinel_analysis import execution as ex
from sentinel_analysis.data.l2_pipeline import l2_name, trades_name
from sentinel_analysis.data.replay_check import find_binary


def test_schedule_matches_the_closed_form_and_its_trade_list():
    k, n, x = 3.0, 30, 1.0
    left = ex.almgren_chriss(k, n)
    # n_j = 2 sinh(k tau / 2) / sinh(k T) cosh(k (T - t_{j-1/2})) X, with T = 1.
    trades = [2 * math.sinh(k / n / 2) / math.sinh(k) * math.cosh(k * (1 - (j - 0.5) / n)) * x
              for j in range(1, n + 1)]
    assert np.abs(left[:-1] - left[1:] - trades).max() < 1e-9
    assert left[0] == pytest.approx(1.0) and left[-1] == 0.0


def test_schedule_tends_to_equal_slots_without_risk_aversion():
    assert np.abs(ex.almgren_chriss(1e-5) - ex.almgren_chriss(0.0)).max() < 1e-9
    assert np.allclose(np.diff(ex.almgren_chriss(0.0)), -1 / 30)
    assert ex.risk_aversion(0.0, 5.0, 2.0) == 0.0


def test_schedule_minimises_cost_plus_risk():
    k, eps, eta, sigma2 = 3.0, 0.3, 0.004, 40.0
    lam = ex.risk_aversion(k, sigma2, eta)
    best = -np.diff(ex.almgren_chriss(k)) * 1e4
    # Shortfall variance is of the quantity left after each child, as in the paper.
    def objective(n):
        e, v = ex.model_cost(n, eps, eta, sigma2)
        return e + lam * v
    rng = np.random.default_rng(1)
    base = objective(best)
    for size in (0.01, 1.0, 100.0):
        for _ in range(400):
            d = rng.normal(size=30)
            assert objective(best + size * (d - d.mean())) > base


def test_model_cost_by_hand():
    # Children 3, 2, 1 one second apart: left 3, 1, 0.
    e, v = ex.model_cost([3, 2, 1], eps=0.5, eta=2.0, sigma2=7.0, slot_s=1.0)
    assert e == 0.5 * 6 + 2.0 * (9 + 4 + 1)
    assert v == 7.0 * (9 + 1)


def test_whole_contracts_sum_to_the_order():
    rng = np.random.default_rng(2)
    for _ in range(200):
        qty = 10 * int(rng.integers(1, 100_000))
        left = ex.almgren_chriss(float(rng.uniform(0, 8)))
        slots = ex.to_contracts(left, qty)
        assert sum(slots) == qty and len(slots) == 30
        assert all(q >= 0 and q % 10 == 0 for q in slots)
        assert np.abs(np.cumsum(slots) - qty * (1 - left[1:])).max() <= 5 + 1e-6
    with pytest.raises(ValueError):
        ex.to_contracts(ex.almgren_chriss(0.0), 105)


def test_volume_schedule_follows_the_profile_from_its_minute():
    profile = np.arange(1440.0)
    left = ex.volume_left(profile, 600)
    share = np.arange(600.0, 630.0)
    assert np.allclose(-np.diff(left), share / share.sum())


def test_smoothing_wraps_around_midnight():
    v = np.zeros(1440)
    v[0] = 15.0
    s = ex.smooth(v)
    assert len(s) == 1440 and s.sum() == pytest.approx(15.0)
    assert np.flatnonzero(s > 0.5).tolist() == [*range(8), *range(1433, 1440)]


def test_plan_covers_every_order_once():
    lines = ex.plan_lines("2026-01-01", [2, 5], [("AC 3", "post"), ("TWAP", "lean:0.6")],
                          {"10%": 3000}, np.ones(1440))
    assert len(lines) == 2 * 2 * 2
    label, side, child, start, slot, slots = lines[-1].split()
    assert (label, side, child) == ("TWAP|lean:0.6|10%|sell", "sell", "lean:0.6")
    assert int(start) == ex.day_start_us("2026-01-01") + 5 * 1_800_000_000
    assert int(slot) == 60_000_000 and slots == ",".join(["100"] * 30)
    front = [int(q) for q in lines[0].split()[5].split(",")]
    assert front == ex.to_contracts(ex.almgren_chriss(3.0), 3000) and front[0] > front[-1]


def test_volume_plan_uses_the_minutes_of_its_piece():
    profile = np.ones(1440)
    profile[150:165] = 3.0  # 02:30 to 02:45, the first half of piece 5
    line, _ = ex.plan_lines("2026-01-01", [5], [("VWAP", "post")], {"10%": 6000}, profile)
    slots = [int(q) for q in line.split()[5].split(",")]
    assert slots == [300] * 15 + [100] * 15


def test_pieces_lie_inside_one_segment_with_a_margin(tmp_path):
    d0, half = ex.day_start_us("2026-01-01"), 1_800_000_000
    # One segment from just before 00:30 to 01:30:01, the next until just short of 02:30:01.
    ts = [d0 + half - 1, d0 + 3 * half + 1_000_000, d0 + 3 * half + 1_000_001,
          d0 + 5 * half + 999_999]
    pq.write_table(pa.table({"local_ts_us": ts, "segment": [1, 1, 2, 2]}),
                   tmp_path / "book_top_2026-01-01.parquet")
    assert ex.pieces(tmp_path, "2026-01-01") == [1, 2]


def test_minute_volume_counts_from_midnight(tmp_path):
    d0 = ex.day_start_us("2026-01-01")
    ts = [d0 - 1, d0, d0 + 59_999_999, d0 + 60_000_000, d0 + 1439 * 60_000_000]
    pq.write_table(pa.table({"local_ts_us": ts, "size": [9.0, 1.0, 2.0, 4.0, 8.0]}),
                   tmp_path / "trade_events_2026-01-01.parquet")
    v = ex.minute_volume(tmp_path, "2026-01-01")
    assert (v[0], v[1], v[1439], v.sum()) == (3.0, 4.0, 8.0, 15.0)


def test_cost_line_recovers_its_coefficients():
    q = np.array([10.0, 20.0, 40.0, 80.0])
    assert ex.fit_cost(q, 0.25 + 0.003 * q) == pytest.approx((0.25, 0.003))


def test_table_pairs_the_two_sides_of_a_piece():
    row = {"day": "d", "piece": 1, "schedule": "TWAP", "child": "post", "size": "10%",
           "model": "proportional", "latency_us": 10_000}
    rows = [row | {"side": "sell", "shortfall": 2.0}, row | {"side": "buy", "shortfall": 1.0},
            row | {"side": "buy", "shortfall": 9.0, "latency_us": 0}]
    assert ex.table(rows, "TWAP", "post") == {("d", 1): (1.0, 2.0)}


def test_modelled_impact_charges_only_later_fills():
    g = lambda lag: 1.0 / np.asarray(lag, float)  # noqa: E731
    # A crossing child in two fills at 10, a posted fill at 12, a crossing one at 20.
    fills = ex.parse_fills("10:30:t;10:10:t;12:20:m;20:40:t")
    assert fills[2] == (12, 20, True)
    want = (20 * (1 / 2) + 40 * (1 / 10)) / 100
    assert ex.modelled_impact(fills, g) == pytest.approx(want)
    assert ex.modelled_impact([], g) == 0.0


def test_kernel_reads_the_fitted_propagator():
    g = ex.kernel()
    assert float(g(1)) == pytest.approx(4.667267 * 0.5)
    assert float(g(1000)) > float(g(4000)) > 0


def pairs(x, day="d"):
    return {(day, i): (float(a), float(b)) for i, (a, b) in enumerate(x)}


def test_mean_and_sd_are_those_of_the_single_orders():
    a = np.random.default_rng(3).normal(2, 5, size=(40, 2))
    block = ex.blocks([("d", i) for i in range(40)])
    assert block.max() == 9 and (np.bincount(block) == 4).all()
    m, s, ms, ss = ex.mean_and_sd(a, block, ex.draws(10, 50))
    assert m == pytest.approx(a.mean()) and s == pytest.approx(a.std())
    w = ex.draws(10, 50)[7]
    again = np.concatenate([np.repeat(a[block == b], w[b], axis=0) for b in range(10)])
    assert ms[7] == pytest.approx(again.mean()) and ss[7] == pytest.approx(again.std())


def test_comparison_finds_a_lower_risk_and_a_higher_cost():
    rng = np.random.default_rng(4)
    z = rng.normal(size=(160, 2))
    x = {(f"d{k // 40}", k % 40): (0.5 + 0.7 * u, 0.5 + 0.7 * v) for k, (u, v) in enumerate(z)}
    y = {k: ((u - 0.5) / 0.7, (v - 0.5) / 0.7) for k, (u, v) in x.items()}
    risk, cost = ex.compare(x, y, "sd"), ex.compare(x, y, "mean")
    assert risk["difference_bp"] == pytest.approx(-0.3 * z.std())
    assert risk["interval_bp"][1] < 0 and risk["p"] < 0.001 and risk["days_below_zero"] == 4
    assert cost["interval_bp"][0] > 0 and cost["difference_bp"] > 0
    with pytest.raises(ValueError):
        ex.compare(x, dict(list(y.items())[1:]), "mean")


def test_comparison_of_equal_schedules_rejects_as_often_as_it_should():
    rng = np.random.default_rng(5)
    low = 0
    for _ in range(200):
        z = rng.normal(size=(100, 4))
        low += ex.compare(pairs(z[:, :2]), pairs(z[:, 2:]), "mean")["p"] <= 0.05
    # Binomial(200, 0.05) exceeds 24 with probability 1e-4; few blocks inflate it a little.
    assert low <= 24


@pytest.fixture
def day_files(tmp_path):
    """An hour and a half of a quiet market: 100.0 bid for 100, 100.5 offered for 500, a message
    every two seconds, a sale of 40 at the bid every ten."""
    day = "2026-01-01"
    d0 = ex.day_start_us(day)
    book = ["exchange,symbol,timestamp,local_timestamp,is_snapshot,side,price,amount"]
    trades = ["exchange,symbol,timestamp,local_timestamp,id,side,price,amount"]
    head = "deribit,BTC-PERPETUAL"
    for side, price, size in (("bid", 100.0, 100), ("ask", 100.5, 500)):
        book.append(f"{head},{d0},{d0 + 1},true,{side},{price},{size}")
    for k in range(1, 2750):
        t = d0 + k * 2_000_000
        book.append(f"{head},{t},{t},false,bid,90,0")  # changes nothing
        if k % 5 == 0:
            trades.append(f"{head},{t + 1000},{t + 1000},{k},sell,100.0,40")
    for name, lines in ((l2_name(day), book), (trades_name(day), trades)):
        with gzip.open(tmp_path / name, "wt", encoding="utf-8", newline="\n") as f:
            f.write("\n".join(lines) + "\n")
    return tmp_path, day


def test_a_day_runs_end_to_end(day_files):
    try:
        find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip("sentinel-backtest not built")
    raw, day = day_files
    lines = ex.plan_lines(day, [0, 1], [("TWAP", "post"), ("TWAP", "cross")], {"10%": 6000},
                          np.ones(1440))
    rows = ex.run_day(raw, day, lines, "back", 10_000)
    assert len(rows) == 8 and {r["piece"] for r in rows} == {0, 1}
    half = 0.25 / 100.25 * 1e4
    for r in rows:
        assert r["timing"] == 0 and r["qty"] == 6000 and r["arrival_usd"] == 100.25
        # The offer never changes, so what was taken from it stays taken.
        if r["side"] == "buy":
            assert r["open_share"] > 0
        posted = 1 - r["taker_share"] - r["open_share"]
        if r["child"] == "post" and r["side"] == "buy":
            # Sales of 200 a slot, 100 of them ahead of the order.
            assert 0.4 < posted < 0.6
        else:
            assert posted == pytest.approx(0)
        assert r["shortfall"] == pytest.approx(half * (1 - 2 * posted))
