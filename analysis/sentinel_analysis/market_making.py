"""Quoting strategies compared on the backtester: join the touch, Avellaneda-Stoikov with a
constant risk horizon, the Gueant-Lehalle-Fernandez-Tapia approximation, and the latter with a
fair value moved towards the weighted mid.

Both model-based rules quote at a distance linear in inventory: bid at f - (h + q w), ask at
f + (h - q w), with q in lots. `glft` and `avellaneda_stoikov` give (h, w) in ticks from the
model inputs; the backtester's `quote` strategy places the orders. Parameters are chosen on the
six training days; the six test days have judged earlier analyses of this data, so the
comparison on them is a second look. Results are statements about these strategies under the
stated fill model, latency and fees, not claims that any of them is profitable.

    python -m sentinel_analysis.market_making --raw data/raw/tardis/deribit \
        --out docs/evidence/market-making.json
    python -m sentinel_analysis.market_making --simulation \
        --out docs/evidence/market-making-simulation.json

The second command is the secondary, uncalibrated setting: the simulator's own
Avellaneda-Stoikov market maker over the same skews per lot, without the spoofer.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import re
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np
from scipy import stats

from sentinel_analysis.backtest import run_day
from sentinel_analysis.data.replay_check import find_binary

TRAIN_DAYS = ["2025-12-01", "2026-01-01", "2026-02-01", "2026-03-01", "2026-04-01",
              "2026-05-01"]
TEST_DAYS = ["2026-06-01", "2026-07-01", "2026-08-01", "2026-09-01", "2026-10-01",
             "2026-11-01"]
GAMMAS = [0.001, 0.003, 0.01, 0.03, 0.1]
BETAS = [0.5, 1.0]
HORIZON_S = 1.0
QTY = 100
MAX_LOTS = 10
MAIN = {"model": "proportional", "latency_us": 10_000}
HORIZONS_US = "100000,1000000,5000000,10000000,60000000"
EVIDENCE = Path(__file__).resolve().parents[2] / "docs" / "evidence"


def glft(gamma: float, sigma2: float, k: float, a: float) -> tuple[float, float]:
    """(h, w) in ticks from the GLFT approximation (Gueant, Lehalle and Fernandez-Tapia,
    section 4): bid distance h + q w, ask distance h - q w, with
    w = sqrt(sigma2 gamma / (2 k A) (1 + gamma/k)^(1 + k/gamma)), h = ln(1 + gamma/k)/gamma
    + w/2."""
    w = math.sqrt(sigma2 * gamma / (2 * k * a) * (1 + gamma / k) ** (1 + k / gamma))
    return math.log1p(gamma / k) / gamma + w / 2, w


def avellaneda_stoikov(gamma: float, sigma2: float, k: float,
                       horizon: float = HORIZON_S) -> tuple[float, float]:
    """(h, w) in ticks for Avellaneda-Stoikov with a constant risk horizon: reservation price
    s - q gamma sigma2 H, total spread gamma sigma2 H + (2/gamma) ln(1 + gamma/k)."""
    w = gamma * sigma2 * horizon
    return w / 2 + math.log1p(gamma / k) / gamma, w


def inputs(evidence: Path = EVIDENCE) -> dict:
    """sigma2 (mean realised kernel of the training days, ticks^2/s), k and A (training fill
    intensity, per tick and per second) from the committed estimates."""
    vol = json.loads((evidence / "volatility.json").read_text(encoding="utf-8"))
    fill = json.loads((evidence / "microstructure.json").read_text(encoding="utf-8"))
    fit = fill["fill_intensity"]["exclude_negative"]
    sigma2 = float(np.mean([vol["by_day"][d]["rk"]["value"] for d in TRAIN_DAYS]))
    return {"sigma2": sigma2, "k": fit["kappa_per_tick"], "A": fit["A_per_s"],
            "mean_mid_usd": {d: vol["by_day"][d]["mean_mid_usd"] for d in vol["by_day"]}}


def configs(inp: dict) -> dict[str, list[str]]:
    """Backtester options of every strategy in the training grid, by name."""
    out = {"S0": ["--strategy", "join-touch", "--max-position", str(QTY * MAX_LOTS)]}
    for g in GAMMAS:
        for name, (h, w) in (("S1", avellaneda_stoikov(g, inp["sigma2"], inp["k"])),
                             ("S2", glft(g, inp["sigma2"], inp["k"], inp["A"]))):
            out[f"{name} gamma={g}"] = quote_options(h, w, 0.0)
    return out


def quote_options(h: float, w: float, beta: float) -> list[str]:
    return ["--strategy", "quote", "--half-spread-ticks", repr(h), "--skew-ticks", repr(w),
            "--beta", repr(beta), "--max-lots", str(MAX_LOTS)]


def common(models: str, latencies: str, maker_fee_bp: float) -> list[str]:
    return ["--models", models, "--latencies-us", latencies, "--qty", str(QTY),
            "--maker-fee-bp", repr(maker_fee_bp), "--taker-fee-bp", "0.0",
            "--contract", "inverse", "--horizons-us", HORIZONS_US,
            "--attribution-horizon-us", "1000000"]


def run_grid(raw: Path, days: list[str], strategies: dict[str, list[str]], extra: list[str],
             workers: int) -> list[dict]:
    """One backtester pass per (strategy, day); rows carry the strategy's name."""
    binary = find_binary()
    jobs = [(name, day) for name in strategies for day in days]

    def one(job):
        name, day = job
        return [r | {"name": name} for r in run_day(binary, raw, day, strategies[name] + extra)]

    rows: list[dict] = []
    with ThreadPoolExecutor(workers) as pool:
        for part in pool.map(one, jobs):
            rows.extend(part)
            r = part[0]
            print(f"{r['day']} {r['name']:>22} maker fills {r['maker_fills']:>6} "
                  f"P&L {r['equity_at_last_mid']}", flush=True)
    return rows


def pnl(rows: list[dict], name: str, days: list[str], model: str = MAIN["model"],
        latency_us: int = MAIN["latency_us"], fee: float | None = None) -> np.ndarray:
    """Daily P&L (BTC, marked at the last mid) of one strategy, in day order."""
    out = []
    for d in days:
        match = [r for r in rows if r["name"] == name and r["day"] == d and r["model"] == model
                 and r["latency_us"] == latency_us
                 and (fee is None or r["maker_fee_bp"] == fee)]
        if len(match) != 1:
            raise ValueError(f"{len(match)} rows for {name} {d} {model} {latency_us}")
        out.append(match[0]["equity_at_last_mid"])
    return np.array(out, dtype=float)


def select(rows: list[dict], names: list[str]) -> tuple[str, dict]:
    """The name with the highest mean daily P&L on the training days; ties to the first
    listed (the grids are listed from the smallest gamma or beta)."""
    means = {n: float(pnl(rows, n, TRAIN_DAYS).mean()) for n in names}
    best = max(names, key=lambda n: (means[n], -names.index(n)))
    return best, means


def paired(x: np.ndarray, y: np.ndarray) -> dict:
    """One-sided paired t test of mean(x - y) > 0 over days, with a two-sided 95 % interval."""
    d = x - y
    n = len(d)
    mean = float(d.mean())
    se = float(d.std(ddof=1) / math.sqrt(n))
    t = mean / se if se > 0 else math.inf
    half = float(stats.t.ppf(0.975, n - 1)) * se
    return {"mean": mean, "ci": [mean - half, mean + half], "t": t,
            "p": float(stats.t.sf(t, n - 1)), "days_better": int((d > 0).sum()), "n": n}


def holm(ps: list[float], alpha: float = 0.05) -> list[bool]:
    order = np.argsort(ps)
    reject = [False] * len(ps)
    for rank, i in enumerate(order):
        if ps[i] > alpha / (len(ps) - rank):
            break
        reject[i] = True
    return reject


SUMMARY_KEYS = ("equity_at_last_mid", "spread_capture", "adverse_selection",
                "inventory_revaluation", "attributed_fees", "maker_fills", "maker_qty",
                "position_variance", "max_abs_position", "position")


def summary(rows: list[dict], name: str, days: list[str], model: str, latency_us: int,
            fee: float) -> dict:
    """Per-day values and their means for one strategy and setting."""
    sel = {r["day"]: r for r in rows if r["name"] == name and r["model"] == model
           and r["latency_us"] == latency_us and r["maker_fee_bp"] == fee}
    out = {k: [sel[d][k] for d in days] for k in SUMMARY_KEYS}
    out["mean"] = {k: float(np.mean(v)) for k, v in out.items()}
    out["curve"] = {h: {"price_markout_maker": float(np.mean(
        [sel[d]["curve"][h]["price_markout_maker"] for d in days]))}
        for h in sel[days[0]]["curve"]}
    return out


def analyse(raw: Path, workers: int) -> dict:
    inp = inputs()
    grid = configs(inp)
    main_extra = common(MAIN["model"], str(MAIN["latency_us"]), 0.0)
    train = run_grid(raw, TRAIN_DAYS, grid, main_extra, workers)
    s1, s1_means = select(train, [f"S1 gamma={g}" for g in GAMMAS])
    s2, s2_means = select(train, [f"S2 gamma={g}" for g in GAMMAS])
    g2 = float(s2.split("=")[1])
    h2, w2 = glft(g2, inp["sigma2"], inp["k"], inp["A"])
    skewed = {f"S3 beta={b}": quote_options(h2, w2, b) for b in BETAS}
    train += run_grid(raw, TRAIN_DAYS, skewed, main_extra, workers)
    s3, s3_means = select(train, list(skewed))
    chosen = {"S0": grid["S0"], "S1": grid[s1], "S2": grid[s2], "S3": skewed[s3]}
    labels = {"S0": "S0", "S1": s1, "S2": s2, "S3": s3}

    # Test days and the sensitivity: every cancel model and both latencies in one pass,
    # then two maker fees in the main setting; training days again for the attribution.
    full = common("back,proportional,front", "0,10000", 0.0)
    test = run_grid(raw, TEST_DAYS, chosen, full, workers)
    for fee in (0.5, -0.25):
        test += run_grid(raw, TEST_DAYS, chosen, common(MAIN["model"],
                                                         str(MAIN["latency_us"]), fee), workers)
    train_sel = run_grid(raw, TRAIN_DAYS, chosen, full, workers)

    main = {s: pnl(test, s, TEST_DAYS, fee=0.0) for s in chosen}
    hyp = {"S2 > S0": paired(main["S2"], main["S0"]),
           "S3 > S2": paired(main["S3"], main["S2"]),
           "S1 > S0": paired(main["S1"], main["S0"])}
    for h, r in zip(hyp, holm([v["p"] for v in hyp.values()])):
        hyp[h]["holm_reject"] = r

    def settings(rows, days):
        out = {}
        for s in chosen:
            for model in ("back", "proportional", "front"):
                for lat in (0, 10_000):
                    out[f"{s} {model} {lat}us fee 0"] = summary(rows, s, days, model, lat, 0.0)
            if rows is test:
                for fee in (0.5, -0.25):
                    out[f"{s} proportional 10000us fee {fee}"] = summary(
                        rows, s, days, "proportional", 10_000, fee)
        return out

    params = {s: dict(zip(chosen[s][1::2], chosen[s][2::2])) for s in chosen}
    return {
        "description": "Quoting strategies on the level-2 backtester (Deribit BTC-PERPETUAL); "
                       "parameters chosen on the training days; the test days are a second "
                       "look; not a claim that any strategy is profitable",
        "inputs": {k: v for k, v in inp.items() if k != "mean_mid_usd"},
        "main_setting": MAIN | {"maker_fee_bp": 0.0, "qty": QTY, "max_lots": MAX_LOTS},
        "grids": {"gamma": GAMMAS, "beta": BETAS, "horizon_s": HORIZON_S},
        "selection_training_mean_pnl": {"S1": s1_means, "S2": s2_means, "S3": s3_means},
        "selected": labels,
        "selected_options": params,
        "hypotheses_test_days": hyp,
        "test_days": TEST_DAYS,
        "train_days": TRAIN_DAYS,
        "test": settings(test, TEST_DAYS),
        "train": settings(train_sel, TRAIN_DAYS),
        "mean_mid_usd": inp["mean_mid_usd"],
        "units": {"equity_at_last_mid, spread_capture, adverse_selection, "
                  "inventory_revaluation, attributed_fees": "BTC per day",
                  "maker_qty, position, max_abs_position": "USD contracts",
                  "position_variance": "USD contracts squared, time-weighted",
                  "price_markout_maker": "USD per USD contract, quantity weighted"},
    }


SIM_SEEDS = list(range(7301, 7321))
SIM_STEPS = 100_000
SIM_SIGMA2 = 1.0  # the standard configuration's sigma^2 of the market maker, ticks^2/s


def find_sim() -> Path:
    env = os.environ.get("SENTINEL_SIM_BIN")
    if env:
        return Path(env)
    base = Path(__file__).resolve().parents[2] / "engine" / "target" / "release"
    for name in ("sentinel-sim.exe", "sentinel-sim"):
        if (base / name).exists():
            return base / name
    raise FileNotFoundError("sentinel-sim not built: cargo build --release -p sentinel-agents")


SIM_PNL = re.compile(r"market maker: pnl (-?[0-9.]+) ticks x lots, inventory (-?[0-9]+) lots, "
                     r"bid fills ([0-9]+), ask fills ([0-9]+)")
SIM_ATTR = re.compile(r"market maker: pnl attribution (-?[0-9.]+) = spread capture (-?[0-9.]+) "
                      r"- adverse selection (-?[0-9.]+) \+ revaluation (-?[0-9.]+)")


def parse_sim(text: str) -> dict:
    """The market maker's P&L, fills and attribution from `sentinel-sim run` output."""
    p, a = SIM_PNL.search(text), SIM_ATTR.search(text)
    if p is None or a is None:
        raise ValueError("no market maker summary in the simulator output")
    return {"pnl": float(p[1]), "inventory": int(p[2]), "fills": int(p[3]) + int(p[4]),
            "spread_capture": float(a[2]), "adverse_selection": float(a[3]),
            "inventory_revaluation": float(a[4])}


def simulation(workers: int) -> dict:
    """The simulator's A-S market maker without the spoofer and without the trust modifier,
    gamma scaled so that its skew per lot gamma sigma^2 H equals the backtest grid's."""
    inp = inputs()
    sim = find_sim()
    jobs = [(g, seed) for g in GAMMAS for seed in SIM_SEEDS]

    def one(job):
        g, seed = job
        g_sim = g * inp["sigma2"] / SIM_SIGMA2
        out = subprocess.run([str(sim), "run", "--seed", str(seed), "--steps", str(SIM_STEPS),
                              "--strength", "0", "--no-spoofer", "--gamma", repr(g_sim)],
                             check=True, capture_output=True, text=True).stdout
        return g, seed, g_sim, parse_sim(out)

    with ThreadPoolExecutor(workers) as pool:
        results = list(pool.map(one, jobs))
    by_gamma = {}
    for g in GAMMAS:
        rows = [r for gg, _, _, r in results if gg == g]
        g_sim = next(gs for gg, _, gs, _ in results if gg == g)
        by_gamma[str(g)] = {"gamma_simulator": g_sim,
                            "skew_per_lot_ticks": g_sim * SIM_SIGMA2 * HORIZON_S,
                            "per_seed": rows,
                            "mean": {k: float(np.mean([r[k] for r in rows]))
                                     for k in ("pnl", "fills", "spread_capture",
                                               "adverse_selection", "inventory_revaluation")}}
    return {"description": "Secondary, uncalibrated setting: the simulator's Avellaneda-Stoikov "
                           "market maker (standard configuration, spoofer removed, trust "
                           "modifier off), gamma scaled to the backtest grid's skew per lot; "
                           "simulation, descriptive only",
            "seeds": SIM_SEEDS, "steps": SIM_STEPS, "simulator_sigma2": SIM_SIGMA2,
            "units": "ticks x lots of the simulator, attribution at 5 s",
            "by_gamma": by_gamma}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path)
    ap.add_argument("--simulation", action="store_true")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=6)
    a = ap.parse_args(argv)
    if a.simulation:
        report = simulation(a.workers)
    elif a.raw is None:
        ap.error("--raw is required unless --simulation is given")
    else:
        report = analyse(a.raw, a.workers)
    a.out.parent.mkdir(parents=True, exist_ok=True)
    a.out.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
