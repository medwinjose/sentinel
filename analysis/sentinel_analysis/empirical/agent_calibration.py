"""Parameters of the simulator's estimated configuration, taken from Deribit BTC-PERPETUAL
data, and its validation against held-out days.

The data side runs the backtester's ``depth`` command on each day (full-depth replay, samples
every 0.1 s of receive time, level changes by distance, aggressive orders with the imbalance
before them). Parameters come from the first six days only; the simulator, run with them, is
compared with the last six days on the depth profile, the total depth, the distance to the next
level, the spread, the variance that order-flow imbalance explains and the mid's variance.

Units: one simulator tick is one Deribit tick (0.5 USD), one lot is 10 USD (the contract size),
time is in seconds.

    python -m sentinel_analysis.empirical.agent_calibration \\
        --raw data/raw/tardis/deribit --processed data/processed/tardis/deribit \\
        --out docs/evidence/agent-calibration.json --rust engine/crates/agents/src/estimated.rs
    python -m sentinel_analysis.empirical.agent_calibration --validate \\
        --raw data/raw/tardis/deribit --processed data/processed/tardis/deribit \\
        --params docs/evidence/agent-calibration.json --out docs/evidence/agent-calibration-validation.json
"""

from __future__ import annotations

import argparse
import json
import math
import os
import subprocess
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np
import pandas as pd
from scipy.optimize import minimize_scalar

from sentinel_analysis.data.replay_check import find_binary
from sentinel_analysis.empirical.microstructure import TEST_DAYS, TRAIN_DAYS
from sentinel_analysis.empirical.touch_transitions import UNSEEN_DAYS
from sentinel_analysis.empirical.queue_reactive import agent_intervals
from sentinel_analysis.hawkes.calibration import calibrate_hawkes, spread_ties

TICK_USD = 0.5
LOT_USD = 10
MAX_DISTANCE = 20
SAMPLE_US = 100_000
QUANTILES = 101
HAWKES_TIE_SEED = 29
MIN_KERNEL_DAYS = 4
# Hand-set kernel kept if too few days give a converged fit (the standard preset's shape).
FALLBACK_BRANCHING = 0.5 / 1.5
FALLBACK_BETA = 1.5
# The training-day mid variance at 60 s (ticks² per second), from the queue-reactive analysis.
SIGMA_SQ_SOURCE = "docs/evidence/queue-reactive.json: data.train.rv_60s"
# Fill-intensity decay per tick (train fit, exponential model rejected).
KAPPA_SOURCE = "docs/evidence/microstructure.json: fill_intensity.exclude_negative.kappa_per_tick"
VALIDATION_SEEDS = list(range(3100, 3120))
VALIDATION_STEPS = 400_000


# ---------------------------------------------------------------------------
# Data side: the backtester's depth command
# ---------------------------------------------------------------------------


def parse_depth(text: str) -> dict:
    """Parses the ``key=value`` lines of ``sentinel-backtest depth``."""
    out: dict = {}
    for line in text.splitlines():
        if "=" not in line:
            continue
        k, v = line.split("=", 1)
        if k in ("increase_sizes", "aggressive_sizes"):
            pairs = [p.split(":") for p in v.split(",") if p]
            out[k] = {int(a): int(b) for a, b in pairs}
        elif "," in v or k in ("bid_depth", "ask_depth", "spread_counts",
                               "increases_by_distance", "imbalance_regression"):
            out[k] = np.array([float(x) for x in v.split(",") if x])
        else:
            out[k] = float(v)
    return out


SERIES_DTYPE = np.dtype(
    [
        ("ts", "<i8"),
        ("segment", "<i8"),
        ("mid", "<f8"),
        ("imbalance", "<f8"),
        ("touch", "<f8"),
        ("depth", "<f8"),
        ("spread", "<f8"),
        ("bid_gap", "<f8"),
        ("ask_gap", "<f8"),
    ]
)


def read_series(path: Path) -> np.ndarray:
    return np.fromfile(path, dtype=SERIES_DTYPE)


def depth_paths(processed: Path, day: str) -> tuple[Path, Path]:
    d = processed / "depth"
    return d / f"depth_{day}.txt", d / f"series_{day}.bin"


def run_depth(raw: Path, processed: Path, day: str, binary: str) -> str:
    stats, series = depth_paths(processed, day)
    stats.parent.mkdir(parents=True, exist_ok=True)
    cmd = [binary, "depth",
           "--l2", str(raw / f"incremental_book_L2_{day}_BTC-PERPETUAL.csv.gz"),
           "--trades", str(raw / f"trades_{day}_BTC-PERPETUAL.csv.gz"),
           "--interval-us", str(SAMPLE_US), "--series-out", str(series)]
    out = subprocess.run(cmd, check=True, capture_output=True, text=True).stdout
    stats.write_text(out, encoding="utf-8")
    return day


def ensure_depth(raw: Path, processed: Path, days: list[str], workers: int) -> None:
    missing = [d for d in days if not all(p.exists() for p in depth_paths(processed, d))]
    if not missing:
        return
    binary = str(find_binary())
    with ProcessPoolExecutor(max_workers=workers) as ex:
        list(ex.map(run_depth, [raw] * len(missing), [processed] * len(missing), missing,
                    [binary] * len(missing)))


def load_stats(processed: Path, days: list[str]) -> list[dict]:
    return [parse_depth(depth_paths(processed, d)[0].read_text(encoding="utf-8")) for d in days]


def pooled(stats: list[dict]) -> dict:
    """Sums of every count and histogram over days."""
    out: dict = {}
    for s in stats:
        for k, v in s.items():
            if isinstance(v, dict):
                acc = out.setdefault(k, {})
                for a, b in v.items():
                    acc[a] = acc.get(a, 0) + b
            elif k == "interval_us":
                out[k] = v
            else:
                out[k] = out.get(k, 0) + v
    return out


# ---------------------------------------------------------------------------
# Estimators
# ---------------------------------------------------------------------------


def power_law_probabilities(mu: float, max_distance: int = MAX_DISTANCE) -> np.ndarray:
    w = (np.arange(max_distance + 1) + 1.0) ** -(1.0 + mu)
    return w / w.sum()


def power_law_mle(counts: np.ndarray) -> float:
    """μ of P(d) ∝ (d + 1)^−(1+μ), d = 0 … len(counts) − 1, by maximum likelihood."""
    counts = np.asarray(counts, dtype=float)
    top = len(counts) - 1

    def nll(mu: float) -> float:
        return -float(counts @ np.log(power_law_probabilities(mu, top)))

    res = minimize_scalar(nll, bounds=(-1.0, 10.0), method="bounded",
                          options={"xatol": 1e-10})
    return float(res.x)


def quantile_table(hist: dict[int, int], unit: float = LOT_USD, points: int = QUANTILES) -> list[int]:
    """Quantiles at p = 0, 1/(points−1), …, 1 of a size histogram (size → count), in whole
    units rounded up (at least 1): the smallest size whose cumulative share reaches p."""
    sizes = np.array(sorted(hist), dtype=float)
    counts = np.array([hist[int(s)] for s in sizes], dtype=float)
    cdf = np.cumsum(counts) / counts.sum()
    out = []
    for p in np.linspace(0.0, 1.0, points):
        i = int(np.searchsorted(cdf, p - 1e-12, side="left"))
        i = min(i, len(sizes) - 1)
        out.append(max(1, math.ceil(sizes[i] / unit - 1e-9)))
    return out


def table_draw(table: list[int], u: float) -> int:
    """The simulator's draw from a quantile table for u in [0, 1): the point at or below
    u, a step function (``NoiseTrader`` and ``InformedTrader``). The last point (the largest
    size) is never drawn, so sizes above the 99th percentile are left out."""
    i = min(int(u * (len(table) - 1)), len(table) - 2)
    return table[i]


def mean_lifetime(stats: dict) -> float:
    """Mean resting quantity within 20 ticks (both sides) over the cancelled quantity per
    second within 20 ticks (decreases less trades)."""
    seconds = stats["samples"] * SAMPLE_US / 1e6
    resting = (stats["bid_depth"].sum() + stats["ask_depth"].sum()) / stats["samples"]
    cancelled = (stats["decreased_within"] - stats["traded"]) / seconds
    return float(resting / cancelled)


def imbalance_reaction(reg: np.ndarray) -> float:
    """θ = 2 × the slope of y = a + b x from the sums n, Σx, Σx², Σy, Σxy."""
    n, sx, sxx, sy, sxy = (float(v) for v in reg)
    return float(2.0 * (n * sxy - sx * sy) / (n * sxx - sx * sx))


def lagged_pairs(series: np.ndarray, horizon_s: float) -> tuple[np.ndarray, np.ndarray]:
    """(imbalance at t, mid(t + h) − mid(t)) for samples t and t + h of one segment, both kept."""
    lag = int(round(horizon_s * 1e6 / SAMPLE_US))
    ts, seg = series["ts"], series["segment"]
    j = np.searchsorted(ts, ts + lag * SAMPLE_US)
    ok = j < len(ts)
    jj = np.where(ok, j, 0)
    ok &= (ts[jj] == ts + lag * SAMPLE_US) & (seg[jj] == seg)
    i = np.nonzero(ok)[0]
    return series["imbalance"][i], series["mid"][jj[i]] - series["mid"][i]


def slope_sums(x: np.ndarray, y: np.ndarray) -> np.ndarray:
    return np.array([len(x), x.sum(), (x * x).sum(), y.sum(), (x * y).sum()], dtype=float)


def slope(s: np.ndarray) -> float:
    n, sx, sxx, sy, sxy = s
    return float((n * sxy - sx * sy) / (n * sxx - sx * sx))


def hawkes_day(processed: Path, day: str) -> dict:
    ev = pd.read_parquet(processed / f"trade_events_{day}.parquet", columns=["ts_us"])
    t = (ev["ts_us"].to_numpy() - ev["ts_us"].to_numpy().min()) / 1e6
    t = spread_ties(t, 1e-3, seed=HAWKES_TIE_SEED)
    r = calibrate_hawkes(t, T_end=float(math.ceil(t[-1])))
    return {"day": day, "events": int(len(t)), "mu": r.fitted_mu, "alpha": r.fitted_alpha,
            "beta": r.fitted_beta, "branching": r.branching_ratio,
            "converged": bool(r.convergence_success and not r.pinned_parameters)}


# ---------------------------------------------------------------------------
# Parameters
# ---------------------------------------------------------------------------


def estimate(raw: Path, processed: Path, workers: int, repo: Path) -> dict:
    ensure_depth(raw, processed, TRAIN_DAYS + TEST_DAYS, workers)
    st = pooled(load_stats(processed, TRAIN_DAYS))
    seconds = st["samples"] * SAMPLE_US / 1e6
    dist = st["increases_by_distance"]
    passive_rate = float(dist.sum() / seconds)
    crossing_rate = float(st["aggressive_orders"] / seconds)
    rate = passive_rate + crossing_rate
    all_increases = dist.sum() + st["increases_inside"] + st["increases_beyond"]

    kernel_days = [hawkes_day(processed, d) for d in TRAIN_DAYS]
    good = [k for k in kernel_days if k["converged"]]
    if len(good) >= MIN_KERNEL_DAYS:
        branching = float(np.median([k["branching"] for k in good]))
        beta = float(np.median([k["beta"] for k in good]))
        kernel_source = "median over converged training days"
    else:
        branching, beta = FALLBACK_BRANCHING, FALLBACK_BETA
        kernel_source = "hand-set fallback: fewer than four training days converged"

    psi = {}
    for h in (1.0, 5.0):
        s = np.zeros(5)
        for d in TRAIN_DAYS:
            x, y = lagged_pairs(read_series(depth_paths(processed, d)[1]), h)
            s += slope_sums(x, y)
        psi[h] = (slope(s), int(s[0]))

    qr = json.loads((repo / "docs/evidence/queue-reactive.json").read_text(encoding="utf-8"))
    ms = json.loads((repo / "docs/evidence/microstructure.json").read_text(encoding="utf-8"))
    sigma_sq = float(qr["data"]["train"]["rv_60s"])
    kappa = float(ms["fill_intensity"]["exclude_negative"]["kappa_per_tick"])

    return {
        "units": {"tick_usd": TICK_USD, "lot_usd": LOT_USD, "time": "seconds"},
        "train_days": TRAIN_DAYS,
        "observed_seconds": seconds,
        "noise": {
            "rate_per_s": rate,
            "passive_rate_per_s": passive_rate,
            "crossing_rate_per_s": crossing_rate,
            "p_cross": crossing_rate / rate,
            "hawkes": {
                "branching": branching,
                "beta": beta,
                "alpha": branching * beta,
                "mu": rate * (1.0 - branching),
                "source": kernel_source,
                "days": kernel_days,
            },
            "placement_exponent": power_law_mle(dist),
            "max_passive_distance": MAX_DISTANCE,
            "increases_by_distance": dist,
            "increases_inside_share": float(st["increases_inside"] / all_increases),
            "increases_beyond_share": float(st["increases_beyond"] / all_increases),
            "passive_size_table": quantile_table(st["increase_sizes"]),
            "crossing_size_table": quantile_table(st["aggressive_sizes"]),
            "mean_lifetime_s": mean_lifetime(st),
            "imbalance_reaction": imbalance_reaction(st["imbalance_regression"]),
            "aggressive_orders_with_imbalance": int(st["imbalance_regression"][0]),
        },
        "market_maker": {
            "imbalance_weight": psi[1.0][0],
            "imbalance_weight_pairs": psi[1.0][1],
            "imbalance_weight_5s": psi[5.0][0],
            "sigma_sq": sigma_sq,
            "sigma_sq_source": SIGMA_SQ_SOURCE,
            "kappa": kappa,
            "kappa_source": KAPPA_SOURCE,
        },
        "fundamental": {"sigma_sq": sigma_sq},
    }


def rust_constants(p: dict) -> str:
    """The Rust module of the estimated configuration's values."""
    n, mm = p["noise"], p["market_maker"]
    h = n["hawkes"]

    def table(name: str, values: list[int]) -> str:
        rows = ",\n".join("    " + ", ".join(str(v) for v in values[i:i + 10])
                          for i in range(0, len(values), 10))
        return f"#[rustfmt::skip]\npub const {name}: [u64; {len(values)}] = [\n{rows},\n];\n"

    return (
        "//! Values of the estimated configuration, taken from data, written by\n"
        "//! `python -m sentinel_analysis.empirical.agent_calibration` from the first six days of\n"
        "//! Deribit BTC-PERPETUAL data (`docs/evidence/agent-calibration.json`). One tick is 0.5 USD,\n"
        "//! one lot 10 USD, time in seconds. Do not edit by hand.\n\n"
        f"/// Baseline μ of the noise trader's arrivals, per second.\n"
        f"pub const NOISE_MU: f64 = {h['mu']!r};\n"
        f"/// Jump α of the noise trader's arrival intensity, per second.\n"
        f"pub const NOISE_ALPHA: f64 = {h['alpha']!r};\n"
        f"/// Decay β of the noise trader's arrival intensity, per second.\n"
        f"pub const NOISE_BETA: f64 = {h['beta']!r};\n"
        f"/// Probability that a noise arrival crosses the spread.\n"
        f"pub const NOISE_P_CROSS: f64 = {n['p_cross']!r};\n"
        f"/// θ: imbalance reaction of crossing orders.\n"
        f"pub const NOISE_IMBALANCE_REACTION: f64 = {n['imbalance_reaction']!r};\n"
        f"/// Mean lifetime of a resting noise order, seconds.\n"
        f"pub const NOISE_MEAN_LIFETIME: f64 = {n['mean_lifetime_s']!r};\n"
        f"/// μ of the placement law P(d) ∝ (d + 1)^−(1+μ).\n"
        f"pub const NOISE_PLACEMENT_EXPONENT: f64 = {n['placement_exponent']!r};\n"
        f"/// ψ: the market maker's imbalance weight, ticks.\n"
        f"pub const MM_IMBALANCE_WEIGHT: f64 = {mm['imbalance_weight']!r};\n"
        f"/// σ² of the fundamental value and of the market maker, ticks² per second.\n"
        f"pub const SIGMA_SQ: f64 = {mm['sigma_sq']!r};\n"
        f"/// κ of the market maker, per tick.\n"
        f"pub const MM_KAPPA: f64 = {mm['kappa']!r};\n"
        "/// Quantiles (0, 1, …, 100 %) of passive order sizes, lots.\n"
        + table("PASSIVE_SIZES", n["passive_size_table"])
        + "/// Quantiles (0, 1, …, 100 %) of crossing order sizes, lots.\n"
        + table("CROSSING_SIZES", n["crossing_size_table"])
    )


# ---------------------------------------------------------------------------
# Validation
# ---------------------------------------------------------------------------


def depth_statistics(stats: dict, lot: float = LOT_USD) -> dict:
    """Statistics of a pooled depth record (data) in lots."""
    profile = stats["bid_depth"] + stats["ask_depth"]
    n = stats["samples"]
    return {
        "depth_profile": (profile / profile.sum()).tolist(),
        "total_depth_lots": float(profile.sum() / n / lot),
        "mean_next_level_gap": float(stats["gap_sum"] / stats["next_level_found"]),
        "next_level_share": float(stats["next_level_found"] / stats["side_samples"]),
        "wide_spread_share": float(stats["spread_counts"][2:].sum() / stats["spread_counts"].sum()),
    }


def _sim_job(args):
    seed, steps = args
    from sentinel_analysis import engine

    r = engine.run_simulation(seed=seed, steps=steps, preset="estimated", spoofer="absent")
    dp, x = agent_intervals(r.mids, r.ofi)
    n60 = (len(r.mids) - 1) // 600
    m60 = r.mids[: n60 * 600 + 1 : 600]
    gap = r.gap_counts
    return {
        "samples": len(r.mids),
        "depth": (r.bid_depth + r.ask_depth) * len(r.mids),
        "spread": r.spread_counts,
        "gap": gap,
        "ofi": np.array([len(x), x.sum(), dp.sum(), (x * x).sum(), (dp * dp).sum(), (x * dp).sum()]),
        "rv1": np.array([(dp**2).sum(), len(dp) * 1.0]),
        "rv60": np.array([(np.diff(m60) ** 2).sum(), n60 * 60.0]),
    }


def _r2(s: np.ndarray) -> float:
    n, sx, sy, sxx, syy, sxy = s
    cov = sxy - sx * sy / n
    return float(cov * cov / ((sxx - sx * sx / n) * (syy - sy * sy / n)))


def model_statistics(workers: int, seeds=VALIDATION_SEEDS, steps=VALIDATION_STEPS) -> dict:
    with ProcessPoolExecutor(max_workers=workers) as ex:
        res = list(ex.map(_sim_job, [(s, steps) for s in seeds]))
    n = sum(r["samples"] for r in res)
    depth = sum(r["depth"] for r in res)
    spread = sum(r["spread"] for r in res)
    gap = sum(r["gap"] for r in res)  # side samples, found, gap sum
    ofi = sum(r["ofi"] for r in res)
    rv1 = sum(r["rv1"] for r in res)
    rv60 = sum(r["rv60"] for r in res)
    return {
        "seeds": [seeds[0], seeds[-1]],
        "steps": steps,
        "simulated_hours": n * SAMPLE_US / 1e6 / 3600,
        "depth_profile": (depth / depth.sum()).tolist(),
        "total_depth_lots": float(depth.sum() / n),
        "mean_next_level_gap": float(gap[2] / gap[1]) if gap[1] else float("nan"),
        "next_level_share": float(gap[1] / gap[0]) if gap[0] else float("nan"),
        "wide_spread_share": float(spread[2:].sum() / spread.sum()),
        "ofi_r2_1s": _r2(ofi),
        "rv_1s": float(rv1[0] / rv1[1]),
        "rv_60s": float(rv60[0] / rv60[1]),
    }


def ratio_pass(model: float, train: float, test: float) -> dict:
    r = model / test
    limit = max(math.log(2.0), 2.0 * abs(math.log(train / test)))
    return {"ratio": r, "log_limit": limit, "pass": bool(abs(math.log(r)) <= limit)}


def difference_pass(model: float, train: float, test: float) -> dict:
    dlt = model - test
    limit = max(0.10, 2.0 * abs(train - test))
    return {"difference": dlt, "limit": limit, "pass": bool(abs(dlt) <= limit)}


def total_variation(p, q) -> float:
    return 0.5 * float(np.abs(np.asarray(p) - np.asarray(q)).sum())


def criteria(model: dict, train: dict, test: dict) -> dict:
    tv_tt = total_variation(train["depth_profile"], test["depth_profile"])
    tv = total_variation(model["depth_profile"], test["depth_profile"])
    out = {
        "depth_profile": {"tv": tv, "tv_train_test": tv_tt, "limit": max(0.10, 2 * tv_tt),
                          "pass": bool(tv <= max(0.10, 2 * tv_tt))},
        "total_depth": ratio_pass(model["total_depth_lots"], train["total_depth_lots"],
                                  test["total_depth_lots"]),
        "next_level_gap": ratio_pass(model["mean_next_level_gap"], train["mean_next_level_gap"],
                                     test["mean_next_level_gap"]),
        "next_level_share": difference_pass(model["next_level_share"], train["next_level_share"],
                                            test["next_level_share"]),
        "wide_spread": ratio_pass(model["wide_spread_share"], train["wide_spread_share"],
                                  test["wide_spread_share"]),
        "ofi_r2_1s": difference_pass(model["ofi_r2_1s"], train["ofi_r2_1s"], test["ofi_r2_1s"]),
        "rv_1s": ratio_pass(model["rv_1s"], train["rv_1s"], test["rv_1s"]),
        "rv_60s": ratio_pass(model["rv_60s"], train["rv_60s"], test["rv_60s"]),
    }
    out["all_pass"] = all(v["pass"] for v in out.values())
    out["passed"] = sum(v["pass"] for k, v in out.items() if isinstance(v, dict))
    return out


def criteria_at(model: dict, data: dict, reference: dict) -> dict:
    """The eight checks against other days, with the numerical limits of an earlier judgement
    (`reference`, an output of `criteria`) instead of limits computed from those days."""
    out = {}
    tv = total_variation(model["depth_profile"], data["depth_profile"])
    limit = reference["depth_profile"]["limit"]
    out["depth_profile"] = {"tv": tv, "limit": limit, "pass": bool(tv <= limit)}
    for check, key in (("total_depth", "total_depth_lots"),
                       ("next_level_gap", "mean_next_level_gap"),
                       ("wide_spread", "wide_spread_share"),
                       ("rv_1s", "rv_1s"), ("rv_60s", "rv_60s")):
        ratio, limit = model[key] / data[key], reference[check]["log_limit"]
        out[check] = {"ratio": ratio, "log_limit": limit,
                      "pass": bool(abs(math.log(ratio)) <= limit)}
    for check in ("next_level_share", "ofi_r2_1s"):
        dlt, limit = model[check] - data[check], reference[check]["limit"]
        out[check] = {"difference": dlt, "limit": limit, "pass": bool(abs(dlt) <= limit)}
    out["all_pass"] = all(v["pass"] for v in out.values())
    out["passed"] = sum(v["pass"] for v in out.values() if isinstance(v, dict))
    return out


def unseen_data(raw: Path, processed: Path, repo: Path, workers: int) -> dict:
    """The data side of the eight checks, for the six days no estimate or check has used."""
    ensure_depth(raw, processed, UNSEEN_DAYS, workers)
    d = depth_statistics(pooled(load_stats(processed, UNSEEN_DAYS)))
    tt = json.loads(
        (repo / "docs/evidence/touch-transitions-unseen.json").read_text(encoding="utf-8"))
    if tt["unseen_days"] != UNSEEN_DAYS:
        raise ValueError("the recorded statistics are of other days")
    for k in ("ofi_r2_1s", "rv_1s", "rv_60s"):
        d[k] = tt["data"]["fixed"][k]
        d[k + "_ci"] = tt["data"]["fixed"][k + "_ci"]
    return d


def validation_data(processed: Path, repo: Path) -> dict:
    """The data side of the eight checks, for the training and the test days."""
    qr = json.loads((repo / "docs/evidence/queue-reactive.json").read_text(encoding="utf-8"))
    data = {}
    for name, days in (("train", TRAIN_DAYS), ("test", TEST_DAYS)):
        d = depth_statistics(pooled(load_stats(processed, days)))
        for k in ("ofi_r2_1s", "rv_1s", "rv_60s"):
            d[k] = qr["data"][name][k]
            d[k + "_ci"] = qr["data"][name][k + "_ci"]
        data[name] = d
    return data


def validate(raw: Path, processed: Path, workers: int, repo: Path, params: dict) -> dict:
    ensure_depth(raw, processed, TRAIN_DAYS + TEST_DAYS, workers)
    data = validation_data(processed, repo)
    model = model_statistics(workers)
    return {
        "parameters": "docs/evidence/agent-calibration.json",
        "data": data,
        "model": model,
        "criteria_train": criteria(model, data["train"], data["train"]),
        "criteria_test": criteria(model, data["train"], data["test"]),
        "note": "simulation (model) against Deribit data; the model in its own ticks and lots",
    }


def _plain(x):
    if isinstance(x, dict):
        return {str(k): _plain(v) for k, v in x.items()}
    if isinstance(x, (list, tuple, np.ndarray)):
        return [_plain(v) for v in x]
    if isinstance(x, (np.floating, float)):
        v = float(x)
        return None if not math.isfinite(v) else round(v, 9)
    if isinstance(x, (np.integer,)):
        return int(x)
    if isinstance(x, np.bool_):
        return bool(x)
    return x


def write_json(path: Path, obj: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(_plain(obj), indent=1, sort_keys=True) + "\n", encoding="utf-8")


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path, default=Path("data/raw/tardis/deribit"))
    ap.add_argument("--processed", type=Path, default=Path("data/processed/tardis/deribit"))
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--rust", type=Path, help="write the Rust constants module here")
    ap.add_argument("--validate", action="store_true")
    ap.add_argument("--params", type=Path, help="default: docs/evidence/agent-calibration.json")
    ap.add_argument("--workers", type=int, default=min(6, os.cpu_count() or 1))
    a = ap.parse_args(argv)
    repo = Path(__file__).resolve().parents[3]
    if a.validate:
        path = a.params or repo / "docs/evidence/agent-calibration.json"
        params = json.loads(path.read_text(encoding="utf-8"))
        write_json(a.out, validate(a.raw, a.processed, a.workers, repo, params))
        return
    p = _plain(estimate(a.raw, a.processed, a.workers, repo))
    write_json(a.out, p)
    if a.rust:
        a.rust.write_text(rust_constants(p), encoding="utf-8")


if __name__ == "__main__":
    main()
