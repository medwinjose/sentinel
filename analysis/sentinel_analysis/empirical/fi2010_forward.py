"""FI-2010 with targets that lie wholly after every input.

The published labels mostly record a mid move the inputs already show, and the
time-derivative features of a sample already contain the move into the next
sample (`lookahead` measures both from the prices). The information of sample
i therefore ends at the prices of sample i + 1, and the target here starts
there: the mean mid of samples i + 2 … i + 1 + k against the mid of sample
i + 1, up or down if the relative change is at least 0.002 % (the dataset
paper's threshold read as a percentage), stationary otherwise.

Mids come from the dataset's decimal-precision files, which hold prices
divided by a power of ten; their columns are checked against the z-scored
files the models read. Models, folds, grids and validation days are those of
`fi2010_benchmark` and `fi2010_deep`. Each job writes its own file, so a
stopped run resumes.

    python -m sentinel_analysis.empirical.fi2010_forward convert \
        --raw data/raw/fi2010/decpre_noauction --out data/processed/fi2010/prices.npz
    python -m sentinel_analysis.empirical.fi2010_forward run --npy … --layout … \
        --prices data/processed/fi2010/prices.npz --work data/processed/fi2010/forward
    python -m sentinel_analysis.empirical.fi2010_forward deep  (same arguments)
    python -m sentinel_analysis.empirical.fi2010_forward analyse (same arguments) \
        --out docs/evidence/fi2010-forward.json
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

from . import fi2010_benchmark as bm
from .fi2010 import (
    FEATURES,
    FOLDS,
    HORIZONS,
    ROWS,
    _round,
    affine,
    direction_agreement,
    labels,
    load,
    load_layout,
    read_text,
)
from .signals import holm_reject

LAST = FOLDS[-1]
TICKS_PER_UNIT = 10_000
THRESHOLD = 2e-5
KNOWN = 1  # samples after i whose prices the features of sample i contain
FIRST_FOLD_GAP = 20
ALIGN_TOLERANCE = 2e-6
STATIC_ROWS = 84  # rows before the time derivatives and intensities
ASK_DERIVATIVE = 86
MODELS = bm.FAMILIES + ("deep",)
VARIANTS = ("all", "static")  # descriptive runs with the base at sample i


# ---------------------------------------------------------------------------
# Prices
# ---------------------------------------------------------------------------


def convert(raw: Path, out: Path) -> dict:
    """Best ask and bid in ticks and the label rows of the last fold's two
    files, which together hold every sample."""
    arrays, digests = {}, {}
    for kind in ("Train", "Test"):
        src = Path(raw) / f"{kind}_Dst_NoAuction_DecPre_CF_{LAST}.txt"
        digests[src.name] = hashlib.sha256(src.read_bytes()).hexdigest()
        m = read_text(src)
        p = m[[0, 2]] * TICKS_PER_UNIT
        ticks = np.rint(p).astype(np.int64)
        if np.max(np.abs(p - ticks)) > 1e-6 or np.any(ticks[0] <= ticks[1]):
            raise ValueError(f"{src.name}: best quotes are not whole, uncrossed ticks")
        arrays[f"{kind}_quotes"] = ticks
        arrays[f"{kind}_labels"] = m[FEATURES:ROWS].astype(np.int8)
    np.savez(out, **arrays)
    return digests


def fold_columns(layout: dict, fold: int, kind: str) -> tuple[str, np.ndarray]:
    """The last fold's file and columns that hold this fold's file. Training
    files list each stock's days in order, so a fold's training file is the
    last one restricted to its days, and its test file is one day of it."""
    day = layout[LAST][0]
    if kind == "Train":
        return "Train", np.flatnonzero(day <= fold)
    if fold == LAST:
        return "Test", np.arange(len(layout[LAST][2]))
    return "Train", np.flatnonzero(day == fold + 1)


def quotes(prices, layout: dict, fold: int, kind: str, features: np.ndarray, lab: np.ndarray):
    """Best ask and bid in ticks for each column of a fold file, checked
    against the file itself: equal label rows, and z-scored ask and bid that
    are affine in the prices."""
    source, cols = fold_columns(layout, fold, kind)
    q = prices[f"{source}_quotes"][:, cols]
    if q.shape[1] != features.shape[1]:
        raise ValueError(f"fold {fold} {kind}: {q.shape[1]} prices, {features.shape[1]} samples")
    if not np.array_equal(prices[f"{source}_labels"][:, cols], lab):
        raise ValueError(f"fold {fold} {kind}: label rows differ")
    x, y = q.astype(np.float64), np.asarray(features[[0, 2]], dtype=np.float64)
    a, b = affine(x, y)
    if np.max(np.abs(a[:, None] * x + b[:, None] - y)) > ALIGN_TOLERANCE:
        raise ValueError(f"fold {fold} {kind}: prices do not match the z-scored quotes")
    return q


# ---------------------------------------------------------------------------
# Targets
# ---------------------------------------------------------------------------


def _block_edges(blocks: np.ndarray) -> np.ndarray:
    return np.concatenate([[0], np.flatnonzero(np.diff(blocks) != 0) + 1, [len(blocks)]])


def forward_change(mid: np.ndarray, blocks: np.ndarray, k: int, known: int = KNOWN) -> np.ndarray:
    """Relative change of the mean mid of samples i + known + 1 … i + known + k
    against the mid of sample i + known, NaN where that leaves the block."""
    out = np.full(len(mid), np.nan)
    edges = _block_edges(blocks)
    for lo, hi in zip(edges[:-1], edges[1:]):
        m = mid[lo:hi].astype(np.float64)
        n = len(m) - known - k
        if n <= 0:
            continue
        c = np.concatenate([[0.0], np.cumsum(m)])
        base = np.arange(n) + known
        out[lo : lo + n] = ((c[base + k + 1] - c[base + 1]) / k - m[base]) / m[base]
    return out


def classes(change: np.ndarray, threshold: float = THRESHOLD) -> np.ndarray:
    """1 up, 2 stationary, 3 down, 0 where there is no target."""
    out = np.zeros(len(change), dtype=np.int8)
    ok = np.isfinite(change)
    out[ok] = np.where(change[ok] >= threshold, 1, np.where(change[ok] <= -threshold, 3, 2))
    return out


def last_known_move(mid: np.ndarray, blocks: np.ndarray, known: int = KNOWN) -> np.ndarray:
    """m(i + known) − m(i + known − 1): the latest move the features show (0
    where the block ends or starts)."""
    out = np.zeros(len(mid))
    edges = _block_edges(blocks)
    for lo, hi in zip(edges[:-1], edges[1:]):
        d = np.diff(mid[lo:hi].astype(np.float64))
        if known == 1:
            out[lo : hi - 1] = d
        else:
            out[lo + 1 : hi] = d
    return out


def split(fold: int, day: np.ndarray, stock: np.ndarray):
    """Fitting and validation columns: `fi2010_benchmark`'s, with a wider gap
    in the first fold so that no fitting target reaches a validation sample."""
    if fold >= 2:
        return bm.validation_split(fold, day, stock)
    fit, val = [], []
    for s in np.unique(stock):
        idx = np.flatnonzero(stock == s)
        nv = int(np.floor(bm.VALIDATION_SHARE * len(idx)))
        val.append(idx[len(idx) - nv :])
        fit.append(idx[: max(len(idx) - nv - FIRST_FOLD_GAP, 0)])
    return np.concatenate(fit), np.concatenate(val)


# ---------------------------------------------------------------------------
# Scores
# ---------------------------------------------------------------------------


def auc(positive: np.ndarray, score: np.ndarray) -> float:
    """Probability that a positive outranks a negative, ties one half."""
    positive = np.asarray(positive, dtype=bool)
    n1, n0 = int(positive.sum()), int((~positive).sum())
    if n1 == 0 or n0 == 0:
        return float("nan")
    r = stats.rankdata(score)
    return float((r[positive].sum() - n1 * (n1 + 1) / 2) / (n1 * n0))


def evaluate(y: np.ndarray, pred: np.ndarray, move: np.ndarray, direction: np.ndarray) -> dict:
    """Class metrics, and how well the scores rank moves against no moves and
    ups against downs."""
    moved = y != 2
    rec = bm.scores(bm.confusion(y, pred))
    rec["move_auc"] = auc(moved, move)
    rec["direction_auc"] = auc(y[moved] == 1, direction[moved])
    return rec


def class_scores(model, X: np.ndarray) -> np.ndarray:
    """Scores of up, stationary and down, one column each."""
    if isinstance(model, bm.Ridge):
        return X.astype(np.float64) @ model.W + model.b
    s = np.zeros((len(X), 3))
    s[:, np.asarray(model.classes_, dtype=int) - 1] = model.predict_proba(X)
    return s


def from_scores(y: np.ndarray, s: np.ndarray) -> tuple[dict, np.ndarray]:
    pred = (np.argmax(s, axis=1) + 1).astype(np.int8)
    return evaluate(y, pred, -s[:, 1], s[:, 0] - s[:, 2]), pred


def baselines(y_train: np.ndarray, y: np.ndarray, move: np.ndarray) -> dict:
    """The training majority class, and the last known move carried on."""
    counts = np.bincount(y_train, minlength=4)[1:]
    major = np.full(len(y), int(np.argmax(counts)) + 1, dtype=np.int8)
    zero = np.zeros(len(y))
    carried = np.where(move > 0, 1, np.where(move < 0, 3, 2)).astype(np.int8)
    return {
        "majority": evaluate(y, major, zero, zero),
        "last_move": evaluate(y, carried, np.abs(move), move),
    }


# ---------------------------------------------------------------------------
# Jobs
# ---------------------------------------------------------------------------


def fold_data(npy: Path, layout_path: Path, prices_path: Path, fold: int, k: int, known=KNOWN):
    """Features, targets, blocks and moves of a fold's two files."""
    lay = load_layout(layout_path)
    prices = np.load(prices_path)
    out = {}
    for kind in ("Train", "Test"):
        m = load(npy, kind, fold, mmap=True)
        day = lay[fold][0] if kind == "Train" else np.full(m.shape[1], fold + 1)
        stock = lay[fold][1] if kind == "Train" else lay[fold][2]
        blocks = bm.control_blocks(day, stock)
        q = quotes(prices, lay, fold, kind, m[:FEATURES], labels(m))
        mid = q.sum(axis=0)  # twice the mid, in ticks
        out[kind] = {
            "X": np.ascontiguousarray(m[:FEATURES].T, dtype=np.float32),
            "y": classes(forward_change(mid, blocks, k, known)),
            "blocks": blocks,
            "day": day,
            "stock": stock,
            "mid": mid,
            "move": last_known_move(mid, blocks, known),
        }
    return out


def _write(out: Path, rec: dict) -> None:
    tmp = out.with_suffix(".tmp")
    tmp.write_text(json.dumps(_round(rec), indent=2, sort_keys=True) + "\n", encoding="utf-8")
    tmp.replace(out)


def _fit(family, setting, X, y):
    from sklearn.exceptions import ConvergenceWarning

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", ConvergenceWarning)
        model = bm.make(family, setting).fit(X, y)
    return model, sum(issubclass(w.category, ConvergenceWarning) for w in caught)


def run_job(npy, layout_path, prices_path, work, fold: int, k: int, family: str) -> str:
    """Select on the validation day, refit, score, and refit on shuffled
    targets for one single-sample model."""
    from threadpoolctl import threadpool_limits

    out = Path(work) / bm.job_name(fold, k, family)
    if out.exists():
        return out.name
    start = time.perf_counter()
    data = fold_data(npy, layout_path, prices_path, fold, k)
    tr, te = data["Train"], data["Test"]
    fit, val = split(fold, tr["day"], tr["stock"])
    fit, val = fit[tr["y"][fit] > 0], val[tr["y"][val] > 0]
    everything = np.flatnonzero(tr["y"] > 0)
    scored = np.flatnonzero(te["y"] > 0)
    X, y, Xt, yt = tr["X"], tr["y"], te["X"][scored], te["y"][scored]
    with threadpool_limits(bm.THREADS):
        tried, warn = [], 0
        for setting in bm.grid(family):
            model, w = _fit(family, setting, X[fit], y[fit])
            warn += w
            tried.append(
                {"setting": setting, "validation": from_scores(y[val], class_scores(model, X[val]))[0]}
            )
        best = max(range(len(tried)), key=lambda i: (tried[i]["validation"]["f1"], -i))
        chosen = tried[best]["setting"]
        model, w = _fit(family, chosen, X[everything], y[everything])
        warn += w
        test, pred = from_scores(yt, class_scores(model, Xt))
        rng = np.random.default_rng([bm.SEED, 1, fold, k, bm.FAMILIES.index(family)])
        shuffled = bm.permute_within(y[everything], tr["blocks"][everything], rng)
        model, w = _fit(family, chosen, X[everything], shuffled)
        warn += w
        control, _ = from_scores(yt, class_scores(model, Xt))
    _write(
        out,
        {
            "fold": fold,
            "k": k,
            "family": family,
            "grid": tried,
            "chosen": chosen,
            "test": test,
            "confusion": bm.confusion(yt, pred).tolist(),
            "permuted": control,
            "baselines": baselines(y[everything], yt, te["move"][scored]),
            "convergence_warnings": warn,
            "fit_samples": int(len(fit)),
            "validation_samples": int(len(val)),
            "refit_samples": int(len(everything)),
            "test_samples": int(len(scored)),
            "seconds": time.perf_counter() - start,
        },
    )
    return out.name


def variant_name(fold: int, k: int, variant: str) -> str:
    return f"base0_fold{fold}_k{k}_{variant}.json"


def run_variant(npy, layout_path, prices_path, work, fold: int, k: int, variant: str) -> str | None:
    """Trees with the target based at sample i itself: on every feature (the
    derivatives then show the target's first step) or on the rows without
    time derivatives. The setting is the main run's choice."""
    from threadpoolctl import threadpool_limits

    out = Path(work) / variant_name(fold, k, variant)
    if out.exists():
        return out.name
    main_job = json.loads((Path(work) / bm.job_name(fold, k, "tree")).read_text(encoding="utf-8"))
    start = time.perf_counter()
    data = fold_data(npy, layout_path, prices_path, fold, k, known=0)
    tr, te = data["Train"], data["Test"]
    rows = slice(None) if variant == "all" else slice(0, STATIC_ROWS)
    fit, scored = np.flatnonzero(tr["y"] > 0), np.flatnonzero(te["y"] > 0)
    with threadpool_limits(bm.THREADS):
        model, _ = _fit("tree", main_job["chosen"], tr["X"][fit][:, rows], tr["y"][fit])
        test, _ = from_scores(te["y"][scored], class_scores(model, te["X"][scored][:, rows]))
    _write(
        out,
        {"fold": fold, "k": k, "variant": variant, "test": test, "seconds": time.perf_counter() - start},
    )
    return out.name


def _pool(function, common: tuple, jobs: list, workers: int) -> None:
    with ProcessPoolExecutor(max_workers=workers) as ex:
        futures = [ex.submit(function, *common, *j) for j in jobs]
        for n, f in enumerate(as_completed(futures), 1):
            print(f"{time.strftime('%H:%M:%S')} {f.result()} ({n}/{len(jobs)})", flush=True)


def run_all(npy, layout_path, prices_path, work, workers: int, families=bm.FAMILIES) -> None:
    work = Path(work)
    work.mkdir(parents=True, exist_ok=True)
    common = (npy, layout_path, prices_path, work)
    jobs = [(f, k, fam) for f in sorted(FOLDS, reverse=True) for fam in families for k in HORIZONS]
    _pool(run_job, common, [j for j in jobs if not (work / bm.job_name(*j)).exists()], workers)
    if "tree" in families:
        jobs = [(f, k, v) for f in sorted(FOLDS, reverse=True) for v in VARIANTS for k in HORIZONS]
        todo = [j for j in jobs if not (work / variant_name(*j)).exists()]
        _pool(run_variant, common, todo, workers)


def run_deep_job(
    npy, layout_path, prices_path, work, fold: int, k: int, device="cuda", max_epochs=None
) -> str:
    """The sequence network on the same targets: samples without a target are
    history only."""
    import torch

    from . import fi2010_deep as dp

    dp.deterministic()
    work = Path(work)
    out = work / dp.job_name(fold, k)
    if out.exists():
        return out.name
    ck = work / "checkpoints"
    ck.mkdir(parents=True, exist_ok=True)
    start = time.perf_counter()
    max_epochs = max_epochs or dp.MAX_EPOCHS
    data = fold_data(npy, layout_path, prices_path, fold, k)
    tr, te = data["Train"], data["Test"]
    dev = torch.device(device)

    def tensor(a):
        return torch.tensor(a, device=dev)

    fit, val = split(fold, tr["day"], tr["stock"])
    fit, val = fit[tr["y"][fit] > 0], val[tr["y"][val] > 0]
    everything, scored = np.flatnonzero(tr["y"] > 0), np.flatnonzero(te["y"] > 0)
    X, Xt = tensor(tr["X"]), tensor(te["X"])
    # a sample without a target gets class −1: using it would raise
    y = tensor(tr["y"].astype(np.int64) - 1)
    starts, tstarts = tensor(dp.block_starts(tr["blocks"])), tensor(dp.block_starts(te["blocks"]))
    name = f"fold{fold}_k{k}"
    _, hist = dp.train(
        X, y, starts, tensor(fit), max_epochs, ck / f"{name}_select.pt", tensor(val)
    )
    epochs = dp.chosen_epochs(hist)
    model, refit = dp.train(X, y, starts, tensor(everything), epochs, ck / f"{name}_refit.pt")
    s = dp.probabilities(model, Xt, tstarts, tensor(scored)).astype(np.float64)
    yt = te["y"][scored]
    test, pred = from_scores(yt, s)
    _write(
        out,
        {
            "fold": fold,
            "k": k,
            "family": "deep",
            "selection_history": hist,
            "refit_history": refit,
            "chosen": {"epochs": epochs},
            "test": test,
            "confusion": bm.confusion(yt, pred).tolist(),
            "test_prediction_sha256": hashlib.sha256(pred.tobytes()).hexdigest(),
            "test_samples": int(len(scored)),
            "seconds": time.perf_counter() - start,
        },
    )
    return out.name


# ---------------------------------------------------------------------------
# What the files show about time
# ---------------------------------------------------------------------------


def lookahead(npy, layout_path, prices_path) -> dict:
    """From the last training file: whether columns run forward in time, how
    often the ask-derivative feature has the sign of each neighbouring ask
    change, and the published labels against the target's two readings."""
    lay = load_layout(layout_path)
    prices = np.load(prices_path)
    m = load(npy, "Train", LAST, mmap=True)
    day, stock, _ = lay[LAST]
    blocks = bm.control_blocks(day, stock)
    q = quotes(prices, lay, LAST, "Train", m[:FEATURES], labels(m))
    mid = q.sum(axis=0) / 2
    forward = backward = 0.0
    nearer = pairs = 0
    for s in np.unique(stock):
        days = [mid[(stock == s) & (day == d)] for d in range(1, LAST + 1)]
        for a, b in zip(days[:-1], days[1:]):
            f, r = abs(b[0] - a[-1]), abs(b[-1] - a[0])
            forward, backward = forward + f, backward + r
            nearer, pairs = nearer + int(f < r), pairs + 1
    # the feature is z-scored: its zero is the most common value
    v = np.asarray(m[ASK_DERIVATIVE], dtype=np.float64)
    values, counts = np.unique(v, return_counts=True)
    v = v - values[np.argmax(counts)]
    ask = q[0]
    signs = {}
    for lead in (-1, 0, 1, 2):
        i = np.arange(1, len(v) - 3)
        i = i[(blocks[i - 1] == blocks[i + 3])]
        change = ask[i + lead + 1] - ask[i + lead]
        use = (change != 0) & (v[i] != 0)
        signs[f"from_{lead}_to_{lead + 1}"] = {
            "samples": int(use.sum()),
            "same_sign": float((np.sign(change[use]) == np.sign(v[i][use])).mean()),
            "nonzero_given_change": float((v[i][change != 0] != 0).mean()),
        }
    return {
        "time_order": {
            "day_pairs": pairs,
            "overnight_gap_nearer_if_forward": nearer,
            "summed_gap_ticks_forward": float(forward),
            "summed_gap_ticks_reversed": float(backward),
        },
        "ask_derivative_feature": signs,
    }


def target_facts(npy, layout_path, prices_path) -> dict:
    """Class shares of the targets, their size against the spread, and their
    agreement with their own definition and with the last known move, over
    the nine test days."""
    lay = load_layout(layout_path)
    prices = np.load(prices_path)
    out = {}
    for k in HORIZONS:
        n = np.zeros(3)
        own = [0, 0]
        carried = [0, 0]
        size, spread = [], []
        for fold in FOLDS:
            m = load(npy, "Test", fold, mmap=True)
            blocks = bm.control_blocks(np.full(m.shape[1], fold + 1), lay[fold][2])
            q = quotes(prices, lay, fold, "Test", m[:FEATURES], labels(m))
            mid = q.sum(axis=0)
            change = forward_change(mid, blocks, k)
            y = classes(change)
            ok = y > 0
            n += np.bincount(y[ok], minlength=4)[1:]
            edges = _block_edges(blocks)
            for lo, hi in zip(edges[:-1], edges[1:]):
                block = y[lo : hi - KNOWN - k]
                # the target of i is the forward reading at i + KNOWN
                shifted = np.concatenate([np.full(KNOWN, 2, dtype=np.int8), block, np.full(k, 2)])
                a, b = direction_agreement(mid[lo:hi].astype(float), shifted, k)["forward"]
                own[0] += a
                own[1] += b
            last = last_known_move(mid, blocks)
            both = ok & (y != 2) & (last != 0)
            carried[0] += int(((last[both] > 0) == (y[both] == 1)).sum())
            carried[1] += int(both.sum())
            size.append(np.abs(change[ok & (y != 2)]) * mid[np.flatnonzero(ok & (y != 2)) + KNOWN] / 2)
            spread.append((q[0] - q[1])[ok])
        out[f"k{k}"] = {
            "shares_up_stationary_down": (n / n.sum()).tolist(),
            "sign_agrees_with_definition": own[0] / own[1],
            "sign_agrees_with_last_move": carried[0] / carried[1],
            "mean_absolute_change_ticks_when_moved": float(np.concatenate(size).mean()),
            "median_spread_ticks": float(np.median(np.concatenate(spread))),
        }
    return out


# ---------------------------------------------------------------------------
# Analysis
# ---------------------------------------------------------------------------


def paired(d: np.ndarray) -> dict:
    """Mean over folds, 95 % t interval and one-sided p for a mean above 0."""
    n = len(d)
    se = float(d.std(ddof=1) / np.sqrt(n))
    mean = float(d.mean())
    half = float(stats.t.ppf(0.975, df=n - 1) * se)
    p = float(stats.t.sf(mean / se, df=n - 1)) if se > 0 else float(mean <= 0)
    return {
        "difference_mean": mean,
        "ci95": [mean - half, mean + half],
        "p_one_sided": p,
        "folds_better": int((d > 0).sum()),
    }


def _with_holm(rows: list) -> dict:
    for r, reject in zip(rows, holm_reject(np.array([r["p_one_sided"] for r in rows]))):
        r["holm_reject"] = bool(reject)
    return {"comparisons": len(rows), "rows": rows}


def skill(res: dict) -> dict:
    """Every model and horizon against the trivial baselines of the same
    fold: macro F1 against the better one, direction AUC against the last
    known move read in its better direction."""
    rows = []
    for fam in MODELS:
        for k in HORIZONS:
            f1, direction = [], []
            for f in FOLDS:
                base = res[("ridge", k, f)]["baselines"]
                t = res[(fam, k, f)]["test"]
                f1.append(t["f1"] - max(base["majority"]["f1"], base["last_move"]["f1"]))
                a = base["last_move"]["direction_auc"]
                direction.append(t["direction_auc"] - max(a, 1 - a))
            for metric, d in (("f1", f1), ("direction_auc", direction)):
                rows.append({"family": fam, "k": k, "metric": metric, **paired(np.array(d))})
    return _with_holm(rows)


def against_ridge(res: dict) -> dict:
    rows = []
    for fam in MODELS[1:]:
        for k in HORIZONS:
            d = [res[(fam, k, f)]["test"]["f1"] - res[("ridge", k, f)]["test"]["f1"] for f in FOLDS]
            rows.append({"family": fam, "k": k, **paired(np.array(d))})
    return _with_holm(rows)


def shuffled_control(res: dict) -> dict:
    out = {}
    for fam, rec in bm.leakage_control(res).items():
        # mean over horizons, one value per fold: a refit on shuffled targets
        # ranks by chance in either direction, alike at every horizon
        a = np.array(
            [np.mean([res[(fam, k, f)]["permuted"]["direction_auc"] for k in HORIZONS]) for f in FOLDS]
        )
        lo, hi = paired(a)["ci95"]
        rec["permuted_direction_auc_mean"] = float(a.mean())
        rec["permuted_direction_auc_ci95"] = [lo, hi]
        rec["direction_passed"] = bool(abs(a.mean() - 0.5) <= 0.02 or lo <= 0.5 <= hi)
        out[fam] = rec
    return out


METRICS = ("f1", "accuracy", "move_auc", "direction_auc")


def _mean_sd(rows: list) -> dict:
    return {
        m: {
            "mean": float(np.mean([r[m] for r in rows])),
            "sd": float(np.std([r[m] for r in rows], ddof=1)),
            "by_fold": [r[m] for r in rows],
        }
        for m in METRICS
    }


def load_results(work: Path) -> dict:
    res = {}
    for p in sorted(Path(work).glob("fold*_k*_*.json")):
        r = json.loads(p.read_text(encoding="utf-8"))
        res[(r["family"], r["k"], r["fold"])] = r
    missing = [
        bm.job_name(f, k, fam)
        for fam in MODELS
        for k in HORIZONS
        for f in FOLDS
        if (fam, k, f) not in res
    ]
    if missing:
        raise ValueError(f"{len(missing)} results missing, first {missing[0]}")
    return res


def analyse(npy, layout_path, prices_path, work) -> dict:
    res = load_results(work)
    summary = {
        fam: {
            f"k{k}": {
                **_mean_sd([res[(fam, k, f)]["test"] for f in FOLDS]),
                "chosen_by_fold": [res[(fam, k, f)]["chosen"] for f in FOLDS],
            }
            for k in HORIZONS
        }
        for fam in MODELS
    }
    for b in ("majority", "last_move"):
        summary[b] = {
            f"k{k}": _mean_sd([res[("ridge", k, f)]["baselines"][b] for f in FOLDS])
            for k in HORIZONS
        }
    leak = {
        v: {
            f"k{k}": _mean_sd(
                [
                    json.loads((Path(work) / variant_name(f, k, v)).read_text(encoding="utf-8"))["test"]
                    for f in FOLDS
                ]
            )
            for k in HORIZONS
        }
        for v in VARIANTS
    }
    return {
        "target": {"known_samples_after_input": KNOWN, "threshold": THRESHOLD},
        "files": lookahead(npy, layout_path, prices_path),
        "targets": target_facts(npy, layout_path, prices_path),
        "summary": summary,
        "skill": skill(res),
        "against_ridge": against_ridge(res),
        "shuffled_control": shuffled_control(res),
        "base_at_the_input_trees": leak,
        "convergence_warnings": {
            fam: int(sum(r.get("convergence_warnings", 0) for (g, _, _), r in res.items() if g == fam))
            for fam in MODELS
        },
    }


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("convert", help="best quotes in ticks from the decimal-precision files")
    c.add_argument("--raw", type=Path, required=True)
    c.add_argument("--out", type=Path, required=True)
    for name in ("run", "deep", "analyse"):
        p = sub.add_parser(name)
        for a in ("npy", "layout", "prices", "work"):
            p.add_argument(f"--{a}", type=Path, required=True)
        if name == "run":
            p.add_argument("--workers", type=int, default=3)
            p.add_argument("--families", nargs="+", default=list(bm.FAMILIES))
        if name == "deep":
            p.add_argument("--device", default="cuda")
        if name == "analyse":
            p.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    if args.cmd == "convert":
        print(json.dumps(convert(args.raw, args.out), indent=2))
        return
    common = (args.npy, args.layout, args.prices, args.work)
    if args.cmd == "run":
        run_all(*common, args.workers, tuple(args.families))
    elif args.cmd == "deep":
        for fold in sorted(FOLDS, reverse=True):
            for k in HORIZONS:
                name = run_deep_job(*common, fold, k, args.device)
                print(f"{time.strftime('%H:%M:%S')} {name}", flush=True)
    else:
        text = json.dumps(_round(analyse(*common)), indent=2, sort_keys=True) + "\n"
        args.out.write_text(text, encoding="utf-8")
        print(text, end="")


if __name__ == "__main__":
    main()
