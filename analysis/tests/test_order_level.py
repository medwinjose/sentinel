"""The statistics of the order-level study, on counts whose answers are known."""

import gzip
import json
import os
import struct
import subprocess

import numpy as np
import pandas as pd
import pytest
from scipy import stats

from sentinel_analysis.empirical import order_level as o


def test_ranked_below_equals_the_pairs_counted_one_by_one():
    rng = np.random.default_rng(1)
    low, high = rng.integers(0, 12, 200), rng.integers(3, 15, 300)
    pairs = (low[:, None] < high[None, :]) + 0.5 * (low[:, None] == high[None, :])
    binned = [np.bincount(x, minlength=16).astype(float) for x in (low, high)]
    assert o.ranked_below(*binned) == pytest.approx(pairs.mean(), abs=1e-12)
    assert np.isnan(o.ranked_below(np.zeros(4), np.ones(4)))


def test_rank_correlation_is_spearmans():
    rng = np.random.default_rng(2)
    a = rng.integers(0, 9, 4_000)
    b = np.clip(a + rng.integers(-3, 4, 4_000), 0, 9)
    joint = np.zeros((10, 10))
    np.add.at(joint, (a, b), 1)
    assert o.rank_correlation(joint) == pytest.approx(stats.spearmanr(a, b).statistic, abs=1e-12)


def test_the_direction_is_that_of_the_next_change():
    mid = np.array([10, 10, 12, 12, 11, 11, 11, 15, 15])
    at = np.arange(9.0)
    assert o.next_direction(mid, at).tolist() == [1, 1, -1, -1, 1, 1, 1, 0, 0]
    # A pause between the fifth look and the sixth.
    at[5:] += 3_600
    assert o.next_direction(mid, at).tolist() == [1, 1, -1, -1, 0, 1, 1, 0, 0]


def test_direction_auc_by_hand():
    signal = np.array([0.9, 0.2, 0.5, 0.5, -1.0])
    direction = np.array([1.0, 1.0, -1.0, 0.0, -1.0])
    # Pairs: 0.9 beats both, 0.2 beats one of two.
    assert o.direction_auc(signal, direction) == pytest.approx(3 / 4)
    assert np.isnan(o.direction_auc(signal, np.zeros(5)))


def test_quantiles_and_lives_of_bins():
    counts = np.array([0, 5, 0, 5])
    assert (o.quantile(counts, 0.5), o.quantile(counts, 0.51)) == (1, 3)
    # Bin 150 holds lives from 1 to 1.047 s.
    assert 1.0 < o.life_of_bin(150) < 1.0472


def test_a_difference_is_found_only_where_there_is_one():
    rng = np.random.default_rng(3)
    days = {key: list(null + rng.normal(0, 0.01, 30)) for key, null in o.TESTS.values()}
    days["owner_auc_cancel"] = list(0.55 + rng.normal(0, 0.01, 30))
    found = {name: t["found"] for name, t in o.run_tests(days).items()}
    assert found == {
        "anonymous_foretells_cancels": False,
        "owner_foretells_cancels": True,
        "anonymous_makes_depth_more_informative": False,
        "owner_makes_depth_more_informative": False,
    }


def test_the_interval_over_days_covers_the_mean():
    rng = np.random.default_rng(4)
    held = 0
    for _ in range(300):
        s = o.over_days(rng.normal(2.0, 1.0, 30), rng)
        held += s["interval"][0] <= 2.0 <= s["interval"][1]
    # 285 expected; 270 is four standard deviations below.
    assert held >= 270


def hand_made_day():
    """A day as `order-log` writes it, small enough to work out by hand."""

    def bins(n, **at):
        out = [0] * n
        for k, v in at.items():
            out[int(k[1:])] = v
        return out

    def group(orders, lots):
        return {"orders": orders, "lots": lots}

    n = o.PER_DECADE * 6 + 50
    # Near: 1 filled at bin 100, 6 cancelled at 0 and 2 at 200, 1 stayed at 200.
    near = [group(bins(n, b100=1), bins(n, b100=10)),
            group(bins(n, b0=6, b200=2), bins(n, b0=6, b200=80)),
            group(bins(n, b200=1), bins(n, b200=4))]
    far = [group(bins(n, b150=1), bins(n, b150=1)), group(bins(n, b50=2), bins(n, b50=2)),
           group(bins(n), bins(n))]
    first = [
        [group(bins(o.WEIGHT_BINS, b1024=1), []),
         group(bins(o.WEIGHT_BINS, b0=1, b119=1, b120=1, b511=1, b512=4), [])],
        [group(bins(o.WEIGHT_BINS, b0=1, b512=1), []), group(bins(o.WEIGHT_BINS, b256=2), [])],
    ]
    for score in first:
        score.append(group(bins(o.WEIGHT_BINS), []))
    joint = np.zeros((o.JOINT_BINS, o.JOINT_BINS))
    joint[0, 0] = joint[10, 10] = 5
    day = {
        "ends": [30, 60, 10], "looks": 7_200, "silences_us": [1_800_000_000, 3_600_000_000],
        "crossed": 18, "one_sided": 54, "lives": [near, far],
        "sizes": [group(bins(300, b10=10), []), group(bins(300, b60=3), [])],
        "distances": [group([4, 0, 0, 0, 0, 2, 2], [1, 0, 0, 0, 0, 2, 7])],
        "unseen": 7, "first": first,
        "foretold": [[bins(4, b3=3), bins(4, b0=1)], [bins(4, b0=3), bins(4, b0=2, b3=2)]],
        "joint": joint.ravel().tolist(),
    }
    # seconds, twice the mid, the imbalance in full and by each score, the lots of each
    nan = float("nan")
    looks = np.array([
        [1, 10, 0.5, -0.5, nan, 100, 20, 0],
        [2, 12, -0.5, 0.5, 0.2, 100, 40, 10],
        [3, 11, 0.4, 0.4, 0.3, 200, 40, 10],
        [4, 13, 0.0, 0.0, 0.0, 400, 100, 20],
    ])
    return day, looks


def test_the_statistics_of_a_day_made_by_hand():
    s = o.day_statistics(*hand_made_day())
    lives = {b: 10 ** ((b + 0.5) / 50) / 1_000 for b in (0, 50, 100, 150, 200)}
    expected = {
        "ends_explained": 0.9, "judged_hours": 2, "silences": 2, "silent_hours": 1.5,
        "crossed_share": 0.01, "near_orders": 10, "far_orders": 3,
        "near_life_q50_s": lives[0], "near_life_q75_s": lives[200],
        "near_life_median_by_quantity_s": lives[200], "far_life_q50_s": lives[50],
        "far_life_q90_s": lives[150],
        "near_filled": 0.1, "near_cancelled": 0.8, "near_stayed": 0.1,
        "near_filled_by_quantity": 0.1, "near_cancelled_by_quantity": 0.86,
        "near_stayed_by_quantity": 0.04,
        "near_size_q50_lots": 10**0.21, "far_size_q50_lots": 10**1.21,
        "placed_at_best": 0.5, "placed_within_5": 0.75,
        "placed_at_best_by_quantity": 0.1, "placed_within_5_by_quantity": 0.3,
        "never_displayed": 7 / 20, "depth_lots": 200,
        # The mid rises, falls, rises: 0.5 and 0.4 stand before rises, -0.5 before the fall.
        "auc_direction_full": 1.0, "anonymous_auc_direction": 0.0,
        "anonymous_auc_direction_less_full": -1.0,
        # A look without weighted depth (the first) counts as 0, below the 0.2 before the fall.
        "owner_auc_direction": 0.5, "owner_auc_direction_less_full": -0.5,
        # Removed: 0.75, -1.17, 0.4 and 0.5, -0.58, 0.405 before the rise, the fall and the rise.
        "anonymous_auc_direction_removed": 1.0, "owner_auc_direction_removed": 1.0,
        "anonymous_discount": 0.75, "owner_discount": 0.95,
        "anonymous_first_below_half": 4 / 9, "owner_first_below_half": 3 / 4,
        # 0.1175 of 1,024 is 120.3: bins below 120 are flagged.
        "anonymous_first_flagged": 2 / 9, "anonymous_first_flagged_filled": 0,
        "anonymous_first_flagged_cancelled": 2 / 8, "owner_first_flagged_filled": 1 / 2,
        "anonymous_first_mean_filled": 1.0, "owner_first_mean_filled": 0.25,
        "owner_first_mean_cancelled": 0.25,
        # The first list of a score holds the orders that stayed.
        "anonymous_auc_cancel": 1.0, "owner_auc_cancel": 0.25,
        "cancelled_within_5s": 4 / 7, "rank_correlation": 1.0,
    }
    for key, value in expected.items():
        assert s[key] == pytest.approx(value), key


def test_the_removed_quantity_is_judged_by_its_own_imbalance():
    # Before the rise 60 of 200 lots removed lean up, before the fall 50 of 100: 0.3 against 0.5.
    looks = np.array([[1, 10, 60 / 210, 0, 0, 210, 10, 10], [2, 12, 0.25, 0, 0, 200, 100, 100],
                      [3, 11, 0, 0, 0, 1, 1, 1]])
    s = o.day_statistics(hand_made_day()[0], looks)
    assert s["anonymous_auc_direction_removed"] == s["owner_auc_direction_removed"] == 0.0
    assert s["auc_direction_full"] == 1.0


def test_the_mean_over_days_by_hand():
    s = o.over_days(np.array([1.0, 2.0, 3.0, 6.0]), np.random.default_rng(5))
    # Standard deviation 2.1602, standard error 1.0801, t with 3 degrees of freedom 3.1824.
    assert s["mean"] == 3.0
    assert s["interval"] == pytest.approx([3 - 3.4374, 3 + 3.4374], abs=1e-3)
    assert (s["lowest_day"], s["highest_day"]) == (1.0, 6.0)
    # A bootstrap mean of four days has the standard deviation 1.8708 / 2; its tails are near that
    # of a normal variable.
    low, high = s["bootstrap"]
    assert high - low == pytest.approx(2 * 1.96 * 0.9354, rel=0.08)


def test_holm_and_both_sides_in_the_four_tests():
    def days(null, t):
        """Thirty days whose t statistic against the null is t."""
        x = np.linspace(-1, 1, 30)
        return list(null + x + t * x.std(ddof=1) / np.sqrt(30))

    # p about 1e-5 below the null, then 0.02, 0.03 and 0.5: alone 0.02 and 0.03 would be found.
    ts = dict(zip((k for k, _ in o.TESTS.values()), (-5.3, 2.45, 2.28, 0.68), strict=True))
    out = o.run_tests({k: days(null, ts[k]) for k, null in o.TESTS.values()})
    assert [t["found"] for t in out.values()] == [True, False, False, False]
    first, second = list(out.values())[:2]
    assert first["p"] == pytest.approx(2 * stats.t.sf(5.3, 29), rel=1e-6)
    assert first["days_above"] < 15 < second["days_above"]


def test_the_result_of_two_days(tmp_path, monkeypatch):
    day, looks = hand_made_day()
    worse = {**day, "ends": [900, 95, 5], "crossed": 0, "one_sided": 0}
    monkeypatch.setattr(o, "DAYS", ("2025-12-02", "2025-12-03"))
    monkeypatch.setattr(o, "simulated", lambda work: {"standard": work})
    for variant in o.VARIANTS:
        for name, d in zip(o.DAYS, (day, worse), strict=True):
            (tmp_path / f"{variant}-{name}.json").write_text(json.dumps(d))
            looks.astype("<f8").tofile(tmp_path / f"{variant}-{name}.looks")
    r = o.analyse(tmp_path)
    main = r["variants"]["main"]
    assert set(r["variants"]) == set(o.VARIANTS)
    assert r["simulator"]["standard"] == tmp_path
    # The first day has 90 % of its ends explained; both are within the limit on crossed looks.
    assert main["limits"] == {"crossed_or_one_sided_at_most_0.01": True,
                              "ends_explained_at_least_0.99": False}
    assert main["by_day"]["owner_discount"] == pytest.approx([0.95, 0.95])
    # Nine near orders a day ended: six in bin 0, one in bin 100, two in bin 200.
    left = dict(zip(main["life_curve"]["seconds"], main["life_curve"]["left"], strict=True))
    assert left[0.01] == pytest.approx(6 / 9, abs=1e-5)
    assert left[0.1] == pytest.approx(6 / 9, abs=1e-5)
    assert left[0.1259] == pytest.approx(7 / 9, abs=1e-5)
    assert left[1000.0] == 1.0
    worse["crossed"] = 73
    (tmp_path / "main-2025-12-03.json").write_text(json.dumps(worse))
    assert not o.analyse(tmp_path)["variants"]["main"]["limits"][
        "crossed_or_one_sided_at_most_0.01"]


def test_a_variant_passes_its_options_and_lost_looks_are_counted_again(tmp_path, monkeypatch):
    calls = []
    monkeypatch.setattr(o, "find_binary", lambda: "order-log")
    monkeypatch.setattr(o.subprocess, "run", lambda args, **k: calls.append(args))
    (tmp_path / "horizon_1s-2025-12-02.json").write_text("{}")
    o.replay(tmp_path, tmp_path, "horizon_1s", "2025-12-02")
    assert calls[0][-2:] == ["--horizon", "1"]


def record(ms, user, order, status, ask, price, left, lots, age=0, tif=0):
    """One record of 54 bytes: price with one decimal, sizes with three."""
    three, one = 3 << 29, 1 << 29
    return struct.pack("<QIBBBIIQIi5BBBII", ms * 1_000_000, user, 0, status, ask,
                       one | price * 10, three | left, order, age, 0, 0, 0, 0, 0, 0, 0, tif, 0,
                       three | lots)


@pytest.fixture
def binary():
    try:
        return o.find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip("order-log is not built")


def test_the_whole_way_from_files_to_statistics(binary, tmp_path):
    """An order-flow in which small orders always go within a second and large ones stay, and
    the mid moves away from the large side: weighted depth must foretell both."""
    start = 1_764_633_600_000  # 2025-12-02
    rows, order, now = [], 0, 0
    rng = np.random.default_rng(5)
    base, going = 1_000, []
    while now < 2 * 3_600_000:
        # A regime of 20 s: large orders on one side, small ones on the other.
        up = rng.random() < 0.5
        staying = []
        for ask in (0, 1):
            for k in range(3):
                order += 1
                price = base + 1 + k if ask else base - k
                lots = 100 if bool(ask) != up else 60
                rows.append((now, record(start + now, 1, order, 1, ask, price, lots, lots)))
                staying.append((order, ask, price, lots))
        for step in range(40):
            at = now + 500 * step
            ask = int(up)
            order += 1
            price = base + 1 if ask else base
            # Small orders, many lots of them, in front of the thin side.
            rows.append((at, record(start + at, 2, order, 1, ask, price, 3, 3)))
            going.append((at + 450, order, ask, price))
        end = now + 20_000
        for at, i, ask, price in going:
            rows.append((at, record(start + at, 2, i, 2, ask, price, 3, 3, age=450)))
        going.clear()
        for i, ask, price, lots in staying:
            rows.append((end - 1, record(start + end - 1, 1, i, 5, ask, price, 0, lots, age=1)))
        base += 1 if up else -1
        now = end
    rows.sort(key=lambda r: r[0])
    hours = tmp_path / "hours"
    hours.mkdir()
    for h in range(24):
        body = b"".join(r for t, r in rows if h * 3_600_000 <= t < (h + 1) * 3_600_000)
        with gzip.open(hours / f"20251202_btc_{h:02d}.data.gz", "wb") as f:
            f.write(body)
    path = o.replay(hours, tmp_path, "main", "2025-12-02")
    d = json.loads(path.read_text())
    looks = np.fromfile(path.with_suffix(".looks"), "<f8").reshape(-1, 8)
    assert d["records"] == len(rows)
    assert d["looks"] == 23 * 3_600 + 1
    assert (looks[:, 0] >= 3_600).all()
    s = o.day_statistics(d, looks)
    assert s["ends_explained"] == 1.0
    # The small orders are cancelled within 5 s, the large ones hardly.
    assert s["anonymous_auc_cancel"] > 0.9
    assert s["owner_auc_cancel"] > 0.9
    assert s["auc_direction_full"] > 0.9
    assert 0.40 < s["near_life_q50_s"] < 0.50


def test_a_finished_day_is_not_counted_again(tmp_path, monkeypatch):
    (tmp_path / "main-2025-12-02.json").write_text("{}")
    (tmp_path / "main-2025-12-02.looks").write_bytes(b"")
    monkeypatch.setattr(o.subprocess, "run", lambda *a, **k: pytest.fail("ran again"))
    o.replay(tmp_path, tmp_path, "main", "2025-12-02")


def test_a_failed_count_leaves_no_result(binary, tmp_path):
    with pytest.raises(subprocess.CalledProcessError):
        o.replay(tmp_path / "nothing", tmp_path, "main", "2025-12-02")
    assert not (tmp_path / "main-2025-12-02.json").exists()


def test_the_simulators_side_is_the_published_one(tmp_path):
    """docs/evidence/depth-trust.json holds the same seeds' honest weights without a spoofer."""
    try:
        o.depth_trust.find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE") == "1":
            raise
        pytest.skip("depth-trust is not built")
    s = o.simulated(tmp_path)
    assert s["standard"]["anonymous_discount"] == pytest.approx(0.15, abs=0.01)
    assert s["following"]["orders"] > 100_000


def test_the_simulators_shares_by_hand(tmp_path, monkeypatch):
    orders = pd.DataFrame({
        "spoofer": [0, 0, 0, 0, 1], "distance": [0, 1, 2, 3, 0], "quantity_sum": [10, 10, 10, 10, 99],
        "first_anonymous": [0.1, 0.45, 0.5, 0.9, 0.0], "first_owner": [0.12, 0.6, 0.7, 0.8, 0.0],
        "weighted_anonymous": [1, 4, 5, 10, 0], "weighted_owner": [10, 10, 10, 6, 0],
    })
    monkeypatch.setattr(o.depth_trust, "find_binary", lambda: "depth-trust")
    monkeypatch.setattr(o.depth_trust, "simulate", lambda *a: (None, orders))
    s = o.simulated(tmp_path)["standard"]
    assert s == pytest.approx({
        "orders": 4, "anonymous_discount": 0.5, "owner_discount": 0.1,
        "anonymous_first_below_half": 0.5, "owner_first_below_half": 0.25,
        "anonymous_first_flagged": 0.25, "owner_first_flagged": 0.0, "placed_at_best": 0.25,
    })
