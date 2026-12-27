"""The daily volatility study on archives, prices and series whose answer is known."""

import gzip
import io
import json
import math
import tarfile

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis.empirical import volatility_daily as v


def record(time: str, px: str, sz: str = "0.5", coin: str = "BTC", oid: int = 1) -> str:
    return (f'{{"coin":"{coin}","side":"B","time":"{time}","px":"{px}","sz":"{sz}","hash":"0xab",'
            f'"trade_dir_override":"Na","side_info":[{{"user":"0xsecret","oid":{oid}}}]}}')


def archive(folder, day: str, hours: dict[str, list[str]]) -> None:
    with tarfile.open(folder / f"trades_{day[:4]}_{day[4:6]}.tar", "w") as tar:
        for name, lines in hours.items():
            data = gzip.compress(("\n".join(lines) + "\n").encode())
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))


def test_only_the_days_btc_trades_leave_the_archive_each_once(tmp_path):
    first = record("2025-10-01T00:00:01.5", "100.0")
    early = record("2025-10-01T00:00:01.25", "99.0", "2")
    twin = record("2025-10-01T00:00:01.5", "100.0", oid=2)
    archive(tmp_path, "20251001", {
        # Out of order, a repeated stretch, another coin, another day.
        "20251001/1.gz": [first, twin, record("2025-10-01T00:00:01.9", "7", coin="ETH"), early, first,
                          record("2025-10-02T00:00:01.9", "500.0")],
        "20251001/10.gz": [record("2025-10-01T23:59:59.999999999", "101.5", "1"), "not a record"],
        "20251002/1.gz": [record("2025-10-01T00:00:03", "300.0")]})
    v.extract_day(tmp_path / "trades_2025_10.tar", "20251001", tmp_path)
    s = np.load(tmp_path / "20251001.npy")
    assert s.shape == (86_400, 3)
    assert s[1].tolist() == [100.0, 3.0, 3.0]
    assert s[86_399].tolist() == [101.5, 1.0, 1.0]
    assert np.isfinite(s[:, 0]).sum() == 2 and s[:, 1].sum() == 4
    assert b"secret" not in (tmp_path / "20251001.npy").read_bytes()


def walk(seed: int, per_second: float, jump: float = 0.0) -> np.ndarray:
    steps = 1e-4 * per_second * np.random.default_rng(seed).standard_normal(v.SECONDS)
    steps[40_000] += 1e-4 * jump
    return np.column_stack([1e5 * np.exp(np.cumsum(steps)), np.ones((v.SECONDS, 2))])


def test_the_measures_of_a_random_walk():
    m = pd.DataFrame([v.day_measures(walk(i, 0.5), 1e5) for i in range(40)]).mean()
    want = 0.25 * v.SECONDS
    assert m["rv"] == pytest.approx(want, rel=0.04)
    assert m["bv"] == pytest.approx(want, rel=0.04)
    one = v.day_measures(walk(3, 0.5), 1e5)
    assert one["up"] + one["down"] == pytest.approx(one["rv"], rel=1e-12)
    assert one["share"] == 1.0
    assert one["return"] == pytest.approx(1e4 * math.log(walk(3, 0.5)[-1, 0] / 1e5))
    # A jump of 300 adds its square to one measure and little to the other.
    jumped = v.day_measures(walk(3, 0.5, 300.0), 1e5)
    assert jumped["rv"] - one["rv"] == pytest.approx(300**2, rel=0.2)
    assert jumped["bv"] - one["bv"] < 0.25 * 300**2


def test_a_hole_is_neither_bridged_nor_counted():
    seconds = walk(5, 0.5)
    whole = v.day_measures(seconds, 1e5)
    # Prices of the hole are unknown; the price has moved far when it ends.
    seconds[30_000:36_000, 0] = np.nan
    seconds[36_000:, 0] *= 1.05
    m = v.day_measures(seconds, 1e5)
    # 6,000 s less the 60 s for which a price stays known, twice: at either end of a return.
    lost = (6_000 - v.FRESH + v.STEP) / (v.SECONDS - v.STEP)
    assert m["share"] == pytest.approx(1 - lost, abs=1e-6)
    assert m["rv"] == pytest.approx(whole["rv"], rel=0.05)
    seconds[30_000:39_000, 0] = np.nan
    m = v.day_measures(seconds, 1e5)
    assert m["share"] < 0.9 and math.isnan(m["rv"]) and math.isfinite(m["return"])


def test_lags_use_the_days_before_and_need_two_thirds_of_them():
    rv = np.arange(1.0, 41.0)
    assert v.lagged(rv, 30) == pytest.approx([math.log(30), math.log(28), math.log(19.5)])
    rv[25:27] = np.nan
    assert math.isnan(v.lagged(rv, 30)[1])          # three of five are fewer than two thirds
    rv[25] = 26.0
    assert v.lagged(rv, 30)[1] == pytest.approx(math.log((26 + 28 + 29 + 30) / 4))
    assert math.isnan(v.lagged(rv, 21)[2])


def test_the_future_changes_no_forecast():
    table = v.simulate_table(np.random.default_rng(1))
    whole = v.forecasts(table)
    assert len(whole) == 123 - 52 and list(whole.columns) == ["day", "rv", *v.MODELS]
    later = table.copy()
    later.loc[80:, ["rv", "bv", "up", "down", "return"]] *= 7.0
    changed = v.forecasts(later)
    same = whole["day"] <= table["day"][80]
    pd.testing.assert_frame_equal(whole.loc[same, list(v.MODELS)], changed.loc[same, list(v.MODELS)])
    assert not np.allclose(whole.loc[~same, "har"], changed.loc[~same, "har"])


def test_the_autoregression_is_the_least_squares_one_with_the_lognormal_mean():
    table = v.simulate_table(np.random.default_rng(2))
    h, coef = v.forecast_log_linear(table, 100, "har")
    rv = table["rv"].to_numpy()
    x = np.array([[1, *(math.log(rv[t - w:t].mean()) for w in (1, 5, 22))] for t in range(22, 101)])
    y = np.log(rv[22:100])
    want = np.linalg.solve(x[:-1].T @ x[:-1], x[:-1].T @ y)
    s2 = ((y - x[:-1] @ want) ** 2).sum() / (78 - 4)
    assert coef == pytest.approx(want)
    assert h == pytest.approx(math.exp(x[-1] @ want + s2 / 2))
    # Without jumps the jump term is 0 and changes nothing; the parts of the variance come in.
    assert v.row(table, 50, "har_jump") == pytest.approx([*v.row(table, 50, "har"), 0.0])
    half = math.log(rv[49] / 2)
    assert v.row(table, 50, "har_semi")[:3] == pytest.approx([1.0, half, half])
    table.loc[49, "bv"] = rv[49] / 3
    assert v.row(table, 50, "har_jump")[-1] == pytest.approx(math.log(3))


def test_the_test_statistic_by_hand():
    d = np.array([1.0, 2.0, 0.0, 3.0, 1.0, 2.0, 0.0, 3.0])
    e, n = d - 1.5, 8
    s = e @ e + 2 * sum((1 - k / 5) * (e[k:] @ e[:-k]) for k in range(1, 5))
    r = v.small_sample_test(d)
    assert r["t"] == pytest.approx(1.5 / (math.sqrt(s) / n) * math.sqrt(7 / 8))
    assert r["p"] == pytest.approx(2 * v.stats.t.sf(abs(r["t"]), 7))


def test_a_better_forecast_is_found_and_an_equal_one_is_not():
    rng = np.random.default_rng(3)
    n = 200
    truth = np.exp(rng.normal(8, 0.5, n))
    f = pd.DataFrame({"day": [str(i) for i in range(n)], "rv": truth * np.exp(rng.normal(0, 0.3, n))})
    for m in v.MODELS:
        f[m] = truth * np.exp(rng.normal(0, 0.05, n))
    f["last"] = truth * np.exp(rng.normal(0, 0.6, n))
    r = v.judge(f)
    found = {k: t["finding"] for k, t in r["tests_qlike"].items()}
    assert found.pop("har less last") == "lower"
    assert set(found.values()) == {"no difference shown"}
    assert r["confidence_set_p"]["qlike"]["last"] < 0.1 <= r["confidence_set_p"]["qlike"]["har"]
    t = r["tests_qlike"]["har less last"]
    assert t["interval"][0] < t["mean"] < t["interval"][1] < 0


def test_five_weak_differences_do_not_pass_together(monkeypatch):
    monkeypatch.setattr(v, "small_sample_test", lambda d: {"mean": -1.0, "t": -2.4, "p": 0.02})
    monkeypatch.setattr(v, "block_interval", lambda d, rng: [-2.0, -0.1])
    f = pd.DataFrame({"day": ["a", "b", "c", "d", "e", "f"], "rv": 1.0,
                      **{m: 1.0 + i for i, m in enumerate(v.MODELS)}})
    monkeypatch.setattr(v, "confidence_set", lambda *a: np.ones(len(v.MODELS)))
    assert {t["finding"] for t in v.judge(f)["tests_qlike"].values()} == {"no difference shown"}


def test_blocks_reach_the_last_day():
    assert v.block_interval(np.arange(5.0), np.random.default_rng(1)) == [2.0, 2.0]


def test_the_study_runs_from_the_files(tmp_path, monkeypatch):
    monkeypatch.setattr(v, "DAYS", v.DAYS[:70])
    rng = np.random.default_rng(4)
    for i, d in enumerate(v.DAYS):
        s = walk(100 + i, 0.5 * math.exp(0.3 * rng.standard_normal()))
        if i == 60:
            s[:50_000, 0] = np.nan
        np.save(tmp_path / f"{d}.npy", s)
    out = tmp_path / "r.json"
    v.main(["analyse", "--work", str(tmp_path), "--out", str(out)])
    r = json.loads(out.read_text(encoding="utf-8"))
    assert (r["days"], r["days_counted"], r["days_left_out"]) == (70, 69, [v.DAYS[60]])
    # Days 52 to 69 less the one left out and the one after it.
    assert r["forecasts"] == 16
