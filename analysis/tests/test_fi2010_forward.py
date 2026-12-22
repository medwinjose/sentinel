"""Tests of the FI-2010 targets that start after everything a sample's
features show: the target's definition, its alignment with the files, the
trivial baselines, the ranking scores and whole jobs on synthetic files in
which one feature reveals the next move and another the target."""

import importlib.util
import json
import os

import numpy as np
import pytest
from test_fi2010 import _blocks, _write

from sentinel_analysis.empirical import fi2010 as fi
from sentinel_analysis.empirical import fi2010_benchmark as bm
from sentinel_analysis.empirical import fi2010_forward as fw

HAVE_SKLEARN = importlib.util.find_spec("sklearn") is not None
HAVE_TORCH = importlib.util.find_spec("torch") is not None
if not HAVE_SKLEARN and os.environ.get("SENTINEL_REQUIRE_ML") == "1":
    raise RuntimeError("SENTINEL_REQUIRE_ML=1 but scikit-learn is not installed")
if not HAVE_TORCH and os.environ.get("SENTINEL_REQUIRE_TORCH") == "1":
    raise RuntimeError("SENTINEL_REQUIRE_TORCH=1 but PyTorch is not installed")

K = 2
TARGET_ROW = 50  # reveals the target
AGREE = 0.8  # share of samples in which it does


def test_the_target_starts_after_the_last_known_price():
    mid = np.array([100, 101, 103, 102, 104, 200, 202, 201, 205.0])
    blocks = np.array([0] * 5 + [1] * 4)
    c = fw.forward_change(mid, blocks, 2, known=1)
    want = [
        ((103 + 102) / 2 - 101) / 101,
        ((102 + 104) / 2 - 103) / 103,
        np.nan,
        np.nan,
        np.nan,
        ((201 + 205) / 2 - 202) / 202,
        np.nan,
        np.nan,
        np.nan,
    ]
    assert c == pytest.approx(want, nan_ok=True)
    c0 = fw.forward_change(mid, blocks, 1, known=0)
    assert c0[:4] == pytest.approx([1 / 100, 2 / 101, -1 / 103, 2 / 102])
    assert np.isnan(c0[4]) and c0[5] == pytest.approx(2 / 200) and np.isnan(c0[8])
    # a block shorter than the horizon has no target
    assert np.isnan(fw.forward_change(mid, blocks, 5)).all()


def test_classes_and_threshold():
    y = fw.classes(np.array([2e-5, 1.9e-5, 0.0, -1.9e-5, -2e-5, np.nan]))
    assert y.tolist() == [1, 2, 2, 2, 3, 0]


def test_last_known_move_is_the_step_into_the_known_price():
    mid = np.array([10, 12, 11, 50, 53.0])
    blocks = np.array([0, 0, 0, 1, 1])
    assert fw.last_known_move(mid, blocks, 1).tolist() == [2, -1, 0, 3, 0]
    assert fw.last_known_move(mid, blocks, 0).tolist() == [0, 2, -1, 0, 3]


def test_first_fold_gap_keeps_fitting_targets_out_of_validation():
    stock = np.repeat([0, 1], [200, 300])
    day = np.ones(500, dtype=int)
    fit, val = fw.split(1, day, stock)
    for s in (0, 1):
        idx = np.flatnonzero(stock == s)
        f, v = np.intersect1d(fit, idx), np.intersect1d(val, idx)
        assert len(v) == int(0.2 * len(idx)) and v[-1] == idx[-1]
        assert f[0] == idx[0] and v[0] - f[-1] == fw.FIRST_FOLD_GAP + 1
        assert f[-1] + fw.KNOWN + max(fi.HORIZONS) < v[0]
    day2 = np.repeat([1, 2, 3], [100, 200, 200])
    fit, val = fw.split(3, day2, stock)
    assert set(day2[fit]) == {1, 2} and set(day2[val]) == {3}


def test_auc_is_the_share_of_pairs_in_order():
    rng = np.random.default_rng(2)
    pos = rng.random(60) < 0.4
    s = rng.integers(0, 6, 60).astype(float)
    a, b = s[pos][:, None], s[~pos][None, :]
    assert fw.auc(pos, s) == pytest.approx(((a > b) + 0.5 * (a == b)).mean())
    assert np.isnan(fw.auc(np.ones(3, bool), np.arange(3.0)))


def test_evaluation_ranks_moves_and_directions():
    y = np.array([1, 1, 2, 2, 3, 3])
    s = np.array(
        [[0.8, 0.1, 0.1], [0.5, 0.2, 0.3], [0.2, 0.6, 0.2], [0.1, 0.7, 0.2], [0.1, 0.2, 0.7], [0.3, 0.3, 0.4]]
    )
    rec, pred = fw.from_scores(y, s)
    assert pred.tolist() == [1, 1, 2, 2, 3, 3]
    assert (rec["move_auc"], rec["direction_auc"], rec["f1"]) == (1.0, 1.0, 1.0)
    rec, _ = fw.from_scores(y, s[:, ::-1])
    assert (rec["move_auc"], rec["direction_auc"]) == (1.0, 0.0)


def test_baselines_are_the_training_majority_and_the_last_move():
    b = fw.baselines(np.array([3, 3, 2, 1]), np.array([1, 3, 2, 1]), np.array([2.0, -1.0, 0.0, -3.0]))
    assert b["majority"]["accuracy"] == pytest.approx(1 / 4)
    assert b["majority"]["direction_auc"] == 0.5
    assert b["last_move"]["accuracy"] == pytest.approx(3 / 4)
    assert b["last_move"]["move_auc"] == 1.0
    assert b["last_move"]["direction_auc"] == pytest.approx(1 / 2)


def _market(seed: int, size=(60, 80)) -> dict:
    """Synthetic blocks with prices in ticks: row 86 is the ask's next change
    and TARGET_ROW the sign of the target, right in AGREE of the samples."""
    rng = np.random.default_rng(seed)
    raw = _blocks(rng, size=size)
    for (s, d), m in raw.items():
        n = m.shape[1]
        bid = 2_000 + 400 * s + np.cumsum(rng.choice([-1, 0, 0, 1], size=n))
        ask = bid + 2
        m[4 : fi.FEATURES] = 0.0  # noise would be z-scored back to unit variance
        m[0], m[2] = ask / 1e4, bid / 1e4
        m[fw.ASK_DERIVATIVE] = np.concatenate([np.diff(ask), [0.0]])
        y = fw.classes(fw.forward_change((ask + bid).astype(float), np.zeros(n), K))
        shown = np.where(rng.random(n) < AGREE, y, rng.integers(1, 4, n))
        m[TARGET_ROW] = np.where(shown == 1, 1.0, np.where(shown == 3, -1.0, 0.0))
    return raw


@pytest.fixture(scope="module")
def market(tmp_path_factory):
    tmp = tmp_path_factory.mktemp("fi2010_forward")
    raw = _market(3)
    _write(tmp, raw)
    truth = {
        fold: (
            np.concatenate([np.full(raw[(s, d)].shape[1], d) for s in range(5) for d in range(1, fold + 1)]),
            np.concatenate([np.full(raw[(s, d)].shape[1], s) for s in range(5) for d in range(1, fold + 1)]),
            np.concatenate([np.full(raw[(s, fold + 1)].shape[1], s) for s in range(5)]),
        )
        for fold in fi.FOLDS
    }
    fi.save_layout(fi.Layout(*({f: truth[f][j] for f in truth} for j in range(3)), {}, []), tmp / "layout.npz")
    decimal = tmp / "decimal"
    decimal.mkdir()
    for kind, days in (("Train", range(1, 10)), ("Test", (10,))):
        m = np.hstack([raw[(s, d)] for s in range(5) for d in days])
        lines = ["   ".join(f"{v:.7e}" for v in row) for row in m]
        (decimal / f"{kind}_Dst_NoAuction_DecPre_CF_9.txt").write_text("\n".join(lines) + "\n")
    fw.convert(decimal, tmp / "prices.npz")
    return tmp, raw


def test_convert_refuses_quotes_that_are_not_whole_ticks(market, tmp_path):
    tmp, _ = market
    for kind in ("Train", "Test"):
        m = fi.read_text(tmp / "decimal" / f"{kind}_Dst_NoAuction_DecPre_CF_9.txt")
        m[0, 5] += 0.3e-4
        np.savetxt(tmp_path / f"{kind}_Dst_NoAuction_DecPre_CF_9.txt", m)
    with pytest.raises(ValueError, match="whole"):
        fw.convert(tmp_path, tmp_path / "p.npz")


def test_every_file_finds_its_own_prices_and_shifted_ones_are_refused(market):
    tmp, raw = market
    lay, prices = fi.load_layout(tmp / "layout.npz"), dict(np.load(tmp / "prices.npz"))
    for fold in fi.FOLDS:
        for kind in ("Train", "Test"):
            m = fi.load(tmp, kind, fold)
            q = fw.quotes(prices, lay, fold, kind, m[: fi.FEATURES], fi.labels(m))
            days = range(1, fold + 1) if kind == "Train" else (fold + 1,)
            want = np.hstack([raw[(s, d)][0] for s in range(5) for d in days]) * 1e4
            assert np.array_equal(q[0], np.rint(want))
    m = fi.load(tmp, "Train", 9)
    shifted = {**prices, "Train_quotes": np.roll(prices["Train_quotes"], 1, axis=1)}
    with pytest.raises(ValueError, match="z-scored"):
        fw.quotes(shifted, lay, 9, "Train", m[: fi.FEATURES], fi.labels(m))
    shifted = {**prices, "Train_labels": np.roll(prices["Train_labels"], 1, axis=1)}
    with pytest.raises(ValueError, match="label rows"):
        fw.quotes(shifted, lay, 9, "Train", m[: fi.FEATURES], fi.labels(m))


def test_file_facts_find_the_look_ahead_and_the_targets_definition(market):
    tmp, _ = market
    args = (tmp, tmp / "layout.npz", tmp / "prices.npz")
    signs = fw.lookahead(*args)["ask_derivative_feature"]
    assert signs["from_0_to_1"]["same_sign"] == 1.0
    assert signs["from_0_to_1"]["nonzero_given_change"] == 1.0
    assert all(signs[k]["same_sign"] < 0.7 for k in signs if k != "from_0_to_1")
    facts = fw.target_facts(*args)
    for k in fi.HORIZONS:
        assert facts[f"k{k}"]["sign_agrees_with_definition"] == 1.0
        assert sum(facts[f"k{k}"]["shares_up_stationary_down"]) == pytest.approx(1.0)
        assert facts[f"k{k}"]["median_spread_ticks"] == 2.0
    # at k = 1 a move of the next known price is a move of one tick
    assert facts["k1"]["mean_absolute_change_ticks_when_moved"] == pytest.approx(1.0)


def test_ridge_job_scores_only_samples_with_a_target(market, tmp_path):
    tmp, raw = market
    args = (tmp, tmp / "layout.npz", tmp / "prices.npz", tmp_path)
    fw.run_job(*args, 3, K, "ridge")
    rec = json.loads((tmp_path / bm.job_name(3, K, "ridge")).read_text())
    lost = K + fw.KNOWN
    n = {d: sum(raw[(s, d)].shape[1] for s in range(5)) - 5 * lost for d in range(1, 11)}
    assert rec["test_samples"] == n[4] == int(np.sum(rec["confusion"]))
    assert rec["fit_samples"] == n[1] + n[2] and rec["validation_samples"] == n[3]
    assert rec["refit_samples"] == n[1] + n[2] + n[3]
    assert rec["test"]["direction_auc"] > 0.85
    assert rec["permuted"]["accuracy"] < rec["test"]["accuracy"] - 0.1
    # the scored model is refitted on every training day
    data = fw.fold_data(*args[:3], 3, K)
    tr, te = data["Train"], data["Test"]
    use, scored = tr["y"] > 0, te["y"] > 0
    model = bm.Ridge(rec["chosen"]).fit(tr["X"][use], tr["y"][use])
    want, _ = fw.from_scores(te["y"][scored], fw.class_scores(model, te["X"][scored]))
    assert rec["test"]["direction_auc"] == pytest.approx(want["direction_auc"], abs=1e-6)
    # the walk's steps are independent: the last known move says nothing
    assert abs(rec["baselines"]["last_move"]["direction_auc"] - 0.5) < 0.15
    # a finished job is not run again
    before = (tmp_path / bm.job_name(3, K, "ridge")).stat().st_mtime_ns
    fw.run_job(*args, 3, K, "ridge")
    assert (tmp_path / bm.job_name(3, K, "ridge")).stat().st_mtime_ns == before


@pytest.mark.skipif(not HAVE_SKLEARN, reason="scikit-learn not installed")
def test_a_target_based_at_the_input_leaks_through_the_derivative(market, tmp_path, monkeypatch):
    monkeypatch.setattr(bm, "TREE_GRID", bm.TREE_GRID[:1])
    monkeypatch.setattr(bm, "TREE_ITER", 30)
    monkeypatch.setattr(bm, "MIN_SAMPLES_LEAF", 5)
    tmp, _ = market
    args = (tmp, tmp / "layout.npz", tmp / "prices.npz", tmp_path)
    fw.run_job(*args, 3, 1, "tree")
    for v in fw.VARIANTS:
        fw.run_variant(*args, 3, 1, v)
    out = {v: json.loads((tmp_path / fw.variant_name(3, 1, v)).read_text())["test"] for v in fw.VARIANTS}
    main = json.loads((tmp_path / bm.job_name(3, 1, "tree")).read_text())["test"]
    assert out["all"]["f1"] > 0.95
    assert out["static"]["f1"] < 0.8
    assert main["f1"] < 0.8


@pytest.mark.skipif(not HAVE_TORCH, reason="PyTorch not installed")
def test_sequence_network_job(market, tmp_path, monkeypatch):
    from sentinel_analysis.empirical import fi2010_deep as dp

    monkeypatch.setattr(dp, "BATCH", 16)
    monkeypatch.setattr(dp, "WINDOW", 8)
    tmp, raw = market
    args = (tmp, tmp / "layout.npz", tmp / "prices.npz", tmp_path)
    fw.run_deep_job(*args, 3, K, "cpu", max_epochs=6)
    rec = json.loads((tmp_path / dp.job_name(3, K)).read_text())
    assert rec["test_samples"] == sum(raw[(s, 4)].shape[1] for s in range(5)) - 5 * (K + fw.KNOWN)
    assert rec["test"]["direction_auc"] > 0.75
    assert len(rec["refit_history"]) == rec["chosen"]["epochs"]


def _results(model_f1, model_auc, last_auc=0.4):
    noise = np.linspace(-0.01, 0.01, 9)
    res = {}
    for fam in fw.MODELS:
        for k in fi.HORIZONS:
            for i, f in enumerate(fi.FOLDS):
                t = {"f1": model_f1 + noise[i], "direction_auc": model_auc + noise[i]}
                res[(fam, k, f)] = {"test": t, "permuted": {"f1": 0.2, "direction_auc": 0.5}}
                if fam == "ridge":
                    res[(fam, k, f)]["baselines"] = {
                        "majority": {"f1": 0.30},
                        "last_move": {"f1": 0.35, "direction_auc": last_auc},
                    }
    return res


def test_skill_is_measured_against_the_better_baseline():
    s = fw.skill(_results(0.40, 0.65))
    assert s["comparisons"] == 50
    for r in s["rows"]:
        want = 0.05 if r["metric"] == "f1" else 0.65 - 0.6  # 0.4 read the other way
        assert r["difference_mean"] == pytest.approx(want)
        assert r["holm_reject"]
    s = fw.skill(_results(0.33, 0.55))
    assert not any(r["holm_reject"] for r in s["rows"])
    assert fw.skill(_results(0.33, 0.55, last_auc=0.5))["rows"][1]["difference_mean"] > 0


def test_ridge_family_and_shuffled_control():
    res = _results(0.40, 0.65)
    r = fw.against_ridge(res)
    assert r["comparisons"] == 20 and not any(x["holm_reject"] for x in r["rows"])
    c = fw.shuffled_control(res)
    assert all(v["passed"] and v["direction_passed"] for v in c.values())
    for f in fi.FOLDS:
        for k in fi.HORIZONS:
            res[("tree", k, f)]["permuted"]["direction_auc"] = 0.53 + 0.001 * f
            res[("ridge", k, f)]["permuted"]["direction_auc"] = 0.53 + 0.2 * (-1) ** f
    c = fw.shuffled_control(res)
    assert not c["tree"]["direction_passed"]
    assert c["ridge"]["direction_passed"]  # its interval over folds holds 0.5
