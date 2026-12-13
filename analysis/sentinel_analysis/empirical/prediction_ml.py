"""Gradient-boosted trees and a one-hidden-layer network in the mid-price
prediction benchmark.

Same features, start times, sets and scoring as `prediction`: settings are
chosen on the validation days from a fixed grid, the chosen model is refitted
on the fitting and validation days, and it is scored once on the test days.
Needs the optional extra `ml` (scikit-learn); the linear benchmark does not.

    python -m sentinel_analysis.empirical.prediction_ml \
        --processed data/processed/tardis/deribit --out prediction-nonlinear.json
    python -m sentinel_analysis.empirical.prediction_ml --recovery --out rec.json
"""

from __future__ import annotations

import argparse
import json
import warnings
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd
from sklearn.ensemble import (
    HistGradientBoostingClassifier,
    HistGradientBoostingRegressor,
)
from sklearn.exceptions import ConvergenceWarning
from sklearn.neural_network import MLPClassifier, MLPRegressor

from .microstructure import (
    BOOTSTRAP_RESAMPLES,
    TEST_DAYS,
    US,
    _ci,
    _load,
    holm,
)
from .prediction import (
    FEATURES,
    FIT_DAYS,
    HORIZONS,
    SEED,
    VALIDATION_DAYS,
    _comparison,
    _matrix,
    _round,
    _scales,
    _sigmoid,
    _tables,
    auc_prepare,
    choose_logistic,
    choose_ridge,
    fit_micro,
    log_loss,
    logistic_fit,
    ridge_fit,
    score_test,
    skill_interval,
    weighted_auc,
)

# Grid order is the tie order: the earlier entry wins a tie.
TREE_GRID = tuple(
    {"learning_rate": lr, "max_leaf_nodes": leaves, "max_iter": it}
    for lr in (0.05, 0.1)
    for leaves in (15, 63)
    for it in (100, 300)
)
NET_GRID = tuple(
    {"hidden": hidden, "alpha": alpha} for hidden in (16, 64) for alpha in (1e-4, 1e-2)
)
NET_EPOCHS = 50
NET_BATCH = 1024
MIN_SAMPLES_LEAF = 100


# ---------------------------------------------------------------------------
# Models
# ---------------------------------------------------------------------------


def tree_model(kind: str, setting: dict):
    cls = (
        HistGradientBoostingRegressor
        if kind == "reg"
        else HistGradientBoostingClassifier
    )
    return cls(
        learning_rate=setting["learning_rate"],
        max_leaf_nodes=setting["max_leaf_nodes"],
        max_iter=setting["max_iter"],
        min_samples_leaf=MIN_SAMPLES_LEAF,
        l2_regularization=0.0,
        early_stopping=False,
        random_state=SEED,
    )


@dataclass
class Net:
    """A network on features standardised on its fitting rows; for regression
    the target is standardised too and predictions are transformed back."""

    model: object
    mean: np.ndarray
    sd: np.ndarray
    y_mean: float = 0.0
    y_sd: float = 1.0

    def _z(self, X: np.ndarray) -> np.ndarray:
        return (X - self.mean) / self.sd

    def predict(self, X: np.ndarray) -> np.ndarray:
        return self.y_mean + self.y_sd * self.model.predict(self._z(X))

    def predict_proba(self, X: np.ndarray) -> np.ndarray:
        return self.model.predict_proba(self._z(X))


class Warnings:
    """Counts scikit-learn's convergence warnings instead of printing them."""

    count = 0


def _net_estimator(kind: str, setting: dict):
    cls = MLPRegressor if kind == "reg" else MLPClassifier
    return cls(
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


def net_fit(kind: str, setting: dict, X: np.ndarray, y: np.ndarray) -> Net:
    m, sd = _scales(X)
    est = _net_estimator(kind, setting)
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", ConvergenceWarning)
        if kind == "reg":
            y_mean, y_sd = float(y.mean()), float(y.std()) or 1.0
            est.fit((X - m) / sd, (y - y_mean) / y_sd)
            net = Net(est, m, sd, y_mean, y_sd)
        else:
            est.fit((X - m) / sd, y)
            net = Net(est, m, sd)
    Warnings.count += sum(issubclass(w.category, ConvergenceWarning) for w in caught)
    return net


def model_fit(family: str, kind: str, setting: dict, X: np.ndarray, y: np.ndarray):
    if family == "tree":
        return tree_model(kind, setting).fit(X, y)
    return net_fit(kind, setting, X, y)


def _prob_up(model, X: np.ndarray) -> np.ndarray:
    return model.predict_proba(X)[:, 1]


def _moved(df: pd.DataFrame) -> tuple[np.ndarray, np.ndarray]:
    m = df[df["dp"] != 0]
    return _matrix(m), (m["dp"] > 0).to_numpy()


def choose(
    family: str, kind: str, fit: pd.DataFrame, val: pd.DataFrame
) -> tuple[dict, list[float]]:
    """The grid setting with the smallest validation MSE (regression) or
    log-loss (direction, rows with a change); ties to the earlier entry."""
    grid = TREE_GRID if family == "tree" else NET_GRID
    if kind == "reg":
        xf, yf = _matrix(fit), fit["dp"].to_numpy()
        xv, yv = _matrix(val), val["dp"].to_numpy()
    else:
        xf, yf = _moved(fit)
        xv, yv = _moved(val)
    curve = []
    for setting in grid:
        model = model_fit(family, kind, setting, xf, yf)
        if kind == "reg":
            curve.append(float(((yv - model.predict(xv)) ** 2).mean()))
        else:
            curve.append(log_loss(yv, _prob_up(model, xv)))
    best = min(range(len(grid)), key=lambda i: (curve[i], i))
    return grid[best], curve


# ---------------------------------------------------------------------------
# Benchmark
# ---------------------------------------------------------------------------

FAMILIES = ("tree", "network")


def benchmark(
    fit: pd.DataFrame,
    val: pd.DataFrame,
    test: pd.DataFrame,
    n_boot: int = BOOTSTRAP_RESAMPLES,
    seed: int = SEED,
) -> dict:
    """Settings chosen on (fit, val) only, refitted on fit + val, scored once
    on test against the micro-price and, descriptively, the linear models."""
    both = pd.concat([fit, val], ignore_index=True)
    xb, yb = _matrix(both), both["dp"].to_numpy()
    xbm, ubm = _moved(both)

    chosen, curves, regs, clfs = {}, {}, {}, {}
    for fam in FAMILIES:
        key = "tree" if fam == "tree" else "net"
        s_reg, c_reg = choose(key, "reg", fit, val)
        s_clf, c_clf = choose(key, "clf", fit, val)
        chosen[fam] = {"regression": s_reg, "direction": s_clf}
        curves[fam] = {"regression_mse": c_reg, "direction_log_loss": c_clf}
        regs[fam] = model_fit(key, "reg", s_reg, xb, yb)
        clfs[fam] = model_fit(key, "clf", s_clf, xbm, ubm)

    # Linear counterparts, chosen and refitted as in the linear benchmark.
    lam_r, _ = choose_ridge(fit, val)
    lam_l, _ = choose_logistic(fit, val)
    ridge = ridge_fit(xb, yb, lam_r)
    logit = logistic_fit(xbm, ubm, lam_l)

    xt, y = _matrix(test), test["dp"].to_numpy()
    preds = {
        "micro_price": test["micro_adj"].to_numpy(),
        "ridge": ridge.predict(xt),
        "tree": regs["tree"].predict(xt),
        "network": regs["network"].predict(xt),
    }
    res, w, codes = score_test(y, preds, test["start_us"].to_numpy(), n_boot, seed)
    boot = res.pop("mse_boot")

    def mse_diff(a: str, b: str) -> dict:
        return _comparison(res["mse"][a] - res["mse"][b], boot[a] - boot[b])

    moved_t = y != 0
    up = (y[moved_t] > 0).astype(float)
    xm = xt[moved_t]
    probs = {fam: _prob_up(clfs[fam], xm) for fam in FAMILIES}
    scores = {k: v[moved_t] for k, v in preds.items()}
    scores["logistic"] = _sigmoid(logit.predict(xm))
    for fam in FAMILIES:
        scores[f"{fam}_classifier"] = probs[fam]
    codes_moved = codes[moved_t]
    auc, auc_ci, auc_boot = {}, {}, {}
    for k, sc in scores.items():
        prep = auc_prepare(sc, up)
        auc[k] = weighted_auc(prep, np.ones(len(up)))
        auc_boot[k] = np.array([weighted_auc(prep, wr[codes_moved]) for wr in w])
        auc_ci[k] = _ci(auc_boot[k])

    def auc_diff(a: str, b: str) -> dict:
        return _comparison(auc[a] - auc[b], auc_boot[a] - auc_boot[b])

    rng = np.random.default_rng(seed)
    base = res["mse"]["tree"]
    importance = {}
    for j, name in enumerate(FEATURES):
        xp = xt.copy()
        xp[:, j] = rng.permutation(xp[:, j])
        importance[name] = float(
            ((y - regs["tree"].predict(xp)) ** 2).mean() / base - 1
        )

    return {
        "n_fit": len(fit),
        "n_validation": len(val),
        "n_test": len(test),
        "n_test_moved": int(moved_t.sum()),
        "chosen": chosen,
        "validation_curves": curves,
        **res,
        "auc": auc,
        "auc_ci": auc_ci,
        "log_loss": {
            "logistic": log_loss(up, scores["logistic"]),
            **{fam: log_loss(up, probs[fam]) for fam in FAMILIES},
        },
        "tests": {
            "mse_difference_tree_minus_micro": mse_diff("tree", "micro_price"),
            "auc_difference_tree_minus_micro": auc_diff(
                "tree_classifier", "micro_price"
            ),
            "mse_difference_network_minus_micro": mse_diff("network", "micro_price"),
            "auc_difference_network_minus_micro": auc_diff(
                "network_classifier", "micro_price"
            ),
        },
        "descriptive": {
            "mse_difference_tree_minus_ridge": mse_diff("tree", "ridge"),
            "mse_difference_network_minus_ridge": mse_diff("network", "ridge"),
            "auc_difference_tree_minus_logistic": auc_diff(
                "tree_classifier", "logistic"
            ),
            "auc_difference_network_minus_logistic": auc_diff(
                "network_classifier", "logistic"
            ),
        },
        "tree_permutation_mse_increase": importance,
    }


def decide(horizons: dict) -> None:
    """Holm's correction over the nonlinear family only (four comparisons at
    each horizon); favours the model if rejected and in its favour."""
    keys = [(h, k) for h in horizons for k in horizons[h]["tests"]]
    rejected = holm([horizons[h]["tests"][k]["p_value"] for h, k in keys])
    for (h, k), rej in zip(keys, rejected):
        c = horizons[h]["tests"][k]
        c["holm_reject"] = bool(rej)
        better = c["mean"] < 0 if k.startswith("mse") else c["mean"] > 0
        c["favours_model"] = bool(rej and better)


def analyse(processed: Path) -> dict:
    fitted = fit_micro([_load(processed, d)[0] for d in FIT_DAYS])
    fit = _tables(FIT_DAYS, fitted, processed)
    val = _tables(VALIDATION_DAYS, fitted, processed)
    test = _tables(TEST_DAYS, fitted, processed)
    Warnings.count = 0
    result: dict = {
        "fit_days": FIT_DAYS,
        "validation_days": list(VALIDATION_DAYS),
        "test_days": TEST_DAYS,
        "features": list(FEATURES),
        "tree_grid": list(TREE_GRID),
        "network_grid": list(NET_GRID),
        "network_epochs": NET_EPOCHS,
        "horizons": {},
    }
    for h in HORIZONS:
        result["horizons"][str(h)] = benchmark(fit[h], val[h], test[h])
    decide(result["horizons"])
    result["network_convergence_warnings"] = Warnings.count
    return result


# ---------------------------------------------------------------------------
# Checks on simulated data
# ---------------------------------------------------------------------------


def _frames(rng, signal, m: int = 6_000) -> list[pd.DataFrame]:
    frames = []
    for k in range(3):
        x = rng.normal(size=(m, len(FEATURES)))
        df = pd.DataFrame(x, columns=list(FEATURES))
        df["dp"] = signal(x, rng)
        df["start_us"] = (np.arange(m) * 10 + k * 10 * m) * US
        frames.append(df)
    return frames


def _nonlinear(x: np.ndarray) -> np.ndarray:
    return np.sin(2.0 * x[:, 0]) + x[:, 1] * x[:, 2]


def recovery(reps: int = 20, noise_reps: int = 50, seed: int = SEED) -> dict:
    rng = np.random.default_rng(seed)
    reg_wins = {fam: 0 for fam in FAMILIES}
    clf_wins = {fam: 0 for fam in FAMILIES}
    for _ in range(reps):
        fit, val, test = _frames(
            rng, lambda x, r: _nonlinear(x) + r.normal(size=len(x))
        )
        both = pd.concat([fit, val], ignore_index=True)
        xb, yb = _matrix(both), both["dp"].to_numpy()
        xt, yt = _matrix(test), test["dp"].to_numpy()
        lam, _ = choose_ridge(fit, val)
        ridge_mse = ((yt - ridge_fit(xb, yb, lam).predict(xt)) ** 2).mean()
        for fam, key in (("tree", "tree"), ("network", "net")):
            s, _ = choose(key, "reg", fit, val)
            mse = ((yt - model_fit(key, "reg", s, xb, yb).predict(xt)) ** 2).mean()
            reg_wins[fam] += mse < ridge_mse

        fit, val, test = _frames(
            rng,
            lambda x, r: np.where(
                _nonlinear(x) + r.logistic(size=len(x)) > 0, 1.0, -1.0
            ),
        )
        both = pd.concat([fit, val], ignore_index=True)
        xbm, ubm = _moved(both)
        xt, ut = _moved(test)
        lam, _ = choose_logistic(fit, val)
        ones = np.ones(len(ut))
        logit_auc = weighted_auc(
            auc_prepare(logistic_fit(xbm, ubm, lam).predict(xt), ut), ones
        )
        for fam, key in (("tree", "tree"), ("network", "net")):
            s, _ = choose(key, "clf", fit, val)
            p = _prob_up(model_fit(key, "clf", s, xbm, ubm), xt)
            clf_wins[fam] += weighted_auc(auc_prepare(p, ut), ones) > logit_auc

    noise = {fam: {"above": 0, "contains": 0, "below": 0} for fam in FAMILIES}
    for _ in range(noise_reps):
        fit, val, test = _frames(rng, lambda x, r: r.normal(size=len(x)))
        both = pd.concat([fit, val], ignore_index=True)
        xb, yb = _matrix(both), both["dp"].to_numpy()
        for fam, key in (("tree", "tree"), ("network", "net")):
            s, _ = choose(key, "reg", fit, val)
            lo, hi = skill_interval(
                test["dp"].to_numpy(),
                model_fit(key, "reg", s, xb, yb).predict(_matrix(test)),
                test["start_us"].to_numpy(),
                n_boot=500,
            )
            noise[fam]["above"] += lo > 0
            noise[fam]["below"] += hi < 0
            noise[fam]["contains"] += lo <= 0 <= hi
    return {
        "replications": reps,
        "noise_replications": noise_reps,
        "nonlinear_regression_beats_ridge": reg_wins,
        "nonlinear_direction_beats_logistic": clf_wins,
        "regression_passes": all(v >= reps - 2 for v in reg_wins.values()),
        "direction_passes": all(v >= reps - 2 for v in clf_wins.values()),
        "noise_target": {
            fam: {
                "skill_interval_above_0": int(v["above"]),
                "skill_interval_contains_0": int(v["contains"]),
                "skill_interval_below_0": int(v["below"]),
                "false_wins_at_most_5": bool(v["above"] <= 5),
            }
            for fam, v in noise.items()
        },
    }


# ---------------------------------------------------------------------------
# Command line
# ---------------------------------------------------------------------------


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--processed", type=Path)
    ap.add_argument("--recovery", action="store_true")
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args(argv)
    if args.recovery:
        res = recovery()
    elif args.processed is not None:
        res = analyse(args.processed)
    else:
        ap.error("give --processed or --recovery")
    text = json.dumps(_round(res), indent=2, sort_keys=True) + "\n"
    print(text, end="")
    args.out.write_text(text, encoding="utf-8")


if __name__ == "__main__":
    main()
