"""The touch model with observed jumps: states and outcomes by hand, reflection, fallback,
simulation against known rates, and windows that never hold the day they are used for."""

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.empirical import queue_reactive as qr
from sentinel_analysis.empirical import touch_transitions as tt

S = 1_000_000


def book(rows):
    """Rows (seconds, bid ticks, bid size, ask ticks, ask size) of one segment."""
    r = np.array(rows, dtype=np.float64)
    us = np.rint(r[:, 0] * S).astype(np.int64)
    return pd.DataFrame({"local_ts_us": us, "ts_us": us, "bid_px": r[:, 1] * tt.TICK,
                         "bid_sz": r[:, 2], "ask_px": r[:, 3] * tt.TICK, "ask_sz": r[:, 4],
                         "segment": 0})


def orders(rows):
    return pd.DataFrame(rows, columns=["ts_us", "side", "size"])


NO_ORDERS = orders([])


def mirror(b):
    """The same book seen from the other side (prices around 0)."""
    return b.assign(bid_px=-b["ask_px"], bid_sz=b["ask_sz"], ask_px=-b["bid_px"],
                    ask_sz=b["bid_sz"])


ROWS = [
    (0, 100, 50, 101, 40),
    (1, 99, 30, 101, 40),  # the bid leaves: the first mid move, down
    (1.5, 99, 30, 100, 20),  # the ask follows into the spread: down
    (4, 99, 45, 100, 20),  # insertion of 15, the last move 2.5 s old
    (4.5, 99, 45, 100, 5),  # the ask falls to a quarter
    (5, 102, 7, 103, 8),  # both quotes rise by 3
]


def test_states_and_outcomes_by_hand():
    ev = orders([(4_500_000, "buy", 15.0), (5_000_000, "buy", 9.0)])
    tr = tt.transitions(book(ROWS), ev)
    # Nothing is counted before the first mid move of the segment.
    assert tr.outcome.tolist() == [
        [0, 1.0, 1.0, 20, 0, 0],  # the whole room of the spread of 2
        [0, 0, -15, 1.0, 0, 0],
        [0, 0, 1.0, 0.25, 0, 1.0],
        [3, -3, 7, 8, 0, 9 / 5],
    ]
    assert tr.e_spread.tolist() == [2, 1, 1, 1]
    # Down and recent, then down and old.
    assert tr.e_memory.tolist() == [1, 0, 0, 0]
    # 1.5 s of recent time (0.5 s, then 1 s after the second move) and the rest old.
    recent = tr.t_memory == 1
    assert tr.t_seconds[recent].sum() == pytest.approx(1.5)
    assert tr.t_seconds[~recent].sum() == pytest.approx(2.5)
    assert tr.matched == 2


def test_an_order_belongs_to_its_first_row_only():
    rows = [(0, 100, 9, 101, 9), (1, 99, 9, 101, 9), (2, 99, 6, 101, 9), (2, 99, 4, 101, 9)]
    tr = tt.transitions(book(rows), orders([(2_000_000, "sell", 5.0)]))
    assert tr.outcome[:, tt.HIT_OWN].tolist() == [5.0 / 3.0, 0.0]
    small = tt.transitions(book(rows), orders([(2_000_000, "sell", 1.0)]))
    assert small.matched == 0


def test_simulated_orders_cover_what_they_removed():
    # A quarter of any queue leaves with an order 1.5 times that quantity.
    m = constant_model(2.0, 0.5, [0, 0, 0.75, -9, 1.5, 0], [-1, 1, 3000, 4000, 1.0, 0])
    b, e = tt.simulate_day(m, [tt.Start(0, 0, 500 * S, 10_000, 10_001, 50.0, 60.0)], [4])
    quiet = (e["side"] == "sell") & (e["size"] < 0.9 * e["pre_bid_sz"])
    quiet &= e["pre_bid_sz"] > 2  # a queue never falls below 1
    assert quiet.sum() > 300
    assert np.allclose(e["size"][quiet], 1.5 * 0.25 * e["pre_bid_sz"][quiet])
    assert tt.transitions(b, e).matched >= 0.98 * (len(e) - 5)


def test_segments_do_not_share_memory():
    b = pd.concat([book(ROWS[:3]), book([(9, 80, 1, 81, 1), (9.5, 80, 2, 81, 1)]).assign(segment=1)])
    assert len(tt.transitions(b, NO_ORDERS).outcome) == 1


def test_a_mirrored_book_gives_the_same_tally():
    b = book(ROWS)
    a = tt.tally(tt.transitions(b, orders([(5_000_000, "buy", 9.0)])), 20.0)
    m = tt.tally(tt.transitions(mirror(b), orders([(5_000_000, "sell", 9.0)])), 20.0)
    assert np.allclose(a.time_s, m.time_s)
    assert np.array_equal(a.count, m.count)
    for k in (tt.QUIET, tt.MOVE):
        for x, y in zip(a.outcomes[k], m.outcomes[k]):
            assert sorted(map(tuple, x)) == sorted(map(tuple, y))
    assert a.time_s.sum() == pytest.approx(2 * 4.0)
    assert a.count.sum() == 8
    # The kinds are kept apart.
    for x in a.outcomes[tt.QUIET]:
        assert not np.any(x[:, :2])
    assert all(np.all(np.any(x[:, :2] != 0, axis=1)) for x in a.outcomes[tt.MOVE])


def test_codes_invert_for_the_same_state_and_scale_for_others():
    for before, after in ((10.0, 25.0), (10.0, 4.0), (10.0, 10.0)):
        code = float(tt.size_code(0, before, after))
        assert tt.size_after(0, before, code) == pytest.approx(after)
    assert tt.size_after(0, 1000.0, float(tt.size_code(0, 10.0, 25.0))) == 1015.0
    assert tt.size_after(0, 1000.0, float(tt.size_code(0, 10.0, 4.0))) == pytest.approx(400.0)
    assert tt.size_after(-2, 1000.0, float(tt.size_code(-2, 10.0, 4.0))) == 4.0
    assert tt.price_change(float(tt.price_code(3, 0, 7)), 0, 7) == 3
    assert tt.price_change(0.5, 0, 21) == 10
    assert tt.price_change(0.01, 0, 5) == 1
    assert tt.price_change(float(tt.price_code(3, -3, 1)), -3, 1) == 3
    assert tt.price_change(float(tt.price_code(-4, 0, 1)), 0, 1) == -4


def empty_tally():
    none = np.zeros((0, 6))
    return tt.Tally(np.zeros(tt.CELLS), np.zeros((2, tt.CELLS)),
                    [[none] * tt.CELLS, [none] * tt.CELLS])


def fill(t, cell, seconds, quiet, move=0):
    c = int(np.ravel_multi_index(cell, tt.SHAPE))
    t.time_s[c] = seconds
    t.count[:, c] = quiet, move
    t.outcomes[0][c] = np.full((quiet, 6), float(c))
    t.outcomes[1][c] = np.full((move, 6), -float(c))
    return c


def test_rare_states_fall_back_and_keep_their_memory_longest():
    t = empty_tally()
    often = fill(t, (2, 2, 0, 1), 100.0, 50)
    brief = fill(t, (2, 3, 0, 1), 0.5, 90, 30)  # brief but with 120 changes
    rare = fill(t, (2, 4, 0, 1), 1.0, 3)
    other = fill(t, (2, 4, 0, 0), 100.0, 500)  # another memory
    m = tt.model_from(t, 1.0)
    assert m.level[[often, brief, rare, other]].tolist() == [0, 0, 1, 0]
    assert m.rate[0, often] == 0.5 and m.rate[1, brief] == 60.0
    # Own size, spread and memory kept: the three states with memory 1.
    assert m.rate[0, rare] == pytest.approx(143 / 101.5)
    assert set(np.unique(m.outcomes[0][rare])) == {often, brief, rare}
    far = int(np.ravel_multi_index((5, 5, 0, 1), tt.SHAPE))
    assert m.level[far] == 2 and m.rate[0, far] == m.rate[0, rare]
    unseen = int(np.ravel_multi_index((2, 2, 0, 3), tt.SHAPE))
    assert m.level[unseen] == 3


def test_merge_weighs_the_days_by_their_counts():
    a, b = empty_tally(), empty_tally()
    c = fill(a, (1, 1, 0, 0), 10.0, 1000)
    fill(b, (1, 1, 0, 0), 30.0, 3000)
    a.outcomes[0][c], b.outcomes[0][c] = np.zeros((500, 6)), np.ones((500, 6))
    m = tt.merge([a, b], seed=1, reservoir=2000)
    assert m.time_s[c] == 40.0 and m.count[0, c] == 4000
    assert len(m.outcomes[0][c]) == 2000
    assert m.outcomes[0][c].mean() == pytest.approx(0.75, abs=0.05)


def constant_model(quiet, move, quiet_outcome, move_outcome):
    """Rates and outcomes that depend on the memory's sign only."""
    sign_up = np.arange(tt.CELLS) % 4 >= 2
    rate = np.vstack([np.full(tt.CELLS, quiet), np.full(tt.CELLS, move)])
    down = np.array([move_outcome], dtype=float)
    up = tt.reflect_outcomes(down)
    return tt.Model(50.0, rate, [[np.array([quiet_outcome], dtype=float)] * tt.CELLS,
                                 [up if s else down for s in sign_up]],
                    np.zeros(tt.CELLS, dtype=int))


def test_simulation_has_the_stated_rates_and_keeps_the_direction():
    # Both quotes move one tick in the direction of the last move: the price never turns.
    m = constant_model(3.0, 0.5, [0, 0, -5, 1, 0, 0], [-1, 1, 30, 40, 2, 0])
    seg = tt.Start(7, 0, 4000 * S, 10_000, 10_001, 50.0, 60.0)
    b, e = tt.simulate_day(m, [seg], [1])
    steps = np.diff(b["bid_px"]) / tt.TICK
    moves = steps[steps != 0]
    assert len(set(moves)) == 1 and abs(moves[0]) == 1
    assert len(moves) == pytest.approx(2000, abs=5 * 2000**0.5)
    assert len(b) - 1 - len(moves) == pytest.approx(12_000, abs=5 * 12_000**0.5)
    assert np.allclose(b["ask_px"] - b["bid_px"], tt.TICK)
    assert len(e) == len(moves) and np.array_equal(
        e["size"], 2 * e["pre_bid_sz" if moves[0] < 0 else "pre_ask_sz"])
    assert set(e["side"]) == ({"sell"} if moves[0] < 0 else {"buy"})
    again, _ = tt.simulate_day(m, [seg], [1])
    pd.testing.assert_frame_equal(b, again)


def test_simulation_changes_state_when_a_move_stops_being_recent():
    # Quiet changes happen only while the last move is recent (1 s after each move).
    m = constant_model(0.0, 0.2, [0, 0, -5, 1, 0, 0], [-1, 1, 30, 40, 0, 0])
    m.rate[tt.QUIET] = np.where(np.arange(tt.CELLS) % 2 == 1, 50.0, 0.0)
    b, _ = tt.simulate_day(m, [tt.Start(0, 0, 5000 * S, 10_000, 10_001, 50.0, 60.0)], [2])
    t = b["local_ts_us"].to_numpy()
    moved = np.r_[False, np.diff(b["bid_px"]) != 0]
    last = np.maximum.accumulate(np.where(moved, t, -1))
    quiet = ~moved & (np.arange(len(t)) > 0)
    assert quiet.sum() > 10_000
    assert np.all(t[quiet] - last[quiet] <= S) and np.all(last[quiet] >= 0)
    # Estimated back from the rows, the recent rate is the true one.
    ta = tt.tally(tt.transitions(b, NO_ORDERS), 50.0)
    odd = np.arange(tt.CELLS) % 2 == 1
    assert ta.count[0][~odd].sum() == 0
    assert ta.count[0][odd].sum() / ta.time_s[odd].sum() == pytest.approx(50.0, rel=0.03)
    assert ta.count[1].sum() / ta.time_s.sum() == pytest.approx(0.2, rel=0.2)


def test_windows_end_before_the_day():
    days = list("abcdef")
    assert tt.window_before("d", 2, days) == ["b", "c"]
    assert tt.window_before("b", 5, days) == ["a"]
    for d in tt.TEST_DAYS:
        for w in tt.WINDOWS:
            win = tt.window_before(d, w)
            assert len(win) == w and max(win) < d


def test_the_window_with_the_nearest_past_is_chosen_on_the_training_days(monkeypatch):
    level = {"a": 1.0, "b": 2.0, "c": 4.0, "d": 8.0}  # a trend: the last day is nearest

    def fake(days, boot):
        v = float(np.mean(days))
        return {"rv_1s": v, "rv_60s": v, "wide_spread_share": v}

    monkeypatch.setattr(qr, "statistics", fake)
    w, loss = tt.choose_window(level, days=list("abcd"), windows=(1, 2, 3))
    assert w == 1 and loss[1] < loss[2] < loss[3]
    flat = {k: 1.0 for k in level}
    assert tt.choose_window(flat, days=list("abcd"), windows=(1, 2, 3))[0] == 3


def test_unseen_days_are_disjoint_and_keep_the_earlier_seeds():
    assert not set(tt.UNSEEN_DAYS) & set(tt.ALL_DAYS)
    assert [tt.day_seed(d) for d in tt.ALL_DAYS] == list(range(12))
    assert len({tt.day_seed(d) for d in tt.CALENDAR}) == 18


def test_unseen_windows_hold_the_three_days_before():
    w = tt.window_before("2026-12-01", tt.UNSEEN_WINDOW, tt.CALENDAR)
    assert w == ["2026-09-01", "2026-10-01", "2026-11-01"]
    w = tt.window_before("2025-10-01", tt.UNSEEN_WINDOW, tt.CALENDAR)
    assert w == ["2025-07-01", "2025-08-01", "2025-09-01"]


def test_a_fixed_size_limit_replaces_the_computed_one():
    s = {"size_distribution": [0.5, 0.5], "wide_spread_share": 0.1, "ofi_r2_1s": 0.2,
         "rv_1s": 1.0, "rv_60s": 1.0, "response_1": 1.0}
    other = {**s, "size_distribution": [0.38, 0.62]}
    assert qr.criteria(s, other, other)["size_tv_limit"] == 0.10
    assert not qr.criteria(s, other, other)["all_pass"]
    c = qr.criteria(s, other, other, 0.137273)
    assert c["size_tv_limit"] == 0.137273 and c["all_pass"]


def test_unseen_study_reads_each_day_from_its_own_folder(monkeypatch):
    read, judged = [], []

    class Pool:
        def __enter__(self):
            return self

        def __exit__(self, *_):
            return False

        map = staticmethod(map)

    monkeypatch.setattr(qr, "_pool", lambda _: Pool())
    monkeypatch.setattr(tt, "_stats_job", lambda a: read.append(a) or a[1])
    monkeypatch.setattr(qr, "statistics", lambda days, boot=0: list(days))
    monkeypatch.setattr(tt, "point_statistics", lambda day: day)
    monkeypatch.setattr(tt, "_sim_job", lambda a: (f"simulated {a[2]} from {a[0]} in {a[1]}", 1))
    monkeypatch.setattr(qr, "criteria", lambda s, d, t, lim: judged.append((s, d, t, lim)))

    class M:
        median, level = 1.0, np.zeros(1, int)

        def __init__(self, days):
            self.days = days

        def __repr__(self):
            return "+".join(x[2:7] for x in self.days)

    monkeypatch.setattr(tt, "estimate", lambda where, days, stats, ex: M(days))
    out = tt.analyse_unseen("old", "new", 1, log=lambda *_: None)
    assert dict((d, f) for f, d in read)["2025-07-01"] == "new"
    assert dict((d, f) for f, d in read)["2026-09-01"] == "old"
    assert "2026-06-01" not in {d for _, d in read}
    assert out["models"]["fixed"]["days"] == tt.UNSEEN_DAYS
    assert out["models"]["walk_forward"]["days"] == ["2025-10-01", "2025-11-01", "2026-12-01"]
    train = "25-12+26-01+26-02+26-03+26-04+26-05"
    assert judged[0][0][0] == f"simulated 2025-07-01 from {train} in new"
    assert judged[1][0] == [
        "simulated 2025-10-01 from 25-07+25-08+25-09 in new",
        "simulated 2025-11-01 from 25-08+25-09+25-10 in new",
        "simulated 2026-12-01 from 26-09+26-10+26-11 in new",
    ]
    assert judged[1][1] == ["2025-10-01", "2025-11-01", "2026-12-01"]
    assert all(j[2] == tt.TRAIN_DAYS and j[3] == 0.137273 for j in judged)


def test_one_day_has_statistics_but_no_intervals(monkeypatch):
    monkeypatch.setattr(qr, "statistics", lambda days, boot: {"rv_1s": days[0], "rv_1s_ci": [1, 2]})
    assert tt.point_statistics(3.0) == {"rv_1s": 3.0}
