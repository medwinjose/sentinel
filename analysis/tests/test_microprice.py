"""Checks of the micro-price estimator and the prediction comparison on
hand-computed and simulated data with known answers."""

import numpy as np
import pandas as pd

from sentinel_analysis.empirical.microprice import (
    K,
    bucket_edges,
    buckets,
    compare,
    estimate,
    eval_starts,
    horizon_table,
    mirror,
    states,
    transitions,
)
from sentinel_analysis.empirical.microstructure import US, Touch, state_index


def test_hand_computed_single_state():
    # M1: P(stay) = 0.5, P(+1) = 0.3, P(−1) = 0.2, always back to state 0.
    dm = np.array([0.0] * 5 + [1.0] * 3 + [-1.0] * 2)
    x = np.zeros(10, dtype=int)
    mp = estimate(x, x.copy(), dm, n_imb=1, n_spread=1, symmetrise=False)
    assert abs(mp.g1[0] - 0.2) < 1e-12
    assert abs(mp.b[0, 0] - 1.0) < 1e-12
    assert abs(mp.g_star[0] - 1.2) < 1e-12
    assert mp.adjustment(np.array([-1, 0])).tolist() == [0.0, mp.g_star[0]]


def test_symmetrised_estimate_is_antisymmetric():
    # M2
    rng = np.random.default_rng(1)
    n_imb, n_spread, n = 4, 2, 5000
    x = rng.integers(0, n_imb * n_spread, n)
    x_next = rng.integers(-1, n_imb * n_spread, n)
    dm = rng.choice(np.array([0.0, 0.0, 0.0, -1.0, -0.5, 0.5, 1.0]), n)
    # a lean, so the unsymmetrised estimate is not antisymmetric
    dm = np.where((x % n_imb == 3) & (dm == 0) & (rng.random(n) < 0.3), 0.5, dm)
    mp = estimate(x, x_next, dm, n_imb, n_spread)
    for s in range(n_spread):
        for b in range(n_imb):
            i, j = s * n_imb + b, s * n_imb + n_imb - 1 - b
            assert abs(mp.g_star[i] + mp.g_star[j]) < 1e-12
    raw = estimate(x, x_next, dm, n_imb, n_spread, symmetrise=False)
    assert abs(raw.g_star[3] + raw.g_star[0]) > 0.01


def test_mirror_keeps_the_spread():
    assert mirror(np.array([0, 3, 4, 7, -1]), 4).tolist() == [3, 0, 7, 4, -1]


def _true_g_star(p_stay, p_move, terms=6):
    """G* from the true probabilities, written out separately: p_stay[i, j],
    p_move[i, k, j]."""
    n = p_stay.shape[0]
    r1 = p_move.sum(axis=2)
    r2 = p_move.sum(axis=1)
    inv = np.linalg.inv(np.eye(n) - p_stay)
    g1 = inv @ (r1 @ K)
    b = inv @ r2
    out, term = np.zeros(n), g1
    for _ in range(terms):
        out, term = out + term, b @ term
    return out


def test_recovers_a_known_chain():
    # 3 buckets × 2 spreads. Over 20 runs of 200 000 transitions the error of
    # G* had a standard deviation of 0.023 ticks per state; with 2 000 000
    # transitions it is about 0.007, so 0.025 is about 3.4 standard
    # deviations.
    rng = np.random.default_rng(7)
    n = 6
    p_stay = rng.dirichlet(np.ones(n), n) * 0.8
    p_move = rng.dirichlet(np.ones(len(K) * n), n).reshape(n, len(K), n) * 0.2
    outcomes = np.concatenate([p_stay, p_move.reshape(n, -1)], axis=1)
    cum = np.cumsum(outcomes, axis=1)
    m = 2_000_000
    x = np.zeros(m, dtype=int)
    xn = np.zeros(m, dtype=int)
    dm = np.zeros(m)
    u = rng.random(m)
    cur = 0
    for t in range(m):
        o = min(
            int(np.searchsorted(cum[cur], u[t] * cum[cur, -1])), outcomes.shape[1] - 1
        )
        x[t] = cur
        if o < n:
            nxt, d = o, 0.0
        else:
            k, nxt = divmod(o - n, n)
            d = K[k]
        xn[t], dm[t] = nxt, d
        cur = nxt
    mp = estimate(x, xn, dm, n_imb=3, n_spread=2, symmetrise=False)
    truth = _true_g_star(p_stay, p_move)
    assert np.max(np.abs(mp.g_star - truth)) <= 0.025, (mp.g_star, truth)


def test_transitions_stay_in_segments_and_drop_large_moves():
    edges = np.array([0.5])
    t = Touch(
        ts=np.arange(6, dtype=np.int64),
        bp=np.array([10.0, 10.0, 11.0, 12.5, 14.0, 13.0]),
        bq=np.ones(6),
        ap=np.array([11.0, 11.0, 12.0, 13.5, 15.0, 14.0]),
        aq=np.ones(6),
        seg=np.array([0, 0, 0, 0, 1, 1]),
    )
    tr = transitions(t, edges, n_spread=1)
    # rows 0→1 (0), 1→2 (+1); 2→3 is a 1.5-tick move (dropped); 3→4 crosses
    # a segment; 4→5 (−1).
    assert tr.dm.tolist() == [0.0, 1.0, -1.0]
    assert tr.n_rows_in_state == 4
    assert tr.n_dropped_large_move == 1


def test_states_outside_the_space():
    t = Touch(
        ts=np.arange(3, dtype=np.int64),
        bp=np.array([10.0, 10.0, 10.0]),
        bq=np.array([3.0, 1.0, 1.0]),
        ap=np.array([11.0, 12.0, 13.0]),
        aq=np.array([1.0, 3.0, 1.0]),
        seg=np.zeros(3, dtype=int),
    )
    edges = bucket_edges(np.array([0.25, 0.75]), n_imb=2)
    assert edges.tolist() == [0.5]
    assert states(t, edges, n_spread=2).tolist() == [1, 2, -1]
    assert buckets(np.array([0.2, 0.5, 0.8]), edges).tolist() == [0, 1, 1]


def _two_segments():
    ts = np.concatenate(
        [np.arange(0, 100 * US, US // 4), np.arange(130 * US, 200 * US, US // 4)]
    )
    n = len(ts)
    seg = (ts >= 130 * US).astype(int)
    bp = np.full(n, 100.0) + (np.arange(n) % 7 == 0)
    return Touch(ts, bp, np.ones(n), bp + 1, np.ones(n), seg)


def test_eval_starts_respect_segments():
    # M4
    t = _two_segments()
    for h in (1, 10):
        s = eval_starts(t, h)
        assert len(s) > 0
        assert np.all(s % US == 0)
        i_lag = state_index(t, s - h * US)
        i1 = state_index(t, s + h * US)
        assert np.all(i_lag >= 0)
        assert np.all(t.seg[i_lag] == t.seg[i1])
        assert np.all(t.ts[i_lag] < s - h * US)
        bounds = {0: (0, 100 * US - US // 4), 1: (130 * US, 200 * US - US // 4)}
        for si, ss in zip(t.seg[i_lag], s):
            first, last = bounds[si]
            assert first < ss - h * US and ss + h * US <= last
    s = eval_starts(t, 10)
    # the first possible start of each segment is included
    assert 11 * US in s and 141 * US in s and 140 * US not in s


def _imbalance_stream(n, rng, seg0=0):
    """Rows every 100 ms, spread 1 tick; the next row moves the mid by one
    tick with probability 0.05, up with probability I; the sizes are drawn
    afresh after each move and kept until the next."""
    move = rng.random(n) < 0.05
    regime = np.concatenate([[0], np.cumsum(move[:-1])])
    bq = rng.integers(1, 100, n).astype(float)[regime]
    aq = rng.integers(1, 100, n).astype(float)[regime]
    imb = bq / (bq + aq)
    up = rng.random(n) < imb
    step = np.where(move, np.where(up, 1.0, -1.0), 0.0)
    bp = 1000.0 + np.concatenate([[0.0], np.cumsum(step[:-1])])
    ts = seg0 * 10**12 + np.arange(n, dtype=np.int64) * (US // 10)
    return Touch(ts, bp, bq, bp + 1.0, aq, np.full(n, seg0))


def test_micro_price_beats_the_mid_when_imbalance_predicts():
    # M5
    rng = np.random.default_rng(5)
    tr_t, te_t = _imbalance_stream(60_000, rng, 0), _imbalance_stream(60_000, rng, 1)
    sp = np.rint(tr_t.ap - tr_t.bp)
    edges = bucket_edges((tr_t.bq / (tr_t.bq + tr_t.aq))[sp == 1], n_imb=5)
    r = transitions(tr_t, edges, n_spread=1)
    mp = estimate(r.x, r.x_next, r.dm, 5, 1)
    assert mp.g_star[-1] > 0.3 and mp.g_star[0] < -0.3
    # G* is the expected change over the next six moves. At 10 s about five
    # moves have happened, so it is the right forecast; at 1 s about 0.4,
    # and G* overshoots by about 2.5 times, which costs more than it gains.
    res = compare(
        horizon_table(tr_t, 10, mp, edges),
        horizon_table(te_t, 10, mp, edges),
        block_s=60,
    )
    assert res["mse"]["micro_price"] < res["mse"]["mid"]
    assert res["diff"]["mid"]["ci"][1] < 0
    assert res["skill"]["micro_price"] > 0
    short = compare(
        horizon_table(tr_t, 1, mp, edges), horizon_table(te_t, 1, mp, edges), block_s=60
    )
    assert short["mse"]["micro_price"] > short["mse"]["mid"]


def test_compare_on_a_hand_built_table():
    test = pd.DataFrame(
        {
            "start_us": np.arange(4, dtype=np.int64) * US,
            "dp": [1.0, -1.0, 0.0, 2.0],
            "wm_adj": [0.5, 0.5, 0.0, 0.5],
            "micro_adj": [1.0, -1.0, 0.0, 2.0],
            "outside": [False, False, True, False],
            "ofi_lag": [0.0, 0.0, 0.0, 0.0],
        }
    )
    train = test.assign(ofi_lag=[1.0, 2.0, 3.0, 4.0], dp=[1.0, 2.0, 3.0, 4.0])
    res = compare(train, test, n_boot=50)
    assert res["mse"]["micro_price"] == 0.0
    assert res["mse"]["mid"] == (1 + 1 + 0 + 4) / 4
    assert res["mse"]["weighted_mid"] == (0.25 + 2.25 + 0 + 2.25) / 4
    # OFI fit dp = 0 + 1·ofi on train; forecast 0 on test.
    assert abs(res["ofi_slope"] - 1.0) < 1e-12 and abs(res["ofi_intercept"]) < 1e-12
    assert res["mse"]["ofi"] == res["mse"]["mid"]
    assert res["diff"]["mid"]["mean"] == -1.5
    assert res["share_outside_state_space"] == 0.25
    assert res["hit_rate"]["micro_price"] == {"n": 3, "rate": 1.0}


def test_predictor_inputs_use_only_rows_before_the_start():
    # Leakage check: changing every row at or after a start time s changes
    # the target of that row of the table but none of its predictor inputs.
    rng = np.random.default_rng(11)
    t = _imbalance_stream(20_000, rng)
    edges = bucket_edges(t.bq / (t.bq + t.aq), n_imb=4)
    r = transitions(t, edges, n_spread=1)
    mp = estimate(r.x, r.x_next, r.dm, 4, 1)
    before = horizon_table(t, 10, mp, edges)
    s = int(before["start_us"].iloc[len(before) // 2])
    cut = int(np.searchsorted(t.ts, s, side="left"))
    later = Touch(
        t.ts,
        np.concatenate([t.bp[:cut], t.bp[cut:] + 7.0]),
        np.concatenate([t.bq[:cut], t.bq[cut:] * 3.0]),
        np.concatenate([t.ap[:cut], t.ap[cut:] + 7.0]),
        np.concatenate([t.aq[:cut], rng.permutation(t.aq[cut:])]),
        t.seg,
    )
    after = horizon_table(later, 10, mp, edges)
    row_b = before[before["start_us"] == s].iloc[0]
    row_a = after[after["start_us"] == s].iloc[0]
    for col in ("wm_adj", "micro_adj", "outside", "ofi_lag"):
        assert row_a[col] == row_b[col], col
    assert row_a["dp"] != row_b["dp"]
    # The OFI input is the sum of the increments of the rows in [s − h, s).
    from sentinel_analysis.empirical.microstructure import ofi_increments

    e = ofi_increments(t)
    m = (t.ts >= s - 10 * US) & (t.ts < s)
    assert abs(row_b["ofi_lag"] - e[m].sum()) < 1e-6
