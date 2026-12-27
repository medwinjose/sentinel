"""Tests of the learned depth weights on looks whose answer is known."""

from __future__ import annotations

import json

import numpy as np
import pytest

from sentinel_analysis.empirical import learned_depth as m
from sentinel_analysis.empirical.order_level import direction_auc

TRUE = np.array([0.0, 0.8, -0.5, 0.0, 0.3, 0.0])


def looks_of(seed: int, n: int = 6_000, strength: float = 1.0) -> tuple[np.ndarray, np.ndarray]:
    """A day in which every second's price change follows the depth at the look before."""
    rng = np.random.default_rng(seed)
    lots = np.round(np.exp(rng.normal(2.0, 1.0, (n, 2 * m.DISTANCES))))
    x = np.log1p(lots[:, :6]) - np.log1p(lots[:, 6:])
    up = rng.random(n) < 1 / (1 + np.exp(-strength * x @ TRUE))
    mid2 = 200_000 + 2 * np.concatenate([[0], np.cumsum(np.where(up, 1, -1))[:-1]])
    return np.column_stack([np.arange(n, dtype=float), mid2, lots]), up


def write_days(folder, strength: float = 1.0) -> None:
    for day in range(m.JUDGED[0] - m.FITTED_ON, 32):
        rows, _ = looks_of(day, strength=strength)
        rows.astype("<f8").tofile(folder / f"distances-{m.day_name(day)}.looks")
        b, a = rows[:, 2:8].sum(axis=1), rows[:, 8:].sum(axis=1)
        full = (b - a) / (b + a)
        # The published weights stand in as a signal of no use.
        noise = np.random.default_rng(100 + day).normal(size=len(rows))
        old = np.column_stack([rows[:, :2], full, noise, full, b + a, b + a, b + a])
        old.astype("<f8").tofile(folder / f"main-{m.day_name(day)}.looks")


def test_the_weights_come_back():
    rows, up = looks_of(1, n=60_000)
    b = m.fit(m.features(rows), np.where(up, 1.0, -1.0))
    assert np.abs(b - TRUE).max() < 0.04
    # Looks without a direction are left out, and the penalty pulls towards 0.
    y = np.where(up, 1.0, -1.0)
    y[::2] = 0.0
    assert np.allclose(m.fit(m.features(rows), y), m.fit(m.features(rows)[1::2], y[1::2]))
    assert np.abs(m.fit(m.features(rows), np.where(up, 1.0, -1.0), 1e7)).max() < 0.02


def test_bids_count_for_a_rise_and_offers_against_it():
    row = np.array([[0.0, 0.0, 3, 0, 0, 0, 0, 7, 1, 0, 0, 0, 0, 0]])
    assert np.allclose(m.features(row)[0], [np.log(4) - np.log(2), 0, 0, 0, 0, np.log(8)])


def test_a_day_is_judged_with_the_weights_of_the_days_before(tmp_path):
    write_days(tmp_path)
    r = m.judge_day(tmp_path, tmp_path, 20)
    before = [looks_of(d)[0] for d in (17, 18, 19)]
    directions = [m.next_direction(x[:, 1], x[:, 0]) for x in before]
    b = m.fit(np.concatenate([m.features(x) for x in before]), np.concatenate(directions))
    assert np.allclose(r["weights"], b)
    rows, _ = looks_of(20)
    want = direction_auc(m.features(rows) @ b, m.next_direction(rows[:, 1], rows[:, 0]))
    assert r["learned"] == pytest.approx(want)
    old = np.fromfile(tmp_path / f"main-{m.day_name(20)}.looks", "<f8").reshape(-1, 8)
    y = m.next_direction(rows[:, 1], rows[:, 0])
    assert r["full"] == pytest.approx(direction_auc(old[:, 2], y))
    assert r["anonymous"] == pytest.approx(direction_auc(old[:, 3], y))
    assert r["learned_less_full"] == pytest.approx(r["learned"] - r["full"])
    # What comes later changes nothing.
    rows, _ = looks_of(999)
    rows.astype("<f8").tofile(tmp_path / f"distances-{m.day_name(21)}.looks")
    assert m.judge_day(tmp_path, tmp_path, 20) == r


def test_known_differences_are_found_and_noise_is_not(tmp_path):
    write_days(tmp_path)
    out = tmp_path / "r.json"
    m.main(["analyse", "--work", str(tmp_path), "--looks", str(tmp_path), "--out", str(out)])
    r = json.loads(out.read_text(encoding="utf-8"))
    assert len(r["days"]) == 15 and r["days"][0] == "2025-12-17" and r["days"][-1] == "2025-12-31"
    assert {k: v["finding"] for k, v in r["tests"].items()} == {
        "learned_less_full": "higher", "learned_less_anonymous": "higher"}
    write_days(tmp_path, strength=0.0)
    r = m.analyse(tmp_path, tmp_path)
    assert {v["finding"] for v in r["tests"].values()} == {"no difference shown"}


def test_two_weak_differences_do_not_pass_together(tmp_path, monkeypatch):
    """Each has p near 0.04 and an interval above 0; two such tests need 0.025."""
    d = np.random.default_rng(3).normal(size=len(m.JUDGED))
    d = (d - d.mean()) / d.std(ddof=1) + 2.26 / np.sqrt(len(d))
    row = {"learned": 0.6, "full": 0.5, "anonymous": 0.5, "weights": [0.0] * 6}
    monkeypatch.setattr(m, "judge_day", lambda work, looks, day: {
        **row, "learned_less_full": d[day - 17], "learned_less_anonymous": d[day - 17]})
    r = m.analyse(tmp_path, tmp_path)
    for k in m.TESTS:
        assert 0.025 < r["tests"][k]["p"] < 0.05 and r["statistics"][k]["bootstrap"][0] > 0
        assert r["tests"][k]["finding"] == "no difference shown"
        assert r["tests"][k]["days_above"] == (d > 0).sum() != (d < 0).sum()


def test_replays_that_do_not_match_are_refused(tmp_path):
    write_days(tmp_path)
    path = tmp_path / f"main-{m.day_name(20)}.looks"
    old = np.fromfile(path, "<f8").reshape(-1, 8)
    old[5, 1] += 1
    old.tofile(path)
    with pytest.raises(ValueError, match="different times"):
        m.judge_day(tmp_path, tmp_path, 20)
