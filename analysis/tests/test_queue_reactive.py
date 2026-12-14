"""Queue-reactive model of the touch: classification, estimator, simulator, statistics."""

from __future__ import annotations

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.empirical import queue_reactive as q

T0 = 1_780_000_000_000_000  # µs, on a whole second


def book(rows):
    """rows: (receive µs offset, bid ticks, bid size, ask ticks, ask size)."""
    r = np.array(rows, dtype=np.float64)
    lt = (T0 + r[:, 0]).astype(np.int64)
    return pd.DataFrame(
        {
            "local_ts_us": lt,
            "ts_us": (lt // 1000) * 1000,
            "bid_px": r[:, 1] * q.TICK,
            "bid_sz": r[:, 2],
            "ask_px": r[:, 3] * q.TICK,
            "ask_sz": r[:, 4],
            "segment": 0,
        }
    )


def trades(rows):
    """rows: (receive µs offset, side, size)."""
    if not rows:
        return pd.DataFrame({"ts_us": [], "side": [], "size": []})
    lt = np.array([T0 + r[0] for r in rows], dtype=np.int64)
    return pd.DataFrame(
        {
            "ts_us": (lt // 1000) * 1000,
            "side": [r[1] for r in rows],
            "size": [float(r[2]) for r in rows],
        }
    )


def kinds(ch):
    return sorted(zip(ch.e_side.tolist(), ch.e_row.tolist(), ch.kind.tolist()))


def test_classify_each_kind_and_side():
    b = book(
        [
            (0, 100, 50, 101, 40),
            (1_000_000, 100, 70, 101, 40),  # bid +20: insertion
            (2_000_000, 100, 60, 101, 40),  # bid −10 with a sell of 10 at that ms: market
            (3_000_000, 100, 55, 101, 40),  # bid −5, no trade near: cancellation
            (4_000_000, 99, 30, 101, 40),  # bid price down: depletion (cancel), 1 tick
            (5_000_000, 99, 30, 101, 25),  # ask −15 with a buy of 15: market
            (6_000_000, 99, 30, 103, 80),  # ask price up 2: depletion by a buy of 25
            (7_000_000, 100, 9, 103, 80),  # bid up inside the spread
            (8_000_000, 100, 9, 102, 4),  # ask down inside the spread
        ]
    )
    ev = trades([(2_000_100, "sell", 10), (5_000_200, "buy", 15), (6_000_300, "buy", 25)])
    ch = q.classify(b, ev)
    assert kinds(ch) == [
        (0, 1, q.K_L),
        (0, 2, q.K_M),
        (0, 3, q.K_C),
        (0, 4, q.K_DEP_C),
        (0, 7, q.K_IN),
        (1, 5, q.K_M),
        (1, 6, q.K_DEP_M),
        (1, 8, q.K_IN),
    ]
    by = {(s, r): i for i, (s, r) in enumerate(zip(ch.e_side, ch.e_row))}
    assert ch.e_dq[by[(0, 1)]] == 20 and ch.e_dq[by[(0, 2)]] == 10
    assert ch.e_move[by[(0, 4)]] == 1 and ch.e_new[by[(0, 4)]] == 30
    assert ch.e_move[by[(1, 6)]] == 2 and ch.e_new[by[(1, 6)]] == 80
    assert ch.e_move[by[(1, 8)]] == 1 and ch.e_new[by[(1, 8)]] == 4
    # the opposite size and the spread are those before the change
    assert ch.e_opp[by[(1, 5)]] == 30 and ch.e_spread[by[(0, 7)]] == 4


def test_market_needs_the_hitting_side_and_enough_size():
    b = book([(0, 100, 50, 101, 40), (1_000_000, 100, 40, 101, 40)])
    # a buy cannot hit the bid; a sell smaller than the decrease is not a match
    for ev in (trades([(1_000_000, "buy", 10)]), trades([(1_000_000, "sell", 5)])):
        ch = q.classify(b, ev, ambiguous_as=q.M)
        assert ch.kind.tolist() == [q.K_C if ev["side"][0] == "buy" else q.K_M]
    ch = q.classify(b, trades([(1_000_000, "sell", 5)]))
    assert ch.kind.tolist() == [q.K_C] and ch.e_ambiguous.tolist() == [True]
    assert q.classify(b, trades([(1_000_000, "sell", 10)])).kind.tolist() == [q.K_M]


def test_ambiguous_rule_window():
    b = book([(0, 100, 50, 101, 40), (1_000_000, 100, 40, 101, 40)])
    near = trades([(1_015_000, "sell", 10)])  # 15 ms away, other millisecond
    far = trades([(1_025_000, "sell", 10)])  # 25 ms away
    assert q.classify(b, near, ambiguous_as=q.M).kind.tolist() == [q.K_M]
    assert q.classify(b, near).kind.tolist() == [q.K_C]
    assert q.classify(b, near).e_ambiguous.tolist() == [True]
    assert q.classify(b, far).kind.tolist() == [q.K_C]
    assert q.classify(b, far).e_ambiguous.tolist() == [False]


def test_time_in_state_is_the_earlier_rows_and_segments_are_cut():
    b = book([(0, 100, 50, 101, 40), (3_000_000, 100, 60, 101, 40), (4_000_000, 100, 60, 103, 40)])
    b.loc[2, "segment"] = 1
    ch = q.classify(b, trades([]))
    # one interval per side inside segment 0, with the first row's state
    assert ch.dt.tolist() == [3_000_000.0, 3_000_000.0]
    assert ch.q.tolist() == [50, 40] and ch.q_opp.tolist() == [40, 50]
    assert ch.spread_time == {1: 3_000_000.0}
    assert kinds(ch) == [(0, 1, q.K_L)]


def test_average_event_size_excludes_depletions_and_inside():
    b = book(
        [
            (0, 100, 50, 101, 40),
            (1_000_000, 100, 70, 101, 40),  # L 20
            (2_000_000, 100, 60, 101, 40),  # C 10
            (3_000_000, 99, 900, 101, 40),  # depletion: not an event size
            (4_000_000, 99, 900, 101, 46),  # ask L 6
        ]
    )
    ch = q.classify(b, trades([]))
    assert q.average_event_size(ch) == pytest.approx(12.0)
    assert q.aes_sums(ch) == (36.0, 3)


def test_units_ceiling():
    assert q.units([1, 10, 10.0000000001, 11, 0.5], 10).tolist() == [1, 1, 1, 2, 1]


def test_estimator_counts_over_time_by_cell():
    # Bid at 5 units for 2 s, then 6 units; opposite 1 unit (regime small).
    b = book(
        [
            (0, 100, 50, 101, 10),
            (2_000_000, 100, 60, 101, 10),  # L at n = 5
            (3_000_000, 100, 50, 101, 10),  # C at n = 6
            (7_000_000, 100, 50, 101, 10),
        ]
    )
    ch = q.classify(b, trades([]))
    m = q.estimate(ch, aes=10.0, thresholds=(2, 4))
    # time: bid side at 5 units 2 + 4 = 6 s, at 6 units 1 s; ask side at 1 unit 7 s
    assert m.time_s[5, 0, 0] == pytest.approx(6.0)
    assert m.time_s[6, 0, 0] == pytest.approx(1.0)
    assert m.time_s[1, 2, 0] == pytest.approx(7.0)  # ask: opposite 5–6 units → large
    assert m.count[q.L, 5, 0, 0] == 1 and m.count[q.C, 6, 0, 0] == 1
    assert m.lam[q.L, 5, 0, 0] == pytest.approx(1 / 6)


def test_regime_and_thresholds():
    assert q.regime(np.array([1, 3, 4, 5, 9]), 3, 5).tolist() == [0, 0, 1, 1, 2]
    hist = np.zeros(q.OPP_CAP + 1)
    hist[[2, 5, 9]] = [1.0, 1.0, 1.0]
    assert q.thresholds_from(hist) == (2.0, 5.0)


def test_back_off_to_the_lower_n():
    lam = np.zeros((3, q.NMAX + 1, 3, 2))
    t = np.zeros((q.NMAX + 1, 3, 2))
    lam[:, 3, 0, 0], t[3, 0, 0] = 1.0, 100.0
    lam[:, 5, 0, 0], t[5, 0, 0] = 2.0, 100.0
    lam[:, 4, 0, 0], t[4, 0, 0] = 9.0, 10.0  # too little time
    lam[:, 1, 0, 0], t[1, 0, 0] = 7.0, 1.0  # too little, nothing lower
    out = q.back_off(lam, t)
    assert out[0, 4, 0, 0] == 1.0 and out[0, 6, 0, 0] == 2.0 and out[0, 50, 0, 0] == 2.0
    assert out[0, 1, 0, 0] == 1.0 and out[0, 3, 0, 0] == 1.0


def tiny_model(lam_l=5.0, lam_c=4.0, lam_m=1.0):
    lam = np.zeros((3, q.NMAX + 1, 3, 2))
    lam[q.L, 1:] = lam_l
    lam[q.C, 1:] = lam_c
    lam[q.M, 1:] = lam_m
    return q.Model(
        aes=10.0,
        small=3,
        usual=6,
        lam=lam,
        count=np.zeros_like(lam),
        time_s=np.zeros((q.NMAX + 1, 3, 2)),
        inside_rate=np.full(len(q.SPREAD_BINS), 50.0),
        depletion=np.array([[2, 3]]),
        inside=np.array([[0, 1, 4], [1, 1, 4], [2, 1, 4], [3, 1, 4]]),
        sizes=[np.array([1]), np.array([1]), np.array([1])],
    )


def test_simulator_is_seeded_and_moves_the_price_on_depletion():
    m = tiny_model()
    seg = q.Segment(0, T0, T0 + 600 * q.US, 100, 101, 2, 2)
    a = q.simulate_segment(m, seg, [1, 2])
    b = q.simulate_segment(m, seg, [1, 2])
    c = q.simulate_segment(m, seg, [1, 3])
    assert a == b and a != c
    rows, trs = a
    r = np.array([x[:5] for x in rows])
    # unit jumps: the touch size changes by one unit unless the price changes
    same_bid = r[1:, 1] == r[:-1, 1]
    assert set(np.abs(np.diff(r[:, 2]))[same_bid]) <= {0, 1}
    # a bid depletion moves the bid down by 2 ticks to 3 units
    dep = np.nonzero(np.diff(r[:, 1]) < 0)[0]
    assert len(dep) > 0
    assert (np.diff(r[:, 1])[dep] == -2).all() and (r[dep + 1, 2] == 3).all()
    assert (r[:, 3] > r[:, 1]).all()
    assert len(trs) > 0 and {t[1] for t in trs} == {"buy", "sell"}


def test_simulated_output_classifies_to_its_true_kinds():
    m = tiny_model()
    seg = q.Segment(3, T0, T0 + 1800 * q.US, 100, 101, 2, 2)
    bk, ev = q.frames(*q.simulate_segment(m, seg, [7]), 3, m.aes)
    ch = q.classify(bk, ev)
    acc = q.classification_accuracy(bk, ch)
    assert acc["correct_share"] > 0.97 and acc["unmatched_classified"] == 0


def _rates(m, seed, hours, ambiguous_as):
    seg = q.Segment(0, T0, T0 + hours * 3600 * q.US, 100, 101, 2, 2)
    bk, ev = q.frames(*q.simulate_segment(m, seg, [seed]), 0, m.aes)
    ch = q.classify(bk, ev, ambiguous_as)
    est = q.estimate(ch, aes=m.aes, thresholds=(m.small, m.usual))
    out = []
    for x in (q.L, q.C, q.M):
        cells = est.count[x] >= 1000
        out.append(est.count[x][cells].sum() / est.time_s[cells].sum())
    return out, ch


def test_recovery_of_known_rates():
    m = tiny_model(6.0, 4.0, 2.0)
    (lam_l, lam_c, lam_m), ch = _rates(m, 11, 4, q.C)
    assert lam_l == pytest.approx(6.0, rel=0.02)
    assert lam_c == pytest.approx(4.0, rel=0.02)
    assert lam_m == pytest.approx(2.0, rel=0.03)
    assert q.average_event_size(ch) == pytest.approx(m.aes)


def test_ambiguous_as_market_biases_cancellations_by_the_window():
    # A cancellation within 20 ms of a same-side market order is taken as a market
    # order: the cancellation rate is scaled by exp(−λ_M · 0.04 s).
    m = tiny_model(6.0, 4.0, 2.0)
    (_, lam_c, _), _ = _rates(m, 11, 4, q.M)
    assert lam_c == pytest.approx(4.0 * np.exp(-2.0 * 0.04), rel=0.02)


def test_statistics_on_a_hand_made_book():
    rows = []
    for k in range(3600):  # one hour, one row a second, mid steps +1 tick every 2 s
        bid = 100 + k // 2
        rows.append((k * 1_000_000, bid, 10 if k % 2 else 30, bid + (2 if k % 10 == 0 else 1), 20))
    b = book(rows)
    ev = trades([])
    st = q.statistics([q.day_stats(b, ev)], boot=20)
    # spread of 2 ticks in one row of ten
    assert st["wide_spread_share"] == pytest.approx(0.1, abs=0.002)
    # touch sizes 10, 30 (bid) and 20 (ask), equal time: median 20
    assert st["size_median"] == pytest.approx(20, rel=0.01)
    assert sum(st["size_distribution"]) == pytest.approx(1.0)
    # time shares: 10 a quarter, 20 a half, 30 a quarter; 10 / 20 = 0.5 is in the third
    # bin [0.5, 1), 20 / 20 = 1 and 30 / 20 = 1.5 in the fourth [1, 2)
    assert st["size_distribution"][2] == pytest.approx(0.25, abs=0.01)
    assert st["size_distribution"][3] == pytest.approx(0.75, abs=0.01)
    assert st["rv_60s"] > 0


def test_criteria_boundaries():
    base = {
        "size_distribution": [0.2, 0.2, 0.2, 0.2, 0.1, 0.1],
        "wide_spread_share": 0.01,
        "ofi_r2_1s": 0.40,
        "rv_1s": 100.0,
        "rv_60s": 120.0,
        "response_1": 2.0,
        "sign_autocorrelation_10": 0.2,
    }
    ok = dict(base, wide_spread_share=0.02, ofi_r2_1s=0.305, rv_1s=50.0, rv_60s=240.0, response_1=1.35)
    c = q.criteria(ok, base, base)
    assert c["all_pass"] and c["size_tv_limit"] == pytest.approx(0.10)
    bad = dict(ok, wide_spread_share=0.0049, ofi_r2_1s=0.29, rv_60s=241.0, response_1=1.33)
    c = q.criteria(bad, base, base)
    assert not c["wide_spread_pass"] and not c["ofi_r2_pass"]
    assert not c["rv_pass"] and not c["response_pass"] and c["passed"] == 1
    shifted = dict(ok, size_distribution=[0.31, 0.2, 0.2, 0.09, 0.1, 0.1])  # TV 0.11
    assert not q.criteria(shifted, base, base)["size_distribution_pass"]


def test_poisson_interval():
    lo, hi = q.poisson_ci(np.array([0, 100]), np.array([10.0, 10.0]))
    assert lo[0] == 0 and hi[0] == pytest.approx(0.3689, abs=1e-3)
    assert lo[1] < 10 < hi[1]


def test_agent_intervals_pair_each_change_with_its_own_flow():
    # ofi[j] is the flow after sample j - 1 up to sample j: with per = 2 the change from
    # sample 0 to 2 pairs with ofi[1] + ofi[2], from 2 to 4 with ofi[3] + ofi[4].
    mids = np.array([0.0, 1.0, 3.0, 3.0, 2.0, 9.0])
    ofi = np.array([100.0, 1.0, 2.0, 3.0, -7.0, 50.0])
    dp, x = q.agent_intervals(mids, ofi, per=2)
    assert dp.tolist() == [3.0, -1.0]
    assert x.tolist() == [3.0, -4.0]
