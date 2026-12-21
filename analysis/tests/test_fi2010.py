"""Tests of the FI-2010 layout recovery and the benchmark's splits, labels,
metrics, permutation control and ridge regression, on synthetic fold files
built the way the dataset's files are: stocks one after another, each
stock's days in order, each fold z-scored on its own training file."""

import importlib.util
import json
import os

import numpy as np
import pytest

from sentinel_analysis.empirical import fi2010 as fi
from sentinel_analysis.empirical import fi2010_benchmark as bm

HAVE_SKLEARN = importlib.util.find_spec("sklearn") is not None
if not HAVE_SKLEARN and os.environ.get("SENTINEL_REQUIRE_ML") == "1":
    raise RuntimeError("SENTINEL_REQUIRE_ML=1 but scikit-learn is not installed")


def _blocks(rng, signal_k=None, size=(25, 45), noise=1.0):
    """Raw blocks (stock, day) -> 149 × n, distinct price levels per stock;
    `noise` scales the features that are neither prices nor the signal."""
    other = np.setdiff1d(np.arange(fi.FEATURES), fi.PRICE_ROWS)
    raw = {}
    for s in range(fi.STOCKS):
        for d in range(1, 11):
            n = int(rng.integers(*size))
            X = rng.normal(size=(fi.FEATURES, n))
            X[other] *= noise
            X[list(fi.PRICE_ROWS)] += 10.0 * s
            X[140:144] = 0.0  # constant rows, as in the data
            lab = rng.integers(1, 4, size=(len(fi.HORIZONS), n)).astype(float)
            if signal_k is not None:
                h = fi.HORIZONS.index(signal_k)
                X[7:10] = 0.1 * rng.normal(size=(3, n))
                X[7 + lab[h].astype(int) - 1, np.arange(n)] += 1.0
            raw[(s, d)] = np.vstack([X, lab])
    return raw


def _write(tmp, raw):
    truth = {}
    for fold in fi.FOLDS:
        keys = [(s, d) for s in range(fi.STOCKS) for d in range(1, fold + 1)]
        train = np.hstack([raw[k] for k in keys])
        test = np.hstack([raw[(s, fold + 1)] for s in range(fi.STOCKS)])
        mu = train[: fi.FEATURES].mean(axis=1, keepdims=True)
        sd = train[: fi.FEATURES].std(axis=1, keepdims=True)
        sd[sd == 0] = 1.0

        def norm(m):
            return np.vstack([(m[: fi.FEATURES] - mu) / sd, m[fi.FEATURES :]])

        np.save(tmp / f"{fi.file_name('Train', fold)}.npy", norm(train))
        np.save(tmp / f"{fi.file_name('Test', fold)}.npy", norm(test))
        truth[fold] = (
            np.concatenate([np.full(raw[k].shape[1], k[1]) for k in keys]),
            np.concatenate([np.full(raw[k].shape[1], k[0]) for k in keys]),
            np.concatenate([np.full(raw[(s, fold + 1)].shape[1], s) for s in range(fi.STOCKS)]),
        )
    return truth


@pytest.fixture(scope="module")
def synthetic(tmp_path_factory):
    tmp = tmp_path_factory.mktemp("fi2010")
    raw = _blocks(np.random.default_rng(5))
    truth = _write(tmp, raw)
    lay = fi.layout(tmp, fit_columns=20)
    return tmp, truth, lay


def test_read_text_reads_columns_as_samples(tmp_path):
    m = np.arange(149 * 3, dtype=float).reshape(149, 3)
    p = tmp_path / "f.txt"
    p.write_text("\n".join("   ".join(f"{v:.7e}" for v in row) for row in m) + "\n")
    assert np.array_equal(fi.read_text(p), m)
    p.write_text("1 2\n3 4\n")
    with pytest.raises(ValueError):
        fi.read_text(p)


def test_labels_rows_are_the_horizons_in_order():
    m = np.zeros((149, 4))
    for h in range(5):
        m[144 + h] = h % 3 + 1
    lab = fi.labels(m)
    assert lab.shape == (5, 4)
    assert [int(lab[h, 0]) for h in range(5)] == [1, 2, 3, 1, 2]
    m[146, 0] = 4
    with pytest.raises(ValueError):
        fi.labels(m)


def test_layout_recovers_every_day_and_stock(synthetic):
    _, truth, lay = synthetic
    for fold in fi.FOLDS:
        day, stock, test_stock = truth[fold]
        assert np.array_equal(lay.train_day[fold], day), fold
        assert np.array_equal(lay.train_stock[fold], stock), fold
        assert np.array_equal(lay.test_stock[fold], test_stock), fold
    assert lay.split_check == [[0, 0, 0, 0]] * 8
    assert all(m.ambiguous == 0 for m in lay.merges.values())


def test_stock_split_is_the_best_split_into_non_empty_blocks():
    from itertools import combinations

    rng = np.random.default_rng(11)
    rows = (0, 1)
    for _ in range(40):
        n = int(rng.integers(5, 11))
        test = rng.normal(size=(fi.FEATURES, n))
        cen = rng.normal(size=(fi.STOCKS, fi.FEATURES))
        cost = ((test[list(rows)].T[:, None, :] - cen[None, :, list(rows)]) ** 2).sum(axis=2)

        def total(cuts):
            edges = (0, *cuts, n)
            return sum(cost[edges[s] : edges[s + 1], s].sum() for s in range(fi.STOCKS))

        best = min(combinations(range(1, n), fi.STOCKS - 1), key=total)
        got = tuple(fi.split_stocks(test, cen, rows).tolist())
        assert total(got) == pytest.approx(total(best))
        assert all(b > a for a, b in zip((0, *got), (*got, n)))


def test_direction_agreement_tells_forward_from_backward_labels():
    rng = np.random.default_rng(4)
    mid = np.cumsum(rng.choice([-1.0, 0.0, 1.0], size=400))
    k = 3
    c = np.concatenate([[0.0], np.cumsum(mid)])
    fwd = np.full(400, 2)
    back = np.full(400, 2)
    i = np.arange(400 - k)
    ch = (c[i + k + 1] - c[i + 1]) / k - mid[i]
    fwd[i] = np.where(ch > 0, 1, np.where(ch < 0, 3, 2))
    j = np.arange(k, 400)
    ch = (c[j + 1] - c[j - k + 1]) / k - mid[j - k]
    back[j] = np.where(ch > 0, 1, np.where(ch < 0, 3, 2))
    a = fi.direction_agreement(mid, fwd, k)
    assert a["forward"][0] == a["forward"][1]
    assert a["backward"][0] < 0.8 * a["backward"][1]
    b = fi.direction_agreement(mid, back, k)
    assert b["backward"][0] == b["backward"][1]
    assert b["forward"][0] < 0.8 * b["forward"][1]


def test_merge_refuses_a_column_from_neither_file(synthetic):
    tmp, _, _ = synthetic
    t = fi.load(tmp, "Train", 3).copy()
    t[50, 60] += 1.0
    with pytest.raises(ValueError):
        fi.merge(t, fi.load(tmp, "Train", 2), fi.load(tmp, "Test", 2), fit_columns=20)


def test_layout_cache_round_trip(synthetic, tmp_path):
    _, _, lay = synthetic
    fi.save_layout(lay, tmp_path / "l.npz")
    back = fi.load_layout(tmp_path / "l.npz")
    for fold in fi.FOLDS:
        assert np.array_equal(back[fold][0], lay.train_day[fold])
        assert np.array_equal(back[fold][2], lay.test_stock[fold])


def test_validation_is_the_last_training_day(synthetic):
    _, truth, _ = synthetic
    day, stock, _ = truth[4]
    fit, val = bm.validation_split(4, day, stock)
    assert set(day[fit]) == {1, 2, 3}
    assert set(day[val]) == {4}
    assert len(fit) + len(val) == len(day)


def test_first_fold_validates_on_each_stocks_last_fifth_after_a_gap(synthetic):
    _, truth, _ = synthetic
    day, stock, _ = truth[1]
    fit, val = bm.validation_split(1, day, stock)
    assert not set(fit) & set(val)
    for s in range(fi.STOCKS):
        idx = np.flatnonzero(stock == s)
        nv = int(np.floor(0.2 * len(idx)))
        assert np.array_equal(np.intersect1d(val, idx), idx[len(idx) - nv :])
        assert np.array_equal(np.intersect1d(fit, idx), idx[: len(idx) - nv - bm.GAP])


def test_permutation_stays_inside_blocks():
    y = np.array([1] * 30 + [3] * 30 + [2] * 30, dtype=np.int8)
    blocks = np.repeat([0, 1, 2], 30)
    y[::7] = 2
    out = bm.permute_within(y, blocks, np.random.default_rng(1))
    assert not np.array_equal(out, y)
    for b in range(3):
        assert np.array_equal(np.sort(out[blocks == b]), np.sort(y[blocks == b]))


def test_control_blocks_are_stock_day_pairs():
    day = np.array([1, 1, 2, 2, 3, 3])
    stock = np.array([0, 4, 0, 4, 0, 4])
    b = bm.control_blocks(day, stock)
    assert len(set(b.tolist())) == 6
    assert bm.control_blocks(np.array([2, 2]), np.array([3, 3])).tolist() == [23, 23]


def test_scores_are_the_unweighted_mean_over_classes():
    c = np.array([[5, 1, 0], [2, 3, 1], [0, 0, 4]])
    p = np.array([5 / 7, 3 / 4, 4 / 5])
    r = np.array([5 / 6, 3 / 6, 4 / 4])
    f = 2 * p * r / (p + r)
    s = bm.scores(c)
    assert s["accuracy"] == pytest.approx(12 / 16)
    assert s["precision"] == pytest.approx(p.mean())
    assert s["recall"] == pytest.approx(r.mean())
    assert s["f1"] == pytest.approx(f.mean())
    # a class never predicted counts as precision 0, not as missing
    s = bm.scores(np.array([[3, 0, 0], [2, 0, 0], [0, 0, 4]]))
    assert s["precision"] == pytest.approx((3 / 5 + 0 + 1) / 3)


def test_confusion_counts_true_rows_and_predicted_columns():
    c = bm.confusion(np.array([1, 1, 2, 3]), np.array([1, 2, 2, 1]))
    assert c.tolist() == [[1, 1, 0], [0, 1, 0], [1, 0, 0]]


def test_ridge_matches_the_closed_form_with_an_intercept():
    rng = np.random.default_rng(3)
    X = rng.normal(size=(200, 6)).astype(np.float32)
    y = rng.integers(1, 4, size=200)
    m = bm.Ridge(0.5).fit(X, y, chunk=7)
    T = -np.ones((200, 3))
    T[np.arange(200), y - 1] = 1
    X64 = X.astype(np.float64)
    Xc = X64 - X64.mean(axis=0)
    W = np.linalg.solve(Xc.T @ Xc + 0.5 * np.eye(6), Xc.T @ (T - T.mean(axis=0)))
    assert np.allclose(m.W, W, atol=1e-8)
    assert np.allclose(m.b, T.mean(axis=0) - X64.mean(axis=0) @ W, atol=1e-8)
    out = X.astype(np.float64) @ W + m.b
    assert np.array_equal(m.predict(X), np.argmax(out, axis=1) + 1)


def test_significant_rounding():
    v = bm.significant(np.array([123456789.0, 0.000123456789, -0.0, -1e-30]))
    assert v.tolist() == [123457000.0, 0.000123457, 0.0, -1e-30]
    assert str(bm.significant(np.array([-0.0]))[0]) == "0.0"


def test_comparisons_use_holm_over_every_row():
    summ = {"ridge": {}, "a": {}, "b": {}}
    for k in fi.HORIZONS:
        summ["ridge"][f"k{k}"] = {"f1_by_fold": [0.4] * 9}
        summ["a"][f"k{k}"] = {"f1_by_fold": [0.5, 0.51, 0.49, 0.5, 0.52, 0.5, 0.48, 0.5, 0.51]}
        summ["b"][f"k{k}"] = {"f1_by_fold": [0.39, 0.41, 0.40, 0.42, 0.38, 0.4, 0.4, 0.41, 0.39]}
    res = bm.comparisons(summ, ("a", "b"))
    assert res["comparisons"] == 10
    a = [r for r in res["rows"] if r["family"] == "a"]
    b = [r for r in res["rows"] if r["family"] == "b"]
    assert all(r["holm_reject"] for r in a)
    assert not any(r["holm_reject"] for r in b)
    assert a[0]["difference_mean"] == pytest.approx(0.1011111, abs=1e-6)


def test_leakage_control_needs_mean_and_pairs():
    res = {}
    for fam in bm.FAMILIES:
        for k in fi.HORIZONS:
            for f in fi.FOLDS:
                res[(fam, k, f)] = {"test": {"f1": 0.45}, "permuted": {"f1": 0.30}}
    assert all(v["passed"] for v in bm.leakage_control(res).values())
    res[("tree", 1, 1)]["permuted"]["f1"] = 0.5
    assert bm.leakage_control(res)["tree"]["passed"]
    res[("tree", 2, 1)]["permuted"]["f1"] = 0.5
    assert not bm.leakage_control(res)["tree"]["passed"]


@pytest.fixture(scope="module")
def signal_files(tmp_path_factory):
    """Fold files whose features 7–9 encode the k = 5 label; other labels
    are noise."""
    tmp = tmp_path_factory.mktemp("fi2010_signal")
    raw = _blocks(np.random.default_rng(9), signal_k=5, size=(60, 80))
    _write(tmp, raw)
    lay = fi.layout(tmp, fit_columns=20)
    fi.save_layout(lay, tmp / "layout.npz")
    return tmp


def test_job_uses_the_labels_of_its_own_horizon(signal_files, tmp_path):
    tmp = signal_files
    for k in (5, 1, 3):
        bm.run_job(tmp, tmp / "layout.npz", tmp_path, 2, k, "ridge")
    rec = {k: json.loads((tmp_path / bm.job_name(2, k, "ridge")).read_text()) for k in (5, 1, 3)}
    assert rec[5]["test"]["f1"] > 0.95
    assert rec[1]["test"]["f1"] < 0.5
    assert rec[3]["test"]["f1"] < 0.5
    # the permuted control loses the signal
    assert rec[5]["permuted"]["f1"] < 0.5
    # the chosen setting is the first best on validation F1
    for k in (5, 1, 3):
        f1s = [g["validation"]["f1"] for g in rec[k]["grid"]]
        assert rec[k]["chosen"] == rec[k]["grid"][f1s.index(max(f1s))]["setting"]
    # the scored model is refitted on the whole training file
    tr, te = fi.load(tmp, "Train", 2), fi.load(tmp, "Test", 2)
    h = fi.HORIZONS.index(1)
    X = tr[: fi.FEATURES].T.astype(np.float32)
    model = bm.Ridge(rec[1]["chosen"]).fit(X, fi.labels(tr)[h])
    pred = model.predict(te[: fi.FEATURES].T.astype(np.float32))
    assert bm.confusion(fi.labels(te)[h], pred).tolist() == rec[1]["confusion"]
    # a finished job is not run again
    before = (tmp_path / bm.job_name(2, 5, "ridge")).stat().st_mtime_ns
    bm.run_job(tmp, tmp / "layout.npz", tmp_path, 2, 5, "ridge")
    assert (tmp_path / bm.job_name(2, 5, "ridge")).stat().st_mtime_ns == before


@pytest.mark.skipif(not HAVE_SKLEARN, reason="scikit-learn not installed")
def test_every_family_runs_and_finds_the_signal(signal_files, tmp_path, monkeypatch):
    tmp = signal_files
    monkeypatch.setattr(bm, "LOGISTIC_GRID", bm.LOGISTIC_GRID[-1:])
    monkeypatch.setattr(bm, "TREE_GRID", bm.TREE_GRID[:1])
    monkeypatch.setattr(bm, "TREE_ITER", 30)
    monkeypatch.setattr(bm, "NET_GRID", bm.NET_GRID[:1])
    monkeypatch.setattr(bm, "NET_BATCH", 32)  # enough steps on 700 samples
    monkeypatch.setattr(bm, "MIN_SAMPLES_LEAF", 5)
    for fam in ("logistic", "tree", "network"):
        bm.run_job(tmp, tmp / "layout.npz", tmp_path, 2, 5, fam)
        rec = json.loads((tmp_path / bm.job_name(2, 5, fam)).read_text())
        assert rec["test"]["f1"] > 0.9, fam
        assert rec["fit_samples"] + rec["validation_samples"] == sum(
            np.load(tmp / "layout.npz")["train_day_2"] > 0
        )
