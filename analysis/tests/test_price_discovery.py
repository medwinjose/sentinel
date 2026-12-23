"""Checks of the quote loader and of the lead-lag and price-discovery
estimators, by hand, against slow direct versions and on simulated prices."""

import gzip
import json
import math

import numpy as np
import pytest

from sentinel_analysis.data import venue_quotes as vq
from sentinel_analysis.data.manifest import compute_file_sha256
from sentinel_analysis.empirical import price_discovery as pdis

DAY = "2026-03-01"
D0 = vq.day_start_ms(DAY)


def prices(receive, exchange=None, price=None):
    receive = np.asarray(receive, np.int64)
    exchange = receive if exchange is None else np.asarray(exchange, np.int64)
    n = len(receive)
    running = np.maximum.accumulate(exchange)
    return vq.Prices(
        receive,
        running,
        np.arange(n, dtype=float) if price is None else np.asarray(price, float),
        exchange < running,
    )


def write_venue(root, venue, rows, day=DAY, kind="quotes"):
    """rows: (receive µs, exchange µs, bid, ask) from midnight, or with one
    price for trades."""
    folder = root / venue
    folder.mkdir(parents=True, exist_ok=True)
    name = f"{kind}_{day}_{vq.SYMBOLS[venue]}.csv.gz"
    head = "exchange,symbol,timestamp,local_timestamp"
    tail = "id,side,price,amount"
    if kind == "quotes":
        tail = "ask_amount,ask_price,bid_price,bid_amount"
    lines = [f"{head},{tail}"]
    for r, e, *price in rows:
        t = f"{D0 * 1000 + e},{D0 * 1000 + r}"
        row = f"9,buy,{price[0]},3" if len(price) == 1 else f"1,{price[1]},{price[0]},2"
        lines.append(f"{venue},{vq.SYMBOLS[venue]},{t},{row}")
    with gzip.open(folder / name, "wt", newline="\n") as f:
        f.write("\n".join(lines) + "\n")
    manifest = {"files": {name: {"sha256": compute_file_sha256(folder / name)}}}
    (folder / f"{kind}.manifest.json").write_text(json.dumps(manifest), "utf-8")
    return folder / name


# --- loader ---------------------------------------------------------------


def test_loader_reads_both_clocks_and_the_mid(tmp_path):
    rows = [(5_900, 2_999, 99.0, 101.0), (7_000, 4_000, 100.0, 104.0)]
    write_venue(tmp_path, "bybit", rows)
    q = vq.load_quotes(tmp_path, "bybit", DAY)
    assert (q.receive - D0).tolist() == [5, 7]
    assert (q.exchange - D0).tolist() == [2, 4]
    assert np.allclose(q.price, [1e4 * math.log(100.0), 1e4 * math.log(102.0)])
    assert q.clock("receive") is q.receive and q.clock("exchange") is q.exchange


@pytest.mark.parametrize(
    "rows",
    [
        [(1, 1, 100.0, 100.0)],  # locked
        [(1, 1, 101.0, 100.0)],  # crossed
        [(1, 1, "", 100.0)],  # no bid
        [(1, 1, 100.0, "")],  # no ask
        [(1, 1, -1.0, 100.0)],
        [(2, 1, 99.0, 100.0), (1, 1, 99.0, 100.0)],  # receive time goes back
    ],
)
def test_loader_refuses_bad_rows(tmp_path, rows):
    write_venue(tmp_path, "bybit", rows)
    with pytest.raises(ValueError):
        vq.load_quotes(tmp_path, "bybit", DAY)


def test_loader_refuses_a_changed_file_and_another_symbol(tmp_path):
    path = write_venue(tmp_path, "bybit", [(1, 1, 99.0, 100.0)])
    good = path.read_bytes()
    path.write_bytes(good + gzip.compress(b"\n"))
    with pytest.raises(ValueError, match="manifest"):
        vq.load_quotes(tmp_path, "bybit", DAY)
    text = gzip.decompress(good).replace(b"BTCUSDT", b"ETHUSDT")
    path.write_bytes(gzip.compress(text))
    manifest = {"files": {path.name: {"sha256": compute_file_sha256(path)}}}
    (path.parent / "quotes.manifest.json").write_text(json.dumps(manifest), "utf-8")
    with pytest.raises(ValueError, match="symbol"):
        vq.load_quotes(tmp_path, "bybit", DAY)


def test_exchange_time_never_goes_back(tmp_path):
    rows = [(9_000, t, 99.0, 100.0) for t in (5_000, 3_000, 6_000)]
    write_venue(tmp_path, "bybit", rows)
    q = vq.load_quotes(tmp_path, "bybit", DAY)
    assert (q.exchange - D0).tolist() == [5, 5, 6]
    assert q.stepped_back.tolist() == [False, True, False]


def test_trades_are_read_like_quotes(tmp_path):
    rows = [(5_900, 2_999, 100.0), (5_900, 2_999, 101.0), (7_000, 4_000, 102.0)]
    write_venue(tmp_path, "okex-swap", rows, kind="trades")
    q = vq.load_trades(tmp_path, "okex-swap", DAY)
    assert (q.receive - D0).tolist() == [5, 5, 7]
    assert (q.exchange - D0).tolist() == [2, 2, 4]
    assert np.allclose(q.price, 1e4 * np.log([100.0, 101.0, 102.0]))
    assert q.spacing is None
    write_venue(tmp_path, "okex-swap", [(1, 1, 0.0)], kind="trades")
    with pytest.raises(ValueError):
        vq.load_trades(tmp_path, "okex-swap", DAY)


def test_the_spacing_of_snapshots(tmp_path):
    gaps = np.r_[np.full(3, 5), np.full(600, 20), np.full(50, 100)]
    t = 1000 * np.r_[0, np.cumsum(gaps)]
    assert vq.shortest_spacing(t) == 20
    write_venue(tmp_path, "bybit", [(a + 9000, a, 99.0, 100.0) for a in t.tolist()])
    assert vq.load_quotes(tmp_path, "bybit", DAY).spacing == 20
    assert vq.shortest_spacing(t[:1]) == 0


def test_observations_keep_the_last_price_of_a_millisecond():
    time = np.array([90, 95, 110, 110, 120, 130, 140])
    price = np.array([1.0, 2.0, 3.0, 2.5, 2.5, 4.0, 5.0])
    t, p = vq.observations(time, price, 100, 135)
    # In force at 100: the quote of 95. 110 keeps its last price, 120 repeats
    # it, so the price that ends at 130 was last seen at 120.
    assert t.tolist() == [0, 10, 20, 30]
    assert p.tolist() == [2.0, 2.5, 2.5, 4.0]
    t, p = vq.observations(time, price, 110, 140)
    assert t.tolist() == [0, 10, 20, 30] and p.tolist() == [2.5, 2.5, 4.0, 5.0]
    with pytest.raises(ValueError):
        vq.observations(time, price, 80, 135)


def test_a_change_between_snapshots_is_at_most_one_spacing_old():
    time, price = np.array([0, 100, 150]), np.array([1.0, 2.0, 3.0])
    t, p = vq.observations(time, price, 0, 200, spacing=20)
    # No row between 0 and 100: the old price still held at 80.
    assert t.tolist() == [0, 80, 100, 130, 150]
    assert p.tolist() == [1.0, 1.0, 2.0, 2.0, 3.0]
    t, p = vq.observations(time, price, 0, 200, spacing=70)
    assert t.tolist() == [0, 30, 100, 150] and p.tolist() == [1.0, 1.0, 2.0, 3.0]
    # The row before counts if it is later than one spacing ago.
    rows = (np.array([0, 100, 140, 150]), np.array([1.0, 2.0, 2.0, 3.0]))
    t, p = vq.observations(*rows, 0, 200, spacing=70)
    assert t.tolist() == [0, 30, 100, 140, 150]
    t, p = vq.observations(time, price, 0, 200)
    assert t.tolist() == [0, 100, 150] and p.tolist() == [1.0, 2.0, 3.0]


def every(step_ms, start=0, end=vq.DAY_MS):
    return D0 + np.arange(start, end, step_ms)


def test_blocks_cut_the_first_and_last_and_drop_silent_ones():
    a = prices(every(1000, 2000))
    full = vq.blocks([a, prices(every(1000, 3000))], DAY)
    assert [k for k, _, _ in full] == list(range(48))
    assert full[0][1] == D0 + 3000 and full[1][1] == D0 + vq.BLOCK_MS
    assert full[-1][2] == D0 + vq.DAY_MS - 1000
    # Late by more than ten seconds: the first block goes.
    late = vq.blocks([a, prices(every(1000, 11_000))], DAY)
    assert [k for k, _, _ in late] == list(range(1, 48))
    # A silence across the border of blocks 3 and 4 belongs to both; one of
    # exactly ten seconds is allowed.
    t = every(1000)
    edge = 4 * vq.BLOCK_MS
    cut = t[(t <= D0 + edge - 6000) | (t >= D0 + edge + 5000)]
    assert [k for k, _, _ in vq.blocks([a, prices(cut)], DAY)] == [
        k for k in range(48) if k not in (3, 4)
    ]
    ten = t[(t <= D0 + edge - 5000) | (t >= D0 + edge + 5000)]
    assert len(vq.blocks([a, prices(ten)], DAY)) == 48


def test_blocks_need_an_orderly_exchange_clock():
    t = every(1000)
    x = t.copy()
    x[1900:1950] -= 60_000  # 50 of the 1 800 rows of block 1
    ks = [k for k, _, _ in vq.blocks([prices(t, exchange=x)], DAY)]
    assert ks == [k for k in range(48) if k != 1]


def test_a_pause_between_trades_is_no_fault_but_they_must_have_begun():
    q = prices(every(1000))
    few = prices(D0 + np.array([5000, 40_000_000, 80_000_000]))
    got = vq.blocks([q], DAY, [few])
    assert got[0][1] == D0 + 5000 and got[-1][2] == D0 + 44 * vq.BLOCK_MS
    assert [k for k, _, _ in got] == list(range(44))


def test_blocks_use_the_later_clock_at_the_start():
    t = every(1000)
    q = prices(t + 40, exchange=t)
    assert vq.blocks([q], DAY)[0][1] == D0 + 40
    assert vq.blocks([q], DAY)[-1][2] == D0 + vq.DAY_MS - 1000


# --- lead and lag ---------------------------------------------------------


def direct_covariance(tx, x, ty, y, length, shift, margin):
    """The definition: every pair of changes whose intervals overlap once y is
    moved back by the shift. y is constant after its last change."""
    total = 0.0
    for i in range(1, len(x)):
        a, b = tx[i - 1], tx[i]
        if a < margin or b > length - margin:
            continue
        for j in range(1, len(y)):
            c, d = ty[j - 1] - shift, ty[j] - shift
            if c < b and d > a:
                total += (x[i] - x[i - 1]) * (y[j] - y[j - 1])
    return total


def random_series(rng, n, length):
    t = np.r_[0, np.sort(rng.choice(np.arange(1, length + 1), n, replace=False))]
    return t, np.cumsum(rng.integers(1, 5, n + 1) * rng.choice([-1, 1], n + 1)) * 0.5


def test_shifted_covariance_equals_the_definition(monkeypatch):
    monkeypatch.setattr(pdis, "CHUNK_CHANGES", 7)
    rng = np.random.default_rng(1)
    shifts = np.array([-40, -7, -1, 0, 1, 3, 40])
    for _ in range(20):
        (tx, x), (ty, y) = random_series(rng, 25, 400), random_series(rng, 60, 400)
        got = pdis.shifted_covariance(tx, x, ty, y, 400, shifts)
        want = [direct_covariance(tx, x, ty, y, 400, s, 40) for s in shifts]
        assert np.allclose(got, want, atol=1e-12)


def test_repeated_prices_do_not_stretch_a_change_into_the_past():
    """y follows x at once, but only x is seen to move before: with a gap in
    front of its change, y would be credited with moves it did not make."""
    time = np.arange(0, 6001, 20)
    x = np.where(time >= 4000, 7.0, np.where(time >= 2000, 4.0, 0.0))
    y = np.where(time >= 4000, 3.0, 0.0)
    sx, sy = (vq.observations(time, p, 0, 6000, 20) for p in (x, y))
    s = pdis.pair_statistics(sx, sy, 6000)
    lag, _ = pdis.lag_and_ratio(s)
    at = {int(h): k for k, h in enumerate(pdis.SHIFTS)}
    assert s[2 + at[0]] == 9.0 and abs(lag) < 20
    assert s[2 + at[-500]] == 0.0 and s[2 + at[500]] == 0.0


def test_the_first_series_leads_at_a_positive_lag():
    rng = np.random.default_rng(2)
    length = 60_000
    t, x = random_series(rng, 900, length - 100)
    later = np.r_[0, t[1:] + 35]
    s = pdis.pair_statistics((t, x), (later, x), length)
    lag, ratio = pdis.lag_and_ratio(s)
    assert lag == 35 and ratio > 2
    lag, ratio = pdis.lag_and_ratio(pdis.pair_statistics((later, x), (t, x), length))
    assert lag == -35 and ratio < 0.5
    # At the true lag every change meets itself alone: the correlation is 1
    # but for the changes near the edges.
    assert 0.9 < s[2:].max() / math.sqrt(s[0] * s[1]) <= 1.0
    assert s[0] == np.sum(np.diff(x) ** 2)


def test_which_series_is_summed_over_does_not_matter():
    rng = np.random.default_rng(3)
    length = 200_000
    few, many = random_series(rng, 400, length), random_series(rng, 3000, length)
    a = pdis.pair_statistics(few, many, length)
    b = pdis.pair_statistics(many, few, length)
    assert np.allclose(a[2:], b[2:][::-1]) and a[0] == b[1] and a[1] == b[0]


def test_ratio_uses_the_first_two_hundred_milliseconds():
    u = np.zeros(len(pdis.SHIFTS))
    at = {int(h): k for k, h in enumerate(pdis.SHIFTS)}
    u[at[1]], u[at[200]], u[at[-3]] = 3.0, 1.0, 2.0
    u[at[210]], u[at[0]] = 100.0, 50.0
    lag, ratio = pdis.lag_and_ratio(np.r_[1.0, 1.0, u])
    assert lag == 210 and ratio == 10.0 / 4.0
    assert pdis.SHIFTS[0] == -1000 and pdis.SHIFTS[-1] == 1000
    assert np.array_equal(pdis.SHIFTS, -pdis.SHIFTS[::-1])


# --- shares ---------------------------------------------------------------


def test_the_weights_are_the_long_run_effect_of_an_error():
    """Impulse responses of a model with short-run terms, added up."""
    rng = np.random.default_rng(4)
    alpha = np.array([[-0.05, 0.01], [0.08, -0.02], [0.03, 0.06]])
    gamma = rng.normal(0, 0.08, (3, 3))
    beta = np.array([[1.0, 1.0], [-1.0, 0.0], [0.0, -1.0]])
    effects = []
    for v in range(3):
        p, change = np.eye(3)[v], np.eye(3)[v]
        for _ in range(5000):
            change = alpha @ (beta.T @ p) + gamma @ change
            p = p + change
        effects.append(p)
    effects = np.array(effects)
    assert np.allclose(effects, effects[:, :1])  # the same for every venue
    psi = pdis.shares(alpha.T, np.eye(3))["component"]
    assert np.allclose(psi, effects[:, 0] / effects[:, 0].sum())


def test_information_shares_by_hand():
    # Two venues, psi = (3/4, 1/4): alpha' = (−1, 3).
    omega = np.array([[4.0, 2.0], [2.0, 9.0]])
    s = pdis.shares(np.array([[-1.0, 3.0]]), omega)
    assert np.allclose(s["component"], [0.75, 0.25])
    total = 0.75**2 * 4 + 2 * 0.75 * 0.25 * 2 + 0.25**2 * 9
    # First in the order: (0.75·2 + 0.25·1)²; last: 0.75²·(4 − 4/9).
    high, low = 1.75**2 / total, 0.5625 * (4 - 4 / 9) / total
    assert np.allclose(s["information_high"], [high, 1 - low])
    assert np.allclose(s["information_low"], [low, 1 - high])
    assert np.allclose(s["information_mean"].sum(), 1.0)


def test_shares_follow_the_venue_not_its_place():
    a, omega = pdis.share_model((0.6, 0.3, 0.1))
    s = pdis.shares(a, omega)
    assert np.allclose(s["component"], [0.6, 0.3, 0.1])
    rng = np.random.default_rng(5)
    u = rng.standard_normal((60_000, 3)) @ np.linalg.cholesky(omega).T
    psi = np.array([0.6, 0.3, 0.1])
    p = np.zeros((60_000, 3))
    for t in range(1, len(p)):
        p[t] = p[t - 1] - 0.1 * (p[t - 1] - psi @ p[t - 1]) + u[t]
    groups = pdis.lag_groups(1000)
    one = pdis.fit_shares(pdis.regression_moments(p, groups), 3)
    assert np.allclose(one["component"], psi, atol=0.06)
    order = [2, 0, 1]
    two = pdis.fit_shares(pdis.regression_moments(p[:, order], groups), 3)
    for key in one:
        assert np.allclose(two[key], one[key][order])


def test_regression_moments_equal_a_direct_regression():
    rng = np.random.default_rng(6)
    p = np.cumsum(rng.standard_normal((400, 3)), axis=0)
    groups = [(1, 1), (2, 2), (3, 5)]
    rows, change = [], []
    for t in range(6, 400):
        d = [p[t - s] - p[t - s - 1] for s in range(6)]
        z = [p[t - 1, 0] - p[t - 1, 1], p[t - 1, 0] - p[t - 1, 2]]
        rows.append(np.r_[1.0, z, d[1], d[2], d[3] + d[4] + d[5]])
        change.append(d[0])
    rows, change = np.array(rows), np.array(change)
    coef, _, _, _ = np.linalg.lstsq(rows, change, rcond=None)
    left = change - rows @ coef
    want = pdis.shares(coef[1:3], left.T @ left / len(rows))
    m = pdis.regression_moments(p, groups)
    assert m[0] == len(rows)
    got = pdis.fit_shares(m, 3)
    for key in want:
        assert np.allclose(got[key], want[key])


def test_each_block_is_demeaned_on_its_own():
    rng = np.random.default_rng(7)
    p = np.cumsum(rng.standard_normal((900, 3)), axis=0)
    apart = p + np.array([0.0, 500.0, -300.0])
    groups = pdis.lag_groups(1000)
    a, b = pdis.regression_moments(p, groups), pdis.regression_moments(apart, groups)
    assert np.allclose(a, b, atol=1e-6)


def test_lag_groups_reach_five_seconds():
    assert pdis.lag_groups(10)[-1] == (201, 500)
    assert pdis.lag_groups(100)[-1] == (21, 50)
    assert pdis.lag_groups(1000)[-1] == (6, 10)


def test_on_grid_takes_the_price_in_force():
    t, p = np.array([0, 10, 15, 31]), np.array([1.0, 2.0, 3.0, 4.0])
    assert pdis.on_grid(t, p, 40, 10).tolist() == [1.0, 2.0, 3.0, 3.0, 4.0]


# --- findings -------------------------------------------------------------


def test_the_rule_for_a_leader():
    days = [30] * 10 + [-1, 0]
    good = dict(
        exchange_lag=[6, 40], ratio=[1.1, 3.0], receive_lag=[1, 80], daily_lags=days
    )
    assert pdis.leads(**good, sign=1) and not pdis.leads(**good, sign=-1)
    for change in (
        {"exchange_lag": [5, 40]},
        {"ratio": [1.0, 3.0]},
        {"receive_lag": [0, 80]},
        {"daily_lags": [30] * 9 + [-1, 0, 0]},
    ):
        assert not pdis.leads(**{**good, **change}, sign=1)
    mirrored = dict(
        exchange_lag=[-40, -6],
        ratio=[0.3, 0.9],
        receive_lag=[-80, -1],
        daily_lags=[-d for d in days],
    )
    assert pdis.leads(**mirrored, sign=-1) and not pdis.leads(**mirrored, sign=1)
    assert not pdis.leads(**{**mirrored, "ratio": [0.3, 1.0]}, sign=-1)
    assert not pdis.leads(**{**mirrored, "exchange_lag": [-40, -5]}, sign=-1)
    assert not pdis.leads(**{**mirrored, "receive_lag": [-80, 0]}, sign=-1)


def test_a_leader_needs_both_clocks():
    def clock(lag, ratio):
        return {
            "lag_ms": {"ci_finding": lag},
            "ratio": {"ci_finding": ratio},
            "lag_ms_by_day": {str(d): lag[0] for d in range(12)},
        }

    early, late = clock([20, 40], [2.0, 3.0]), clock([-40, -20], [0.3, 0.5])
    names = ("a", "b")
    assert pdis.leader({"exchange": early, "receive": early}, names) == "a"
    assert pdis.leader({"exchange": late, "receive": late}, names) == "b"
    assert pdis.leader({"exchange": early, "receive": late}, names) is None
    assert pdis.leader({"exchange": late, "receive": early}, names) is None


def test_shares_are_compared_on_both_clocks():
    rng = np.random.default_rng(12)
    names = ("a", "b", "c")

    def rows(psi, receive_order):
        out = []
        for b in range(12):
            p = pdis.simulate_shares({"psi": psi, "basis": 0.0}, rng, 6000)
            m = [
                pdis.regression_moments(p[:, o], pdis.lag_groups(1000))
                for o in ([0, 1, 2], receive_order)
            ]
            day = str(b % 2)
            out.append({"day": day, "exchange/grid_9": m[0], "receive/grid_9": m[1]})
        return out

    w = pdis.block_weights(12, rng, 200)
    same = pdis.shares_result(rows((1.0, 0.0, 0.0), [0, 1, 2]), names, w, ["0", "1"], 9)
    assert same["largest_component"] == "a"
    assert same["component_differences"]["a less b"]["larger_on_both_clocks"]
    swapped = pdis.shares_result(
        rows((1.0, 0.0, 0.0), [1, 0, 2]), names, w, ["0", "1"], 9
    )
    assert not swapped["component_differences"]["a less b"]["larger_on_both_clocks"]
    even = pdis.shares_result(rows((0.4, 0.35, 0.25), [0, 1, 2]), names, w, ["0"], 9)
    assert even["information_bounds_separate"] == {"exchange": False, "receive": False}


def test_intervals_and_their_levels():
    x = np.arange(100_001) / 1000.0
    assert np.allclose(pdis.interval(x), [2.5, 97.5])
    assert np.allclose(pdis.FINDING_LEVEL, 1 - 0.05 / 7)
    s = pdis.summary(50, x)
    assert s["ci_finding"][0] < s["ci95"][0] and s["ci_finding"][1] > s["ci95"][1]
    w = pdis.block_weights(5, np.random.default_rng(8), 200)
    assert w.shape == (200, 5) and np.all(w.sum(axis=1) == 5)


def lag_row(day, lag, block):
    u = 1.0 / (1.0 + np.abs(pdis.SHIFTS - lag))
    return {"day": day, "block": block, "exchange/pair_0_1": np.r_[1.0, 1.0, u]}


def test_the_move_compares_before_with_after():
    rows = [lag_row(d, 30, b) for d in pdis.BEFORE_MOVE for b in range(4)]
    rows += [lag_row(d, 4, b) for d in pdis.AFTER_MOVE for b in range(4)]
    r = pdis.move_result(rows, 0, 1, np.random.default_rng(9), 200)
    assert (r["before_ms"]["value"], r["after_ms"]["value"]) == (30, 4)
    assert r["difference_ms"]["value"] == 26 and r["above_margin"]
    rows = [dict(q, **lag_row(q["day"], 12, 0)) for q in rows]
    r = pdis.move_result(rows, 0, 1, np.random.default_rng(9), 200)
    assert r["difference_ms"]["value"] == 0 and not r["above_margin"]
    assert len(pdis.BEFORE_MOVE) == 9 and pdis.AFTER_MOVE[0] == "2026-09-01"


# --- simulated prices and the whole chain ----------------------------------


def test_the_simulator_moves_news_and_clocks_the_right_way():
    case = {
        "sources": [(1.0, (0, 35))],
        "rates": (100.0, 100.0),
        "noise": (0.0, 0.0),
        "receive": (2, 52),
    }
    source = pdis.simulate_quotes(case, np.random.default_rng(10), 300_000)
    lag, _ = pdis.lag_and_ratio(pdis.pair_statistics(*source, 300_000))
    assert abs(lag - 35) <= 3
    later = pdis.received(source, case["receive"], 300_000)
    lag, _ = pdis.lag_and_ratio(pdis.pair_statistics(*later, 300_000))
    assert abs(lag - 85) <= 3


def test_short_runs_of_each_simulated_case():
    lag = pdis.lag_run("first_leads_by_35_ms_less_active", 9001, blocks=4)
    assert abs(lag["lag_ms"] - 35) <= 15
    share = pdis.share_run("shared", 9001, blocks=6)
    assert np.max(np.abs(share["error"]["component"])) < 0.15
    chain = pdis.chain_run("leader_by_35_and_25_ms", 9001, blocks=1)
    assert chain["component"][0] > 0.8


def test_simulated_feeds_keep_their_spacing_and_their_delays():
    rng = np.random.default_rng(13)
    feed = pdis.simulate_feed([(1.0, (0, 35, 25))], (26, 20, 100), rng, 600_000)
    for (t, p, spacing), want in zip(feed["quotes"], (26, 20, 100), strict=True):
        assert spacing == want and np.min(np.diff(t[1:])) >= want
        assert len(t) == len(p) and t[0] == 0 and t[-1] <= 600_000
    t, p, spacing = feed["trades"][0]
    assert spacing is None and np.all(np.diff(t) >= 0)
    for price in ("quotes", "trades"):
        s = [vq.observations(t, p, 0, 600_000, d) for t, p, d in feed[price]]
        lag, _ = pdis.lag_and_ratio(pdis.pair_statistics(s[0], s[1], 600_000))
        assert abs(lag - 35) <= 5


def test_a_simulated_move_is_in_the_price_from_its_own_millisecond():
    rng = np.random.default_rng(14)
    feed = pdis.simulate_feed([(1.0, (0, 0, 0))], (1, 1, 1), rng, 120_000)
    (q, mid, _), (t, p, _) = feed["quotes"][1], feed["trades"][1]
    times, count = np.unique(t, return_counts=True)
    bursts = times[count >= pdis.BURST]
    assert len(bursts) > 100
    for b in bursts:
        assert np.all(np.abs(p[t == b] - mid[q == b]) == 0.5)
    moved = [mid[q == b][0] != mid[q < b][-1] for b in bursts]
    assert np.mean(moved) > 0.9  # a jump can round to nothing


def test_summary_of_simulated_feeds():
    run = {
        "lags": [35, 25, -10],
        "leaders": ["a", "a", "c"],
        "correlation": 0.9,
        "component": [0.95, 0.03, 0.02],
    }
    off = {**run, "lags": [31, 25, -10], "leaders": ["a", None, "b"]}
    off["component"] = [0.9, 0.1, 0.0]
    runs = [{"quotes": run, "trades": run}, {"quotes": off, "trades": run}]
    s = pdis.feed_summary("followers_by_35_and_25_ms/to_may", runs)
    assert s["quotes"]["largest_lag_error_ms"] == 2.0
    assert s["quotes"]["right_leader"] == [2, 1, 1]
    assert s["quotes"]["first_component_above_0.9"] == 1
    assert s["trades"]["right_leader"] == [2, 2, 2]
    s = pdis.feed_summary("news_from_every_side/to_may", runs)
    assert s["quotes"]["right_leader"] == [0, 1, 0]
    assert "largest_lag_error_ms" not in s["quotes"]


@pytest.mark.parametrize("price", ["trades", "quotes"])
def test_from_files_to_result(tmp_path, monkeypatch, price):
    """An hour of three venues: the first is followed by the second after 40
    ms and by the third after 20, each a little off. The prices that are not
    asked for stand still."""
    rng = np.random.default_rng(11)
    n = 40_000
    t = np.sort(rng.choice(np.arange(1000, 3_602_000), n, replace=False))
    mid = 60_000 + np.cumsum(rng.choice([-1.0, 1.0], n))
    for venue, late, path in zip(pdis.VENUES, (0, 40, 20), (2, 36, 3), strict=True):
        off = rng.choice([-0.5, 0.0, 0.5], n) if late else np.zeros(n)
        moving = (mid + off).tolist()
        still = [50_000.0] * n
        m = {"quotes": still, "trades": still, price: moving}
        times = [((a + late + path) * 1000 + 7, (a + late) * 1000) for a in t.tolist()]
        write_venue(
            tmp_path,
            venue,
            [(*a, x - 0.5, x + 0.5) for a, x in zip(times, m["quotes"], strict=True)],
        )
        # Fifteen seconds without a trade, which is no reason to drop a block.
        rows = [
            (*a, x)
            for a, x in zip(times, m["trades"], strict=True)
            if not 900_000_000 < a[1] < 915_000_000
        ]
        write_venue(tmp_path, venue, rows, kind="trades")
    monkeypatch.setattr(pdis, "STEPS", (10,))
    used = []

    def observe(*args):
        used.append(args[4])
        return observations(*args)

    observations = vq.observations
    monkeypatch.setattr(vq, "observations", observe)
    rows = pdis.day_statistics(DAY, tmp_path, price)
    assert len(used) == 12
    assert all((u is None) == (price == "trades") for u in used)
    assert [r["block"] for r in rows] == [0, 1]
    result = pdis.analyse(rows, pdis.VENUES, price, resamples=100)
    first, second, third = pdis.VENUES
    pairs = result["pairs"]

    def lag(a, b, clock):
        return pairs[f"{a}/{b}"][clock]["lag_ms"]["value"]

    assert lag(first, second, "exchange") == 40
    assert lag(first, third, "exchange") == 20
    assert lag(second, third, "exchange") == -20
    assert lag(first, second, "receive") == 74
    assert lag(first, third, "receive") == 21
    assert result["leader"] == {
        f"{first}/{second}": first,
        f"{first}/{third}": first,
        f"{second}/{third}": third,
    }
    assert result["settings"]["price"] == price
    if price == "quotes":
        assert "shares" not in result
        return
    share = result["shares"]["10"]
    assert share["largest_component"] == first
    assert share["exchange"][first]["component"]["value"] > 0.8
    assert share["information_bounds_separate"]["exchange"]
    total = sum(share["exchange"][v]["component"]["value"] for v in pdis.VENUES)
    assert abs(total - 1.0) < 1e-9
    assert result["periods"] == {} and "okx_move" not in result
    path = tmp_path / "out.json"
    pdis.write(result, path)
    assert json.loads(path.read_text("utf-8"))["blocks"] == 2


def test_the_figure_is_the_same_each_time(tmp_path):
    from sentinel_analysis.empirical.plot_price_discovery import main

    ratios = {d: 0.5 + 0.1 * k for k, d in enumerate(pdis.DAYS)}
    pair = {
        "exchange": {
            "correlation": (1.0 / (1.0 + abs(pdis.SHIFTS - 20))).tolist(),
            "lag_ms": {"value": 20.0},
            "ratio_by_day": ratios,
        }
    }
    a, b, c = pdis.VENUES
    source = tmp_path / "r.json"
    pairs = {f"{x}/{y}": pair for x, y in ((a, b), (a, c), (b, c))}
    source.write_text(json.dumps({"pairs": pairs}), "utf-8")
    out = [tmp_path / "1.svg", tmp_path / "2.svg"]
    for path in out:
        main(["--json", str(source), "--out", str(path)])
    assert out[0].read_bytes() == out[1].read_bytes()
