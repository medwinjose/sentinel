"""FI-2010 prediction benchmark: four classifiers against the dataset paper's
ridge regression, on the paper's anchored folds.

For every fold (train on days 1 … d, test on day d + 1), horizon (k = 1, 2,
3, 5, 10 events) and model, settings are chosen from a fixed grid by macro F1
on a validation day (day d, fitted on days 1 … d − 1; in fold 1 the last fifth
of each stock's first day, after a gap of ten samples), the chosen model is
refitted on the whole training file and scored once on the test day. A
control fits the chosen model to labels permuted within each (stock, day)
block. Each job writes its own result file, so a stopped run resumes.

Needs the optional extra `ml` (scikit-learn).

    python -m sentinel_analysis.empirical.fi2010_benchmark run \
        --npy data/processed/fi2010/npy --layout data/processed/fi2010/layout.npz \
        --work data/processed/fi2010/jobs --workers 6
    python -m sentinel_analysis.empirical.fi2010_benchmark analyse \
        --npy data/processed/fi2010/npy --work data/processed/fi2010/jobs \
        --layout data/processed/fi2010/layout.npz \
        --deep data/processed/fi2010/deep --out fi2010.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
import time
import warnings
from concurrent.futures import ProcessPoolExecutor, as_completed
from pathlib import Path

import numpy as np
from scipy import stats

from .fi2010 import FEATURES, FOLDS, HORIZONS, _round, label_alignment, labels, load, load_layout
from .signals import Registry, holm_reject

SEED = 74
RIDGE_GRID = (1e-4, 1e-2, 1.0, 1e2, 1e4)
LOGISTIC_GRID = (1e-3, 1e-2, 1e-1, 1.0)
LOGISTIC_ITER = 1_000
TREE_GRID = tuple(
    {"learning_rate": lr, "max_leaf_nodes": leaves} for lr in (0.05, 0.1) for leaves in (15, 63)
)
TREE_ITER = 300
MIN_SAMPLES_LEAF = 100
NET_GRID = tuple({"hidden": h, "alpha": a} for h in (32, 128) for a in (1e-4, 1e-2))
NET_EPOCHS = 30
NET_BATCH = 1_024
VALIDATION_SHARE = 0.2
GAP = 10
FAMILIES = ("ridge", "logistic", "tree", "network")
COMPARED = ("logistic", "tree", "network", "deep")
THREADS = 3

# Table 7 of the dataset paper (z-score, no auction): ridge regression F1,
# mean over the nine folds, by horizon.
PAPER_RIDGE_F1 = {1: 0.410, 2: 0.440, 3: 0.433, 5: 0.427, 10: 0.416}
PAPER_RIDGE_F1_SD = {1: 0.022, 2: 0.031, 3: 0.034, 5: 0.041, 10: 0.044}
PAPER_SLFN_F1 = {1: 0.327, 2: 0.327, 3: 0.389, 5: 0.459, 10: 0.410}
REPRODUCTION_MARGIN = 0.03


# ---------------------------------------------------------------------------
# Splits
# ---------------------------------------------------------------------------


def validation_split(fold: int, day: np.ndarray, stock: np.ndarray):
    """Fitting and validation columns of a training file."""
    if fold >= 2:
        return np.flatnonzero(day < fold), np.flatnonzero(day == fold)
    fit, val = [], []
    for s in np.unique(stock):
        idx = np.flatnonzero(stock == s)
        nv = int(np.floor(VALIDATION_SHARE * len(idx)))
        val.append(idx[len(idx) - nv :])
        fit.append(idx[: max(len(idx) - nv - GAP, 0)])
    return np.concatenate(fit), np.concatenate(val)


def control_blocks(day: np.ndarray, stock: np.ndarray) -> np.ndarray:
    """One block id per (stock, day) pair, the unit the control permutes in."""
    return day.astype(np.int64) * 10 + stock.astype(np.int64)


def permute_within(y: np.ndarray, blocks: np.ndarray, rng: np.random.Generator) -> np.ndarray:
    """Labels shuffled inside each block, so block label counts are kept."""
    out = y.copy()
    for b in np.unique(blocks):
        idx = np.flatnonzero(blocks == b)
        out[idx] = y[rng.permutation(idx)]
    return out


# ---------------------------------------------------------------------------
# Models
# ---------------------------------------------------------------------------


class Ridge:
    """The paper's ridge regression: targets +1 for the true class and −1
    otherwise, prediction by the largest output. An unpenalised intercept."""

    def __init__(self, lam: float):
        self.lam = lam

    def fit(self, X: np.ndarray, y: np.ndarray, chunk: int = 50_000) -> "Ridge":
        n, p = X.shape
        T = -np.ones((n, 3))
        T[np.arange(n), y - 1] = 1.0
        xm = X.mean(axis=0, dtype=np.float64)
        tm = T.mean(axis=0)
        G = np.zeros((p, p))
        B = np.zeros((p, 3))
        for s in range(0, n, chunk):
            Xc = X[s : s + chunk].astype(np.float64) - xm
            G += Xc.T @ Xc
            B += Xc.T @ (T[s : s + chunk] - tm)
        self.W = np.linalg.solve(G + self.lam * np.eye(p), B)
        self.b = tm - xm @ self.W
        return self

    def predict(self, X: np.ndarray) -> np.ndarray:
        return np.argmax(X.astype(np.float64) @ self.W + self.b, axis=1) + 1


def grid(family: str) -> tuple:
    return {
        "ridge": RIDGE_GRID,
        "logistic": LOGISTIC_GRID,
        "tree": TREE_GRID,
        "network": NET_GRID,
    }[family]


def make(family: str, setting):
    if family == "ridge":
        return Ridge(setting)
    if family == "logistic":
        from sklearn.linear_model import LogisticRegression

        return LogisticRegression(C=setting, max_iter=LOGISTIC_ITER)
    if family == "tree":
        from sklearn.ensemble import HistGradientBoostingClassifier

        return HistGradientBoostingClassifier(
            learning_rate=setting["learning_rate"],
            max_leaf_nodes=setting["max_leaf_nodes"],
            max_iter=TREE_ITER,
            min_samples_leaf=MIN_SAMPLES_LEAF,
            early_stopping=False,
            random_state=SEED,
        )
    from sklearn.neural_network import MLPClassifier

    return MLPClassifier(
        hidden_layer_sizes=(setting["hidden"],),
        activation="relu",
        solver="adam",
        alpha=setting["alpha"],
        batch_size=NET_BATCH,
        learning_rate_init=1e-3,
        max_iter=NET_EPOCHS,
        early_stopping=False,
        random_state=SEED,
    )


def fit_predict(family, setting, X, y, Xt) -> tuple[np.ndarray, int]:
    """Test predictions and the number of convergence warnings."""
    from sklearn.exceptions import ConvergenceWarning

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", ConvergenceWarning)
        model = make(family, setting).fit(X, y)
        pred = np.asarray(model.predict(Xt)).astype(np.int8)
    return pred, sum(issubclass(w.category, ConvergenceWarning) for w in caught)


# ---------------------------------------------------------------------------
# Metrics
# ---------------------------------------------------------------------------


def confusion(y: np.ndarray, pred: np.ndarray) -> np.ndarray:
    """3 × 3 counts, rows true class, columns predicted class."""
    c = np.zeros((3, 3), dtype=np.int64)
    np.add.at(c, (y.astype(np.int64) - 1, pred.astype(np.int64) - 1), 1)
    return c


def scores(c: np.ndarray) -> dict:
    """Accuracy and the unweighted mean over classes of precision, recall and
    F1 (a class never predicted has precision 0)."""
    c = np.asarray(c, dtype=np.float64)
    tp = np.diag(c)
    pred = c.sum(axis=0)
    true = c.sum(axis=1)
    precision = np.divide(tp, pred, out=np.zeros(3), where=pred > 0)
    recall = np.divide(tp, true, out=np.zeros(3), where=true > 0)
    s = precision + recall
    f1 = np.divide(2 * precision * recall, s, out=np.zeros(3), where=s > 0)
    return {
        "accuracy": float(tp.sum() / c.sum()),
        "precision": float(precision.mean()),
        "recall": float(recall.mean()),
        "f1": float(f1.mean()),
    }


# ---------------------------------------------------------------------------
# Jobs
# ---------------------------------------------------------------------------


def _setting_key(s) -> str:
    return json.dumps(s, sort_keys=True)


def job_name(fold: int, k: int, family: str) -> str:
    return f"fold{fold}_k{k}_{family}.json"


def run_job(npy: Path, layout_path: Path, work: Path, fold: int, k: int, family: str) -> str:
    """Select, refit, score and run the permutation control for one model."""
    from threadpoolctl import threadpool_limits

    out = work / job_name(fold, k, family)
    if out.exists():
        return out.name
    start = time.perf_counter()
    h = HORIZONS.index(k)
    tr, te = load(npy, "Train", fold, mmap=True), load(npy, "Test", fold, mmap=True)
    X = np.ascontiguousarray(tr[:FEATURES].T, dtype=np.float32)
    Xt = np.ascontiguousarray(te[:FEATURES].T, dtype=np.float32)
    y, yt = labels(tr)[h], labels(te)[h]
    del tr, te
    day, stock, _ = load_layout(layout_path)[fold]
    fit, val = validation_split(fold, day, stock)
    warn = 0
    with threadpool_limits(THREADS):
        tried = []
        for setting in grid(family):
            pred, w = fit_predict(family, setting, X[fit], y[fit], X[val])
            warn += w
            tried.append({"setting": setting, "validation": scores(confusion(y[val], pred))})
        # first best on ties, in grid order
        best = max(range(len(tried)), key=lambda i: (tried[i]["validation"]["f1"], -i))
        chosen = tried[best]["setting"]
        pred, w = fit_predict(family, chosen, X, y, Xt)
        warn += w
        c = confusion(yt, pred)
        rng = np.random.default_rng([SEED, fold, k, FAMILIES.index(family)])
        yp = permute_within(y, control_blocks(day, stock), rng)
        ppred, w = fit_predict(family, chosen, X, yp, Xt)
        warn += w
        cp = confusion(yt, ppred)
    rec = {
        "fold": fold,
        "k": k,
        "family": family,
        "grid": tried,
        "chosen": chosen,
        "test": scores(c),
        "confusion": c.tolist(),
        "permuted": scores(cp),
        "permuted_confusion": cp.tolist(),
        "convergence_warnings": warn,
        "fit_samples": int(len(fit)),
        "validation_samples": int(len(val)),
        "seconds": time.perf_counter() - start,
    }
    tmp = out.with_suffix(".tmp")
    tmp.write_text(json.dumps(_round(rec), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(out)
    return out.name


def run_all(npy: Path, layout_path: Path, work: Path, workers: int, families=FAMILIES) -> list:
    work.mkdir(parents=True, exist_ok=True)
    jobs = [
        (fold, k, fam)
        for fold in sorted(FOLDS, reverse=True)  # largest first
        for fam in families
        for k in HORIZONS
        if not (work / job_name(fold, k, fam)).exists()
    ]
    done = []
    with ProcessPoolExecutor(max_workers=workers) as ex:
        futs = {ex.submit(run_job, npy, layout_path, work, *j): j for j in jobs}
        for f in as_completed(futs):
            done.append(f.result())
            print(f"{time.strftime('%H:%M:%S')} {done[-1]} ({len(done)}/{len(jobs)})", flush=True)
    return done


# ---------------------------------------------------------------------------
# Leakage check on the files
# ---------------------------------------------------------------------------


def significant(X: np.ndarray, digits: int = 6) -> np.ndarray:
    """Values rounded to a number of significant digits (0 stays 0)."""
    X = np.asarray(X, dtype=np.float64)
    a = np.abs(X)
    e = np.floor(np.log10(np.where(a > 0, a, 1.0)))
    f = 10.0 ** (digits - 1 - e)
    return np.round(X * f) / f + 0.0  # + 0.0 turns −0.0 into 0.0


def _row_hashes(X: np.ndarray) -> set:
    r = np.ascontiguousarray(significant(X))
    return {hashlib.sha1(row.tobytes()).hexdigest() for row in r}


def overlap(npy: Path) -> dict:
    """Test samples whose rounded features equal a training sample's."""
    out = {}
    for fold in FOLDS:
        tr = _row_hashes(load(npy, "Train", fold)[:FEATURES].T)
        te = load(npy, "Test", fold)[:FEATURES].T
        hits = sum(h in tr for h in _row_hashes(te))
        out[str(fold)] = {"test_samples": int(te.shape[0]), "found_in_training": int(hits)}
    return out


# ---------------------------------------------------------------------------
# Analysis
# ---------------------------------------------------------------------------


def _load_jobs(work: Path) -> dict:
    res = {}
    for p in sorted(Path(work).glob("fold*_k*_*.json")):
        r = json.loads(p.read_text(encoding="utf-8"))
        res[(r["family"], r["k"], r["fold"])] = r
    return res


def summary(res: dict, families) -> dict:
    """Mean and SD over folds of each metric, the paper's format."""
    out = {}
    for fam in families:
        for k in HORIZONS:
            rows = [res[(fam, k, f)] for f in FOLDS if (fam, k, f) in res]
            if len(rows) != len(FOLDS):
                continue
            rec = {}
            for part in ("test", "permuted") if "permuted" in rows[0] else ("test",):
                for m in ("accuracy", "precision", "recall", "f1"):
                    v = np.array([r[part][m] for r in rows])
                    rec[f"{part}_{m}_mean"] = float(v.mean())
                    rec[f"{part}_{m}_sd"] = float(v.std(ddof=1))
            rec["f1_by_fold"] = [r["test"]["f1"] for r in rows]
            if "permuted" in rows[0]:
                rec["permuted_f1_by_fold"] = [r["permuted"]["f1"] for r in rows]
            rec["chosen_by_fold"] = [r["chosen"] for r in rows]
            out.setdefault(fam, {})[f"k{k}"] = rec
    return out


def leakage_control(res: dict) -> dict:
    """The permuted fit must lose to the unpermuted one in mean and in all but
    at most one of the 45 fold-horizon pairs."""
    out = {}
    for fam in FAMILIES:
        wins, below = 0, True
        per = {}
        for k in HORIZONS:
            u = np.array([res[(fam, k, f)]["test"]["f1"] for f in FOLDS])
            p = np.array([res[(fam, k, f)]["permuted"]["f1"] for f in FOLDS])
            per[f"k{k}"] = {"unpermuted_mean": float(u.mean()), "permuted_mean": float(p.mean())}
            below &= bool(p.mean() < u.mean())
            wins += int((p > u).sum())
        out[fam] = {"by_horizon": per, "permuted_wins": wins, "passed": below and wins <= 1}
    return out


def reproduction(summ: dict) -> dict:
    rows = {}
    within = 0
    for k in HORIZONS:
        ours = summ["ridge"][f"k{k}"]["test_f1_mean"]
        d = ours - PAPER_RIDGE_F1[k]
        ok = abs(d) <= REPRODUCTION_MARGIN
        within += ok
        rows[f"k{k}"] = {
            "ours_f1_mean": ours,
            "ours_f1_sd": summ["ridge"][f"k{k}"]["test_f1_sd"],
            "paper_f1_mean": PAPER_RIDGE_F1[k],
            "paper_f1_sd": PAPER_RIDGE_F1_SD[k],
            "difference": d,
            "within_margin": ok,
        }
    return {"by_horizon": rows, "within": within, "passed": within >= 4}


def comparisons(summ: dict, families=COMPARED) -> dict:
    """Mean over folds of F1(model) − F1(ridge), one-sided paired t over the
    nine folds, Holm over every comparison made."""
    rows = []
    for fam in families:
        if fam not in summ:
            continue
        for k in HORIZONS:
            a = np.array(summ[fam][f"k{k}"]["f1_by_fold"])
            b = np.array(summ["ridge"][f"k{k}"]["f1_by_fold"])
            d = a - b
            t = float(d.mean() / (d.std(ddof=1) / np.sqrt(len(d))))
            p = float(stats.t.sf(t, df=len(d) - 1))
            half = float(stats.t.ppf(0.975, df=len(d) - 1) * d.std(ddof=1) / np.sqrt(len(d)))
            rows.append(
                {
                    "family": fam,
                    "k": k,
                    "difference_mean": float(d.mean()),
                    "ci95": [float(d.mean() - half), float(d.mean() + half)],
                    "t": t,
                    "p_one_sided": p,
                    "folds_better": int((d > 0).sum()),
                }
            )
    reject = holm_reject(np.array([r["p_one_sided"] for r in rows])) if rows else []
    for r, rj in zip(rows, reject):
        r["holm_reject"] = bool(rj)
    return {"comparisons": len(rows), "rows": rows}


def analyse(npy: Path, work: Path, deep: Path | None, layout_path: Path | None = None) -> dict:
    res = _load_jobs(work)
    families = list(FAMILIES)
    if deep is not None and Path(deep).exists():
        for p in sorted(Path(deep).glob("fold*_k*_deep.json")):
            r = json.loads(p.read_text(encoding="utf-8"))
            res[("deep", r["k"], r["fold"])] = r
        families.append("deep")
    registry = Registry()
    for fam in families:
        for k in HORIZONS:
            registry.add(fam, k=k, folds=sum((fam, k, f) in res for f in FOLDS))
    summ = summary(res, families)
    return {
        "trials": len(registry.trials),
        "registry": registry.trials,
        "summary": summ,
        "reproduction": reproduction(summ),
        "leakage_control": leakage_control(res),
        "overlap": overlap(npy),
        "comparison": comparisons(summ, [f for f in COMPARED if f in summ]),
        "paper": {"ridge_f1": PAPER_RIDGE_F1, "slfn_f1": PAPER_SLFN_F1},
        "label_alignment": None if layout_path is None else label_alignment(npy, layout_path),
        "convergence_warnings": {
            fam: int(sum(r.get("convergence_warnings", 0) for (f, _, _), r in res.items() if f == fam))
            for fam in families
        },
    }


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("--npy", type=Path, required=True)
    r.add_argument("--layout", type=Path, required=True)
    r.add_argument("--work", type=Path, required=True)
    r.add_argument("--workers", type=int, default=6)
    r.add_argument("--families", nargs="+", default=list(FAMILIES))
    a = sub.add_parser("analyse")
    a.add_argument("--npy", type=Path, required=True)
    a.add_argument("--work", type=Path, required=True)
    a.add_argument("--deep", type=Path)
    a.add_argument("--layout", type=Path, help="layout cache, for the label check")
    a.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    if args.cmd == "run":
        run_all(args.npy, args.layout, args.work, args.workers, tuple(args.families))
        return
    res = analyse(args.npy, args.work, args.deep, args.layout)
    text = json.dumps(_round(res), indent=2, sort_keys=True) + "\n"
    print(text, end="")
    args.out.write_text(text, encoding="utf-8")


if __name__ == "__main__":
    main()
