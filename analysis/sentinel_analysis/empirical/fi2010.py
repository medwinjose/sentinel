"""FI-2010 limit-order-book benchmark: data layout and the fold structure.

FI-2010 (Ntakaris, Magris, Kanniainen, Gabbouj and Iosifidis, 2018; CC BY 4.0,
dataset 73eb48d7-4dbc-4a10-a52a-da745b47a649 on Fairdata) holds ten trading
days of five Nasdaq Nordic stocks as 144 normalised features per order-book
event and five three-class labels of the mean mid-price change over the next
k = 1, 2, 3, 5 and 10 events. The benchmark's anchored folds are given as
files: fold d trains on days 1 … d and tests on day d + 1.

The files carry no day or stock column. Each training file lists the stocks
one after another, each stock's days in order, and each fold is z-scored on
its own training file. The training file of fold d is therefore fold d − 1's
training file followed, stock by stock, by fold d − 1's test file, all under
one affine change of scale per feature. `layout` recovers the day and stock of
every sample of every training file by merging the two files of the previous
fold into it under that change of scale, and the stock of every test file
except the last one (day 10, which no later fold contains). Day 10's stock
blocks are inferred by an ordered split on the price features, a rule that
`layout` checks on the eight test files whose blocks the merge gives.

    python -m sentinel_analysis.empirical.fi2010 convert \
        --raw data/raw/fi2010/zscore_noauction --npy data/processed/fi2010/npy
    python -m sentinel_analysis.empirical.fi2010 layout \
        --npy data/processed/fi2010/npy --out fi2010-layout.json
"""

from __future__ import annotations

import argparse
import hashlib
import json
from dataclasses import dataclass
from pathlib import Path

import numpy as np

FEATURES = 144
ROWS = 149
HORIZONS = (1, 2, 3, 5, 10)
FOLDS = tuple(range(1, 10))
STOCKS = 5
NAME = "{kind}_Dst_NoAuction_ZScore_CF_{fold}"


# ---------------------------------------------------------------------------
# Files
# ---------------------------------------------------------------------------


def read_text(path: Path) -> np.ndarray:
    """One fold file: 149 whitespace-separated rows, one column per sample."""
    rows = []
    with Path(path).open("r", encoding="ascii") as f:
        for line in f:
            if line.strip():
                rows.append(np.array(line.split(), dtype=np.float64))
    widths = {len(r) for r in rows}
    if len(rows) != ROWS or len(widths) != 1:
        raise ValueError(f"{path}: {len(rows)} rows, widths {sorted(widths)}")
    return np.vstack(rows)


def file_name(kind: str, fold: int) -> str:
    return NAME.format(kind=kind, fold=fold)


def convert(raw: Path, npy: Path) -> dict:
    """Read every z-score no-auction fold file and store it as an array."""
    npy.mkdir(parents=True, exist_ok=True)
    files = {}
    for kind in ("Train", "Test"):
        for fold in FOLDS:
            name = file_name(kind, fold)
            src = raw / f"{name}.txt"
            digest = hashlib.sha256(src.read_bytes()).hexdigest()
            m = read_text(src)
            np.save(npy / f"{name}.npy", m)
            files[name] = {"sha256": digest, "samples": int(m.shape[1])}
    return files


def load(npy: Path, kind: str, fold: int, mmap: bool = False) -> np.ndarray:
    return np.load(Path(npy) / f"{file_name(kind, fold)}.npy", mmap_mode="r" if mmap else None)


def labels(m: np.ndarray) -> np.ndarray:
    """Labels as integers 1, 2, 3, one row per horizon."""
    lab = m[FEATURES:ROWS]
    out = lab.astype(np.int8)
    if not np.array_equal(out, lab) or not np.isin(out, (1, 2, 3)).all():
        raise ValueError("labels outside {1, 2, 3}")
    return out


# ---------------------------------------------------------------------------
# Layout
# ---------------------------------------------------------------------------


def affine(source: np.ndarray, target: np.ndarray) -> tuple[np.ndarray, np.ndarray]:
    """Per-row a, b with target ≈ a·source + b, fitted on matching columns.
    A constant row maps by a shift."""
    a = np.ones(source.shape[0])
    b = np.zeros(source.shape[0])
    for r in range(source.shape[0]):
        x, y = source[r], target[r]
        if np.ptp(x) == 0:
            b[r] = float(np.mean(y) - np.mean(x))
            continue
        A = np.vstack([x, np.ones_like(x)]).T
        (a[r], b[r]), *_ = np.linalg.lstsq(A, y, rcond=None)
    return a, b


def _close(x: np.ndarray, y: np.ndarray, tol: float) -> bool:
    return bool(np.all(np.abs(x - y) <= tol * (1.0 + np.abs(y))))


@dataclass
class Merge:
    """Which earlier file and column each column of a training file came from."""

    newer: np.ndarray  # True where the column comes from the previous test file
    index: np.ndarray  # column in that file
    ambiguous: int  # columns that matched both files (resolved by continuity)
    worst: float  # largest relative difference of an accepted match


def merge(
    target: np.ndarray,
    older: np.ndarray,
    newer: np.ndarray,
    fit_columns: int = 1_000,
    tol: float = 1e-6,
) -> Merge:
    """Two-pointer merge of `older` (previous training file) and `newer`
    (previous test file) into `target` (this training file). Both keep their
    column order. The change of scale is fitted on the first columns, which
    always come from `older`; every column must match one file exactly up to
    the text files' eight significant digits."""
    f = FEATURES
    a, b = affine(older[:f, :fit_columns], target[:f, :fit_columns])
    o = a[:, None] * older[:f] + b[:, None]
    n = a[:, None] * newer[:f] + b[:, None]
    t = target[:f]
    lab_t, lab_o, lab_n = target[f:], older[f:], newer[f:]
    i = k = 0
    src = np.zeros(target.shape[1], dtype=bool)
    idx = np.zeros(target.shape[1], dtype=np.int64)
    ambiguous, worst, last = 0, 0.0, False
    for j in range(target.shape[1]):
        y = t[:, j]
        mo = (
            i < o.shape[1]
            and np.array_equal(lab_o[:, i], lab_t[:, j])
            and _close(o[:, i], y, tol)
        )
        mn = (
            k < n.shape[1]
            and np.array_equal(lab_n[:, k], lab_t[:, j])
            and _close(n[:, k], y, tol)
        )
        if mo and mn:
            ambiguous += 1
            use_new = last
        elif mo or mn:
            use_new = mn
        else:
            raise ValueError(f"column {j} matches neither file (i={i}, k={k})")
        x = n[:, k] if use_new else o[:, i]
        worst = max(worst, float(np.max(np.abs(x - y) / (1.0 + np.abs(y)))))
        src[j], idx[j] = use_new, (k if use_new else i)
        if use_new:
            k += 1
        else:
            i += 1
        last = use_new
    if i != older.shape[1] or k != newer.shape[1]:
        raise ValueError(f"unused columns: older {older.shape[1] - i}, newer {newer.shape[1] - k}")
    return Merge(src, idx, ambiguous, worst)


def runs(flag: np.ndarray) -> list[tuple[bool, int, int]]:
    """Maximal runs (value, start, length) of a boolean array."""
    out, start = [], 0
    for j in range(1, len(flag) + 1):
        if j == len(flag) or flag[j] != flag[start]:
            out.append((bool(flag[start]), start, j - start))
            start = j
    return out


PRICE_ROWS = tuple(range(0, 40, 2))


def split_stocks(test: np.ndarray, centroids: np.ndarray, rows=PRICE_ROWS) -> np.ndarray:
    """Cut a test file into STOCKS contiguous blocks in stock order, choosing
    the four cuts that minimise the squared distance of each column's price
    features to its block's stock mean (dynamic programming). Returns the
    first column of blocks 1 … STOCKS − 1."""
    rows = list(rows)
    x = test[rows].T
    cost = ((x[:, None, :] - centroids[None, :, rows]) ** 2).sum(axis=2)
    n, S = cost.shape
    c = np.vstack([np.zeros(S), np.cumsum(cost, axis=0)])
    best = np.full((S, n + 1), np.inf)
    arg = np.zeros((S, n + 1), dtype=np.int64)
    best[0] = c[:, 0]
    best[0, 0] = np.inf  # every block, the first one included, is non-empty
    for s in range(1, S):
        prev = best[s - 1] - c[:, s]
        runmin = np.minimum.accumulate(prev)
        # position of the running minimum (first one on ties)
        is_new = np.concatenate([[True], prev[1:] < runmin[:-1]])
        runarg = np.maximum.accumulate(np.where(is_new, np.arange(n + 1), 0))
        best[s, 1:] = runmin[:-1] + c[1:, s]
        arg[s, 1:] = runarg[:-1]
    cuts, j = [], n
    for s in range(S - 1, 0, -1):
        j = int(arg[s, j])
        cuts.append(j)
    return np.array(cuts[::-1], dtype=np.int64)


def stock_means(train: np.ndarray, day: np.ndarray, stock: np.ndarray, d: int) -> np.ndarray:
    """Mean features of each stock on day d of a training file."""
    return np.vstack(
        [train[:FEATURES, (day == d) & (stock == s)].mean(axis=1) for s in range(STOCKS)]
    )


@dataclass
class Layout:
    """Day (1–10) and stock (0–4) of every sample, per fold and file."""

    train_day: dict  # fold -> array
    train_stock: dict  # fold -> array
    test_stock: dict  # fold -> array (the last fold's is inferred, see layout)
    merges: dict  # fold (2–9) -> Merge
    split_check: list  # per test file 1–8: inferred cuts minus the merged ones


def layout(npy: Path, fit_columns: int = 1_000) -> Layout:
    """Recover day and stock of every sample from the fold files alone.
    `fit_columns` must not exceed the first stock's first block (3 454 in the
    data)."""
    merges = {}
    for fold in FOLDS[1:]:
        merges[fold] = merge(
            load(npy, "Train", fold),
            load(npy, "Train", fold - 1),
            load(npy, "Test", fold - 1),
            fit_columns=fit_columns,
        )
    train_day, train_stock, test_stock = {}, {}, {}
    for fold in FOLDS[1:]:
        rs = runs(merges[fold].newer)
        if len(rs) != 2 * STOCKS or [r[0] for r in rs] != [False, True] * STOCKS:
            raise ValueError(f"fold {fold}: {len(rs)} runs, not old/new per stock")
    # The first training file holds day 1 only; its stocks are the older runs
    # of the second training file.
    first = runs(merges[2].newer)
    n1 = sum(r[2] for r in first if not r[0])
    train_day[1] = np.ones(n1, dtype=np.int8)
    train_stock[1] = np.repeat(
        np.arange(STOCKS, dtype=np.int8), [r[2] for r in first if not r[0]]
    )
    for fold in FOLDS[1:]:
        m = merges[fold]
        prev_day, prev_stock = train_day[fold - 1], train_stock[fold - 1]
        day = np.empty(len(m.newer), dtype=np.int8)
        stock = np.empty(len(m.newer), dtype=np.int8)
        day[~m.newer] = prev_day[m.index[~m.newer]]
        stock[~m.newer] = prev_stock[m.index[~m.newer]]
        day[m.newer] = fold
        s = -1
        for new, start, length in runs(m.newer):
            if new:
                stock[start : start + length] = s
            else:
                s += 1
                if not np.all(stock[start : start + length] == s):
                    raise ValueError(f"fold {fold}: older run {s} mixes stocks")
        train_day[fold], train_stock[fold] = day, stock
        # The previous test file, in order, by the stock of its runs here.
        test_stock[fold - 1] = stock[m.newer][np.argsort(m.index[m.newer])]
    # The last test file (day 10) is in no later file: its stock blocks are
    # inferred by split_stocks from day 9's stock means. The same rule is
    # checked on the eight test files whose blocks the merge gives.
    check = []
    for fold in FOLDS:
        train = load(npy, "Train", fold)
        cen = stock_means(train, train_day[fold], train_stock[fold], fold)
        cuts = split_stocks(load(npy, "Test", fold), cen)
        if fold == FOLDS[-1]:
            n = load(npy, "Test", fold).shape[1]
            test_stock[fold] = np.repeat(
                np.arange(STOCKS, dtype=np.int8), np.diff(np.concatenate([[0], cuts, [n]]))
            )
        else:
            true = np.flatnonzero(np.diff(test_stock[fold]) != 0) + 1
            check.append((cuts - true).tolist())
    return Layout(train_day, train_stock, test_stock, merges, check)


def direction_agreement(mid: np.ndarray, lab: np.ndarray, k: int) -> dict:
    """Within one block: how often an up or down label has the sign of the
    mid change the paper's definition gives read forward (mean mid of
    i+1 … i+k against i) and moved k samples back (mean of i−k+1 … i
    against i−k). Returns agreement counts for both readings."""
    c = np.concatenate([[0.0], np.cumsum(mid)])
    n = len(mid)
    out = {}
    for name, cols in (("forward", np.arange(n - k)), ("backward", np.arange(k, n))):
        if name == "forward":
            change = (c[cols + k + 1] - c[cols + 1]) / k - mid[cols]
        else:
            change = (c[cols + 1] - c[cols - k + 1]) / k - mid[cols - k]
        y = lab[cols]
        moved = y != 2
        out[name] = (int(((change[moved] > 0) == (y[moved] == 1)).sum()), int(moved.sum()))
    return out


def label_alignment(npy: Path, layout_path: Path) -> dict:
    """Share of up and down labels of the test files whose sign agrees with
    the forward and with the backward reading of the label's definition, by
    horizon, using the level-1 mid (rows 0 and 2) within each stock block."""
    lay = load_layout(layout_path)
    res = {}
    for fold in FOLDS:
        m = load(npy, "Test", fold)
        mid = (m[0] + m[2]) / 2
        lab = labels(m)
        stock = lay[fold][2]
        for h, k in enumerate(HORIZONS):
            rec = res.setdefault(f"k{k}", {"forward": [], "backward": []})
            agree = {"forward": [0, 0], "backward": [0, 0]}
            for s in range(STOCKS):
                idx = np.flatnonzero(stock == s)
                for name, (a, n) in direction_agreement(mid[idx], lab[h, idx], k).items():
                    agree[name][0] += a
                    agree[name][1] += n
            for name in ("forward", "backward"):
                rec[name].append(agree[name][0] / agree[name][1])
    return {
        k: {name: {"mean": float(np.mean(v)), "min": float(np.min(v))} for name, v in r.items()}
        for k, r in res.items()
    }


def save_layout(lay: Layout, path: Path) -> None:
    """Day and stock arrays of every file, for workers that need no merge."""
    arrays = {}
    for fold in FOLDS:
        arrays[f"train_day_{fold}"] = lay.train_day[fold]
        arrays[f"train_stock_{fold}"] = lay.train_stock[fold]
        arrays[f"test_stock_{fold}"] = lay.test_stock[fold]
    np.savez(path, **arrays)


def load_layout(path: Path) -> dict:
    """fold -> (train_day, train_stock, test_stock)."""
    z = np.load(path)
    return {
        fold: (z[f"train_day_{fold}"], z[f"train_stock_{fold}"], z[f"test_stock_{fold}"])
        for fold in FOLDS
    }


def describe(lay: Layout, npy: Path) -> dict:
    """Counts by fold, day and stock, and the class shares of each file."""
    out = {"folds": {}}
    for fold in FOLDS:
        tr = labels(load(npy, "Train", fold))
        te = labels(load(npy, "Test", fold))
        day, stock = lay.train_day[fold], lay.train_stock[fold]
        rec = {
            "train_samples": int(tr.shape[1]),
            "test_samples": int(te.shape[1]),
            "test_day": fold + 1,
            "train_by_day": {int(d): int((day == d).sum()) for d in np.unique(day)},
            "train_by_stock_day": [
                [int(((stock == s) & (day == d)).sum()) for d in range(1, fold + 1)]
                for s in range(STOCKS)
            ],
            "test_by_stock": [int((lay.test_stock[fold] == s).sum()) for s in range(STOCKS)],
            "test_stocks_inferred": fold == FOLDS[-1],
            "train_class_shares": {
                f"k{k}": [float((tr[h] == c).mean()) for c in (1, 2, 3)]
                for h, k in enumerate(HORIZONS)
            },
            "test_class_shares": {
                f"k{k}": [float((te[h] == c).mean()) for c in (1, 2, 3)]
                for h, k in enumerate(HORIZONS)
            },
        }
        if fold in lay.merges:
            m = lay.merges[fold]
            rec["merge_ambiguous"] = m.ambiguous
            rec["merge_worst_relative_difference"] = m.worst
        out["folds"][str(fold)] = rec
    out["stock_split_check"] = {
        "rule": "ordered five-block split by squared distance of the 20 price "
        "features to each stock's mean on the previous day",
        "inferred_minus_merged_cuts_test_files_1_to_8": lay.split_check,
    }
    return out


def _round(o):
    if isinstance(o, dict):
        return {k: _round(v) for k, v in o.items()}
    if isinstance(o, (list, tuple)):
        return [_round(v) for v in o]
    if isinstance(o, (bool, np.bool_)):
        return bool(o)
    if isinstance(o, np.integer):
        return int(o)
    if isinstance(o, (float, np.floating)):
        v = float(o)
        return None if not np.isfinite(v) else float(f"{v:.6g}")
    return o


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("convert", help="text fold files to arrays")
    c.add_argument("--raw", type=Path, required=True)
    c.add_argument("--npy", type=Path, required=True)
    c.add_argument("--manifest", type=Path)
    lo = sub.add_parser("layout", help="day and stock of every sample")
    lo.add_argument("--npy", type=Path, required=True)
    lo.add_argument("--out", type=Path, required=True)
    lo.add_argument("--cache", type=Path, help="write day and stock arrays (.npz)")
    args = ap.parse_args(argv)
    if args.cmd == "convert":
        files = convert(args.raw, args.npy)
        text = json.dumps(files, indent=2, sort_keys=True) + "\n"
        print(text, end="")
        if args.manifest:
            args.manifest.write_text(text, encoding="utf-8")
        return
    lay = layout(args.npy)
    if args.cache:
        save_layout(lay, args.cache)
    res = describe(lay, args.npy)
    text = json.dumps(_round(res), indent=2, sort_keys=True) + "\n"
    print(text, end="")
    args.out.write_text(text, encoding="utf-8")


if __name__ == "__main__":
    main()
