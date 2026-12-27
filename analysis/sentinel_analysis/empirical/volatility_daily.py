"""Out-of-sample forecasts of the next day's realised variance, on 123 days in a row.

The daily counterpart of `volatility_forecast`: heterogeneous autoregressions on the last day, week
and month (Corsi 2009) against the last value, the mean of the past and a GARCH model, on the trades
of the BTC perpetual of the Hyperliquid exchange, 2025-10-01 to 2026-01-31 ("An Open Book: Level 4
Order Book Data from the Hyperliquid Exchange", Albers, Cucuringu, Howison and Shestopaloff, Zenodo,
10.5281/zenodo.18184441, CC BY 4.0). `extract` keeps the time, price and size of the BTC trades and
nothing else of the archives; what it writes stays local.

    python -m sentinel_analysis.empirical.volatility_daily extract --archives FOLDER --work FOLDER
    python -m sentinel_analysis.empirical.volatility_daily check --out docs/evidence/volatility-daily-recovery.json
    python -m sentinel_analysis.empirical.volatility_daily analyse --work FOLDER \
        --out docs/evidence/volatility-daily.json
"""

from __future__ import annotations

import argparse
import gzip
import json
import math
import re
import tarfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import stats

from ..confirmatory import write
from .volatility_forecast import (LOSSES, confidence_set, dm_test, fit_garch, garch_filter, holm)

DATA = ("Hyperliquid BTC perpetual, trades, 2025-10-01 to 2026-01-31; "
        "doi 10.5281/zenodo.18184441, CC BY 4.0")
DAYS = tuple(d.strftime("%Y%m%d") for d in pd.date_range("2025-10-01", "2026-01-31"))
SECONDS = 86_400
STEP = 300
# A price is known for this long after its trade.
FRESH = 60
NEEDED = 0.9
WINDOWS = (1, 5, 22)
FIRST_FIT = 30
MODELS = ("last", "mean", "har", "har_jump", "har_semi", "garch")
COMPARISONS = (("har", "last"), ("har", "mean"), ("har", "garch"), ("har_jump", "har"),
               ("har_semi", "har"))
LAGS = 4
BLOCK = 5
RESAMPLES = 10_000
SEED = 7272


# --- trades --------------------------------------------------------------------------------

# Nothing after the size is read: the rest of a record names the traders.
TRADE = re.compile(rb'\{"coin":"BTC","side":"[AB]","time":"(\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)'
                   rb'(?:\.(\d{1,9}))?","px":"([\d.]+)","sz":"([\d.]+)"')


def read_trades(text: bytes, day: str) -> np.ndarray:
    """Rows (nanoseconds of the day, price, size) of one day, a repeated record once, in order of
    time. Two trades may be alike, so a record is a repeat only if the whole line is."""
    rows, seen = [], set()
    for line in text.split(b"\n"):
        m = TRADE.match(line)
        if not m:
            continue
        year, month, date, h, mi, s, frac, px, sz = m.groups()
        if year + month + date != day.encode():
            continue
        key = hash(line)
        if key in seen:
            continue
        seen.add(key)
        ns = (int(h) * 3600 + int(mi) * 60 + int(s)) * 10**9 + int((frac or b"0").ljust(9, b"0"))
        rows.append((ns, float(px), float(sz)))
    out = np.array(rows, dtype=[("ns", "i8"), ("px", "f8"), ("sz", "f8")])
    return out[np.argsort(out["ns"], kind="stable")]


def per_second(trades: np.ndarray) -> np.ndarray:
    """(last price, trades, size) of every second of a day; the price is NaN without a trade."""
    out = np.zeros((SECONDS, 3))
    out[:, 0] = np.nan
    second = trades["ns"] // 10**9
    out[second, 0] = trades["px"]  # in order of time, so the last one stays
    np.add.at(out[:, 1], second, 1)
    np.add.at(out[:, 2], second, trades["sz"])
    return out


def extract_day(archive: Path, day: str, out: Path) -> None:
    target = out / f"{day}.npy"
    if target.exists():
        return
    parts = []
    with tarfile.open(archive) as tar:
        for member in tar:
            if member.isfile() and member.name.split("/")[-2:-1] == [day]:
                file = tar.extractfile(member)
                if file is not None:
                    parts.append(read_trades(gzip.decompress(file.read()), day))
    trades = np.concatenate(parts) if parts else read_trades(b"", day)
    part = target.with_suffix(".part.npy")
    np.save(part, per_second(trades[np.argsort(trades["ns"], kind="stable")]))
    part.replace(target)


def extract(archives: Path, out: Path, workers: int) -> None:
    out.mkdir(parents=True, exist_ok=True)
    with ProcessPoolExecutor(workers) as pool:
        jobs = [pool.submit(extract_day, archives / f"trades_{d[:4]}_{d[4:6]}.tar", d, out)
                for d in DAYS]
        for j in jobs:
            j.result()


# --- daily measures -------------------------------------------------------------------------

def day_measures(seconds: np.ndarray, before: float = math.nan) -> dict:
    """Variance measures of one day in (1e-4)^2 a day, the day's return in 1e-4 and the share of the
    5-minute returns that both ends allow. `before` is the last price of the day before."""
    price = pd.Series(seconds[:, 0]).ffill(limit=FRESH).to_numpy()
    x = 1e4 * np.log(price)
    r = x[STEP:] - x[:-STEP]
    known = np.isfinite(r)
    out: dict = {"share": float(known.mean()), "close": math.nan, "return": math.nan}
    traded = seconds[np.isfinite(seconds[:, 0]), 0]
    if len(traded):
        out["close"] = float(traded[-1])
        out["return"] = float(1e4 * math.log(traded[-1] / before))
    names = ("rv", "bv", "up", "down")
    if out["share"] < NEEDED:
        return out | dict.fromkeys(names, math.nan)
    pairs = np.abs(r[STEP:]) * np.abs(r[:-STEP])
    r = r[known]
    per_day = SECONDS / STEP
    return out | {"rv": per_day * float(np.mean(r * r)),
                  "bv": per_day * math.pi / 2 * float(np.nanmean(pairs)),
                  "up": per_day * float(np.mean(np.where(r > 0, r * r, 0.0))),
                  "down": per_day * float(np.mean(np.where(r < 0, r * r, 0.0)))}


def daily_table(work: Path) -> pd.DataFrame:
    rows, before = [], math.nan
    for d in DAYS:
        m = day_measures(np.load(work / f"{d}.npy"), before)
        before = m["close"] if math.isfinite(m["close"]) else before
        rows.append({"day": d, **m})
    return pd.DataFrame(rows)


# --- forecasts ------------------------------------------------------------------------------

def lagged(rv: np.ndarray, t: int) -> list[float]:
    """Logs of the means over the last day, week and month before day t; NaN where fewer than two
    thirds of the days count."""
    out = []
    for w in WINDOWS:
        part = rv[max(t - w, 0):t]
        good = part[np.isfinite(part)]
        enough = t >= w and len(good) >= 2 / 3 * w
        out.append(math.log(good.mean()) if enough else math.nan)
    return out


def row(table: pd.DataFrame, t: int, model: str) -> list[float]:
    """What a model reads for day t; nothing of day t or later."""
    x = [1.0, *lagged(table["rv"].to_numpy(), t)]
    last = table.iloc[t - 1]
    if model == "har_jump":
        x.append(math.log(max(last["rv"], last["bv"]) / last["bv"]))
    elif model == "har_semi":
        x[1:2] = [math.log(last["up"]), math.log(last["down"])]
    return x


def forecast_log_linear(table: pd.DataFrame, t: int, model: str) -> tuple[float, np.ndarray]:
    """Fitted on every earlier day."""
    rv = table["rv"].to_numpy()
    x = np.array([row(table, s, model) for s in range(WINDOWS[-1], t)])
    y = np.log(rv[WINDOWS[-1]:t])
    good = np.isfinite(x).all(axis=1) & np.isfinite(y)
    now = np.array(row(table, t, model))
    if good.sum() < FIRST_FIT or not np.isfinite(now).all():
        return math.nan, np.full(len(now), math.nan)
    x, y = x[good], y[good]
    coef, *_ = np.linalg.lstsq(x, y, rcond=None)
    left = y - x @ coef
    s2 = float(left @ left) / (len(y) - x.shape[1])
    return math.exp(float(now @ coef) + s2 / 2), coef


def forecast_garch(table: pd.DataFrame, t: int) -> float:
    """The recursion starts at the mean square of the past: on so few returns the fitted model may
    have no long-run variance."""
    r = table["return"].to_numpy()[:t]
    r = r[np.isfinite(r)]
    g = fit_garch([r])
    return garch_filter(r, float(np.mean(r * r)), g["omega"], g["alpha"], g["beta"])[1]


def forecasts(table: pd.DataFrame) -> pd.DataFrame:
    """Every model's forecast of each day that has one from all of them."""
    rv = table["rv"].to_numpy()
    rows = []
    for t in range(WINDOWS[-1] + FIRST_FIT, len(table)):
        if not math.isfinite(rv[t]) or not math.isfinite(rv[t - 1]):
            continue
        h = {"last": float(rv[t - 1]), "mean": float(np.nanmean(rv[:t]))}
        for m in ("har", "har_jump", "har_semi"):
            h[m] = forecast_log_linear(table, t, m)[0]
        if not all(map(math.isfinite, h.values())):
            continue
        rows.append({"day": table["day"].iloc[t], "rv": float(rv[t]), **h,
                     "garch": forecast_garch(table, t)})
    return pd.DataFrame(rows)


# --- tests ----------------------------------------------------------------------------------

def small_sample_test(d: np.ndarray) -> dict:
    """Diebold-Mariano for one-step forecasts with the correction of Harvey, Leybourne and Newbold."""
    n = len(d)
    raw = dm_test(d, np.zeros(n), LAGS)
    t = raw["t"] * math.sqrt((n - 1) / n)
    return {"mean": raw["mean"], "t": t, "p": float(2 * stats.t.sf(abs(t), n - 1))}


def block_interval(d: np.ndarray, rng: np.random.Generator) -> list[float]:
    n = len(d)
    starts = rng.integers(0, n - BLOCK + 1, (RESAMPLES, -(-n // BLOCK)))
    take = (starts[:, :, None] + np.arange(BLOCK)).reshape(RESAMPLES, -1)[:, :n]
    return [float(q) for q in np.quantile(d[take].mean(axis=1), [0.025, 0.975])]


def judge(f: pd.DataFrame) -> dict:
    rng = np.random.default_rng(SEED)
    rv = f["rv"].to_numpy()
    losses = {k: np.column_stack([loss(rv, f[m].to_numpy()) for m in MODELS])
              for k, loss in LOSSES.items()}
    q = dict(zip(MODELS, losses["qlike"].T))
    tests = {f"{a} less {b}": {**small_sample_test(q[a] - q[b]),
                               "interval": block_interval(q[a] - q[b], rng),
                               "days_lower": int((q[a] < q[b]).sum()), "days": len(rv)}
             for a, b in COMPARISONS}
    for r, rejected in zip(tests.values(), holm([r["p"] for r in tests.values()])):
        low, high = r["interval"]
        r["finding"] = ("lower" if rejected and high < 0 else "higher" if rejected and low > 0
                        else "no difference shown")
    same = np.zeros(len(rv))
    return {"forecasts": len(rv), "first": f["day"].iloc[0], "last": f["day"].iloc[-1],
            "mean_loss": {k: dict(zip(MODELS, v.mean(axis=0).tolist())) for k, v in losses.items()},
            "tests_qlike": tests,
            "confidence_set_p": {k: dict(zip(MODELS, confidence_set(v, same, SEED).tolist()))
                                 for k, v in losses.items()}}


def analyse(work: Path) -> dict:
    table = daily_table(work)
    f = forecasts(table)
    counted = table["rv"].notna()
    last = int(np.flatnonzero(table["day"] == f["day"].iloc[-1])[0])
    _, coef = forecast_log_linear(table, last, "har")
    return {"data": DATA, "days": len(table), "days_counted": int(counted.sum()),
            "days_left_out": table["day"][~counted].tolist(),
            "volatility_percent_a_year": {
                k: float(1e-2 * math.sqrt(365 * v)) for k, v in (
                    ("mean", table["rv"].mean()), ("calmest_day", table["rv"].min()),
                    ("wildest_day", table["rv"].max()))},
            "har_coefficients_of_the_last_forecast": coef.tolist(), **judge(f)}


# --- checks on simulated data ---------------------------------------------------------------

TRUE_HAR = (1.0, 0.35, 0.3, 0.2)
TRUE_SD = 0.45


def simulate_table(rng: np.random.Generator, n: int = len(DAYS), burn: int = 200) -> pd.DataFrame:
    """Days whose log variance follows a known autoregression on day, week and month."""
    level = math.exp((TRUE_HAR[0] + TRUE_SD**2 / 2) / (1 - sum(TRUE_HAR[1:])))
    rv = np.full(n + burn, level)
    for t in range(WINDOWS[-1], n + burn):
        x = np.array([1.0, *lagged(rv, t)])
        rv[t] = math.exp(float(x @ TRUE_HAR) + TRUE_SD * rng.standard_normal())
    rv = rv[burn:]
    return pd.DataFrame({"day": list(DAYS[:n]), "rv": rv, "bv": rv, "up": rv / 2, "down": rv / 2,
                         "return": np.sqrt(rv) * rng.standard_normal(n)})


def dependent(rng: np.random.Generator, n: int, rho: float) -> np.ndarray:
    z, x = rng.standard_normal(n), 0.0
    out = np.empty(n)
    for i in range(n):
        x = z[i] if i == 0 else rho * x + math.sqrt(1 - rho * rho) * z[i]
        out[i] = x
    return out


def check(series: int = 200, sets: int = 1_000, set_checks: int = 300) -> dict:
    rng = np.random.default_rng(SEED)
    coefs = np.array([forecast_log_linear(simulate_table(rng), len(DAYS) - 1, "har")[1]
                      for _ in range(series)])
    error, sd = coefs.mean(axis=0) - TRUE_HAR, coefs.std(axis=0, ddof=1)
    rates = {str(rho): float(np.mean([small_sample_test(dependent(rng, 70, rho))["p"] < 0.05
                                      for _ in range(sets)])) for rho in (0.0, 0.3)}
    held = 0
    for i in range(set_checks):
        common = rng.standard_normal((70, 1))
        losses = common + rng.standard_normal((70, 6)) + np.array([0, 0, 0.2, 0.4, 0.8, 1.0])
        held += confidence_set(losses, np.zeros(70), i, 1_000)[:2].min() > 0.10
    return {"simulated": True, "true": list(TRUE_HAR), "mean_error": error.tolist(), "sd": sd.tolist(),
            "coefficients_come_back": bool((np.abs(error) <= sd).all()),
            "false_rejections_at_5_percent": rates,
            "test_is_not_too_eager": max(rates.values()) <= 0.07,
            "best_models_in_the_90_percent_set": float(held / set_checks),
            "set_holds_the_best": bool(held / set_checks >= 0.86)}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    e = sub.add_parser("extract", help="take the BTC trades out of the archives")
    e.add_argument("--archives", type=Path, required=True)
    e.add_argument("--workers", type=int, default=6)
    c = sub.add_parser("check", help="the checks on simulated data")
    a = sub.add_parser("analyse", help="forecast and judge")
    for p in (e, a):
        p.add_argument("--work", type=Path, required=True)
    for p in (c, a):
        p.add_argument("--out", type=Path, required=True)
    o = ap.parse_args(argv)
    if o.command == "extract":
        extract(o.archives, o.work, o.workers)
    else:
        write(o.out, check() if o.command == "check" else analyse(o.work))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
