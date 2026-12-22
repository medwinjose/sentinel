"""Execution schedules compared on the backtester: equal slots (TWAP), the usual volume
profile (VWAP), the front-loaded schedule of Almgren and Chriss, and equal slots that cross at
once when the displayed sizes lean against the order.

A parent order buys or sells a fixed quantity over 30 minutes in 30 slots. Inside a slot every
schedule works its quantity in the same way (post at the near touch, cross what is left five
seconds before the slot ends), so schedules are compared, not order types. The cost is the
shortfall against the mid at the start. Parameters come from the six training days; the six
test days have judged earlier analyses of this data, so the comparison on them is a second
look. The replayed market does not react to the orders: the impact they would leave behind is
reported beside the replay's cost from a separate model, never added to it.

    python -m sentinel_analysis.execution --raw data/raw/tardis/deribit \
        --processed data/processed/tardis/deribit --out docs/evidence/execution.json
"""

from __future__ import annotations

import argparse
import json
import math
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np
import pyarrow.parquet as pq

from sentinel_analysis.backtest import parse_line
from sentinel_analysis.data.l2_pipeline import l2_name, trades_name
from sentinel_analysis.data.replay_check import find_binary
from sentinel_analysis.market_making import EVIDENCE, TEST_DAYS, TRAIN_DAYS, holm

PIECE_US = 1_800_000_000
SLOTS = 30
SLOT_US = PIECE_US // SLOTS
SLOT_S = SLOT_US / 1e6
LEAD_US = 5_000_000
MARGIN_US = 1_000_000
UNIT = 10  # USD, one contract
SHARES = {"1%": 0.01, "10%": 0.10}
MAIN_SIZE = "10%"
KAPPA_T = [1.0, 3.0, 6.0]
THETAS = [0.3, 0.6, 0.9]
PROBE_MULTIPLES = [0.5, 1.0, 2.0, 4.0]
MAIN = ("proportional", 10_000)
SENSITIVITY = [("proportional", 0), ("proportional", 100_000), ("back", 10_000),
               ("front", 10_000)]
TAKER_FEE_BP = 0.5
BLOCK_PIECES = 4  # two hours
RESAMPLES = 10_000
SEED = 61
TICK_USD = 0.5


# -- schedules -----------------------------------------------------------------------------


def almgren_chriss(kappa_t: float, slots: int = SLOTS) -> np.ndarray:
    """Share still to do at the slot boundaries 0..slots: sinh(k(T - t)) / sinh(kT)."""
    t = np.arange(slots + 1) / slots
    if kappa_t == 0:
        return 1 - t
    return np.sinh(kappa_t * (1 - t)) / math.sinh(kappa_t)


def risk_aversion(kappa_t: float, sigma2: float, eta: float, slots: int = SLOTS,
                  slot_s: float = SLOT_S) -> float:
    """lambda for which `almgren_chriss(kappa_t)` is optimal without permanent impact:
    (2/tau^2)(cosh(kappa tau) - 1) = lambda sigma^2 / eta."""
    return 2 * (math.cosh(kappa_t / slots) - 1) / slot_s**2 * eta / sigma2


def model_cost(children: np.ndarray, eps: float, eta: float, sigma2: float,
               slot_s: float = SLOT_S) -> tuple[float, float]:
    """Expected cost and variance (price x quantity) of child quantities traded at the start of
    each slot, with cost eps + (eta/tau) n per unit and price variance sigma2 per second."""
    n = np.asarray(children, dtype=float)
    left = n.sum() - np.cumsum(n)
    return float(eps * n.sum() + eta / slot_s * (n**2).sum()), \
        float(sigma2 * slot_s * (left**2).sum())


def to_contracts(left: np.ndarray, qty: int) -> list[int]:
    """Whole contracts per slot from the shares left at the slot boundaries (rounded on the
    cumulative quantity, so the slots sum to `qty`)."""
    if qty % UNIT:
        raise ValueError(f"quantity {qty} is not a multiple of {UNIT}")
    lots = qty // UNIT
    done = [round(lots * (1 - float(x))) for x in left]
    done[0], done[-1] = 0, lots
    return [UNIT * (b - a) for a, b in zip(done, done[1:])]


def volume_left(profile: np.ndarray, minute: int) -> np.ndarray:
    """Shares left at the slot boundaries when trading in proportion to `profile`, the usual
    volume of each minute of the day, from `minute` on."""
    v = profile[minute:minute + SLOTS]
    return 1 - np.concatenate([[0.0], np.cumsum(v) / v.sum()])


# -- inputs from the training days -----------------------------------------------------------


def day_start_us(day: str) -> int:
    return int(np.datetime64(day, "us").astype(np.int64))


def pieces(processed: Path, day: str) -> list[int]:
    """Half hours of the day that lie inside one data segment, with a margin after the end."""
    t = pq.read_table(processed / f"book_top_{day}.parquet", columns=["local_ts_us", "segment"])
    ts, seg = t["local_ts_us"].to_numpy(), t["segment"].to_numpy()
    spans = [(ts[seg == s].min(), ts[seg == s].max()) for s in np.unique(seg)]
    d0 = day_start_us(day)
    return [i for i in range(48)
            if any(a <= d0 + i * PIECE_US and d0 + (i + 1) * PIECE_US + MARGIN_US <= z
                   for a, z in spans)]


def minute_volume(processed: Path, day: str) -> np.ndarray:
    """Traded volume (USD) of each minute of the day, by receive time."""
    t = pq.read_table(processed / f"trade_events_{day}.parquet", columns=["local_ts_us", "size"])
    m = (t["local_ts_us"].to_numpy() - day_start_us(day)) // 60_000_000
    ok = (m >= 0) & (m < 1440)
    return np.bincount(m[ok], weights=t["size"].to_numpy()[ok], minlength=1440)


def smooth(v: np.ndarray, width: int = 15) -> np.ndarray:
    """Centred moving average around the clock."""
    half = width // 2
    padded = np.concatenate([v[-half:], v, v[:half]])
    return np.convolve(padded, np.ones(width) / width, mode="valid")


def fit_cost(qty: np.ndarray, cost: np.ndarray) -> tuple[float, float]:
    """(eps, slope): least-squares line through the mean crossing cost per size."""
    slope, eps = np.polyfit(np.asarray(qty, float), np.asarray(cost, float), 1)
    return float(eps), float(slope)


def data_args(raw: Path, day: str) -> list[str]:
    return ["--l2", str(raw / l2_name(day)), "--trades", str(raw / trades_name(day))]


def call(command: list[str]) -> list[dict]:
    out = subprocess.run(command, check=True, capture_output=True, text=True).stdout
    return [parse_line(line) for line in out.splitlines() if line.strip()]


def inputs(raw: Path, processed: Path, workers: int) -> dict:
    volume = {d: minute_volume(processed, d) for d in TRAIN_DAYS}
    per_piece = [volume[d][30 * i:30 * i + 30].sum() for d in TRAIN_DAYS
                 for i in pieces(processed, d)]
    median = float(np.median(per_piece))
    sizes = {k: UNIT * round(s * median / UNIT) for k, s in SHARES.items()}
    slot = sizes[MAIN_SIZE] / SLOTS
    probe = [UNIT * round(m * slot / UNIT) for m in PROBE_MULTIPLES]
    binary = find_binary()
    with ThreadPoolExecutor(workers) as pool:
        days = list(pool.map(lambda d: call([str(binary), "probe", *data_args(raw, d),
                                             "--sizes", ",".join(map(str, probe))]), TRAIN_DAYS))
    samples = [sum(d[k]["samples"] for d in days) for k in range(len(probe))]
    mean = [sum(d[k]["cost_usd"] for d in days) / samples[k] for k in range(len(probe))]
    eps, slope = fit_cost(np.array(probe), np.array(mean))
    vol = json.loads((EVIDENCE / "volatility.json").read_text(encoding="utf-8"))
    sigma2 = float(np.mean([vol["by_day"][d]["rk"]["value"] for d in TRAIN_DAYS])) * TICK_USD**2
    return {"median_piece_volume_usd": median, "sizes_usd": sizes,
            "probe": {"qty": probe, "mean_cost_usd": mean, "samples": samples,
                      "short": [sum(d[k]["short"] for d in days) for k in range(len(probe))]},
            "eps_usd": eps, "eta_usd_s_per_usd": slope * SLOT_S, "sigma2_usd2_per_s": sigma2,
            "profile": smooth(np.mean([volume[d] for d in TRAIN_DAYS], axis=0))}


# -- runs ----------------------------------------------------------------------------------


def plan_lines(day: str, which: list[int], schedules: list[tuple[str, str]], sizes: dict,
               profile: np.ndarray) -> list[str]:
    """Plan of one day: every (schedule, child rule), size and side over the given pieces."""
    out = []
    for name, child in schedules:
        for size, qty in sizes.items():
            for side in ("buy", "sell"):
                for i in which:
                    if name == "VWAP":
                        left = volume_left(profile, 30 * i)
                    else:
                        left = almgren_chriss(float(name[3:]) if name.startswith("AC ") else 0.0)
                    slots = ",".join(map(str, to_contracts(left, qty)))
                    label = f"{name}|{child}|{size}|{side}".replace(" ", "_")
                    out.append(f"{label} {side} {child} {day_start_us(day) + i * PIECE_US} "
                               f"{SLOT_US} {slots}")
    return out


def parse_fills(text: str) -> list[tuple[int, int, bool]]:
    """(market orders since the start, quantity, posted) per fill."""
    out = []
    for item in filter(None, text.split(";")):
        lag, qty, kind = item.split(":")
        out.append((int(lag), int(qty), kind == "m"))
    return out


def run_day(raw: Path, day: str, lines: list[str], model: str, latency: int) -> list[dict]:
    """Outcomes of one day's plan, costs in basis points of the arrival mid."""
    with tempfile.TemporaryDirectory() as tmp:
        plan = Path(tmp) / "plan.txt"
        plan.write_text("\n".join(lines) + "\n", encoding="utf-8")
        cmd = [str(find_binary()), "execute", *data_args(raw, day), "--plan", str(plan),
               "--models", model, "--latencies-us", str(latency), "--lead-us", str(LEAD_US)]
        text = subprocess.run(cmd, check=True, capture_output=True, text=True).stdout
    rows = []
    for line in text.splitlines():
        r = dict(item.split("=", 1) for item in line.split())
        schedule, child, size, side = r["label"].split("|")
        scale = 1e4 / (int(r["qty"]) * int(r["arrival"]))
        parts = {k: int(r[k]) for k in ("timing", "maker_spread", "taker_spread", "open_spread")}
        if sum(parts.values()) != int(r["shortfall"]):
            raise ValueError(f"cost parts do not add up: {line[:200]}")
        rows.append({
            "day": day, "piece": (int(r["start"]) - day_start_us(day)) // PIECE_US,
            "schedule": schedule.replace("_", " "), "child": child, "size": size, "side": side,
            "model": model, "latency_us": latency, "qty": int(r["qty"]),
            "arrival_usd": int(r["arrival"]) / 4,
            "shortfall": int(r["shortfall"]) * scale,
            **{k: v * scale for k, v in parts.items()},
            "taker_share": int(r["taker_qty"]) / int(r["qty"]),
            "open_share": int(r["open"]) / int(r["qty"]),
            "fills": parse_fills(r["fills"]),
        })
    return rows


def run(raw: Path, days: list[str], which: dict, schedules: list[tuple[str, str]], sizes: dict,
        profile: np.ndarray, settings: list[tuple[str, int]], workers: int) -> list[dict]:
    jobs = [(d, m, lat) for m, lat in settings for d in days]

    def one(job):
        d, m, lat = job
        rows = run_day(raw, d, plan_lines(d, which[d], schedules, sizes, profile), m, lat)
        print(f"{d} {m} {lat} us: {len(rows)} orders", flush=True)
        return rows

    with ThreadPoolExecutor(workers) as pool:
        return [r for part in pool.map(one, jobs) for r in part]


# -- statistics ------------------------------------------------------------------------------


def table(rows: list[dict], schedule: str, child: str, size: str = MAIN_SIZE,
          setting: tuple[str, int] = MAIN, field: str = "shortfall") -> dict:
    """{(day, piece): (buy, sell)} of one field."""
    out: dict = {}
    for r in rows:
        if (r["schedule"], r["child"], r["size"]) == (schedule, child, size) \
                and (r["model"], r["latency_us"]) == setting:
            out.setdefault((r["day"], r["piece"]), {})[r["side"]] = r[field]
    return {k: (v["buy"], v["sell"]) for k, v in sorted(out.items())}


def blocks(keys: list[tuple[str, int]]) -> np.ndarray:
    """Two-hour block index of each piece."""
    ids: dict = {}
    return np.array([ids.setdefault((d, i // BLOCK_PIECES), len(ids)) for d, i in keys])


def draws(n_blocks: int, resamples: int = RESAMPLES, seed: int = SEED) -> np.ndarray:
    """Bootstrap weights (resamples x blocks): how often each block is drawn."""
    rng = np.random.default_rng(seed)
    return rng.multinomial(n_blocks, np.full(n_blocks, 1 / n_blocks), size=resamples)


def block_sums(x: np.ndarray, block: np.ndarray) -> np.ndarray:
    return np.bincount(block, weights=x)


def mean_and_sd(a: np.ndarray, block: np.ndarray, w: np.ndarray) -> tuple:
    """Mean and standard deviation over single orders (rows: pieces, columns: sides), and their
    bootstrap samples."""
    m = [block_sums(np.full(len(a), 2.0), block), block_sums(a.sum(1), block),
         block_sums((a**2).sum(1), block)]

    def stat(v):
        n, s, q = (v @ x for x in m)
        return s / n, np.sqrt(np.maximum(q / n - (s / n) ** 2, 0.0))

    return *stat(np.ones(len(m[0]))), *stat(w)


def interval(samples: np.ndarray) -> list[float]:
    return [float(x) for x in np.percentile(samples, [2.5, 97.5])]


def p_two_sided(samples: np.ndarray) -> float:
    n = len(samples)
    below, above = (samples <= 0).sum(), (samples >= 0).sum()
    return float(min(1.0, 2 * (min(below, above) + 1) / (n + 1)))


def compare(x: dict, y: dict, statistic: str) -> dict:
    """x minus y on the same pieces: difference in mean cost or in standard deviation."""
    if x.keys() != y.keys():
        raise ValueError("the two schedules ran on different pieces")
    keys = list(x)
    a, b = np.array(list(x.values())), np.array(list(y.values()))
    block = blocks(keys)
    w = draws(block.max() + 1)
    pa, pb = mean_and_sd(a, block, w), mean_and_sd(b, block, w)
    k = {"mean": 0, "sd": 1}[statistic]
    samples = pa[k + 2] - pb[k + 2]
    days = np.array([d for d, _ in keys])
    by_day = []
    for d in sorted(set(days)):
        s = days == d
        f = (lambda v: v.mean()) if statistic == "mean" else (lambda v: v.std())
        by_day.append(float(f(a[s]) - f(b[s])))
    return {"statistic": statistic, "difference_bp": float(pa[k] - pb[k]),
            "interval_bp": interval(samples), "p": p_two_sided(samples),
            "by_day_bp": by_day, "days_below_zero": int(sum(v < 0 for v in by_day))}


def kernel(path: Path = EVIDENCE / "impact.json"):
    """Mid move (USD) that an aggressive order leaves after `lag` further ones, from the fitted
    propagator; log-linear between its lags and a power law beyond them."""
    fit = json.loads(path.read_text(encoding="utf-8"))
    lags = np.array(fit["train"]["lags"], float)
    g = np.array(fit["propagator"]["G_ticks"], float) * TICK_USD
    beta = fit["propagator"]["beta"]

    def value(lag):
        lag = np.asarray(lag, float)
        near = np.interp(np.log(lag), np.log(lags), g)
        return np.where(lag > lags[-1], g[-1] * (lag / lags[-1]) ** -beta, near)

    return value


def modelled_impact(fills: list[tuple[int, int, bool]], g) -> float:
    """Extra average price (USD) that the order's crossing children cost its later fills. Fills
    with the same count of market orders belong to one child."""
    crossings = sorted({lag for lag, _, posted in fills if not posted})
    total = sum(q for _, q, _ in fills)
    cost = 0.0
    for lag, qty, _ in fills:
        before = [lag - c for c in crossings if c < lag]
        if before:
            cost += qty * float(g(before).sum())
    return cost / total if total else 0.0


def describe(rows: list[dict], schedule: str, child: str, size: str, setting: tuple[str, int],
             g=None) -> dict:
    a = table(rows, schedule, child, size, setting)
    x = np.array(list(a.values()))
    block = blocks(list(a))
    m, s, ms, ss = mean_and_sd(x, block, draws(block.max() + 1))
    out = {"schedule": schedule, "child": child, "size": size, "model": setting[0],
           "latency_us": setting[1], "pieces": len(x), "mean_bp": float(m),
           "mean_interval_bp": interval(ms), "sd_bp": float(s), "sd_interval_bp": interval(ss)}
    for f in ("timing", "maker_spread", "taker_spread", "open_spread", "taker_share",
              "open_share"):
        v = np.array(list(table(rows, schedule, child, size, setting, f).values())).mean()
        out[f if f.endswith("share") else f + "_bp"] = float(v)
    out["mean_with_taker_fee_bp"] = out["mean_bp"] + TAKER_FEE_BP * out["taker_share"]
    if g is not None:
        extra = [modelled_impact(r["fills"], g) / r["arrival_usd"] * 1e4 for r in rows
                 if (r["schedule"], r["child"], r["size"]) == (schedule, child, size)
                 and (r["model"], r["latency_us"]) == setting]
        out["modelled_impact_bp"] = float(np.mean(extra))
    return out


HYPOTHESES = [("H1", "AC 3", "post", "sd"), ("H2", "AC 3", "post", "mean"),
              ("H3", "lean", None, "mean"), ("H4", "VWAP", "post", "mean")]


def analyse(raw: Path, processed: Path, workers: int) -> dict:
    inp = inputs(raw, processed, workers)
    profile = inp.pop("profile")
    sizes = inp["sizes_usd"]
    days = TRAIN_DAYS + TEST_DAYS
    which = {d: pieces(processed, d) for d in days}
    basic = [("TWAP", "post"), ("VWAP", "post")] + [(f"AC {k:g}", "post") for k in KAPPA_T]
    leans = [("TWAP", f"lean:{t}") for t in THETAS]
    g = kernel()

    rows = run(raw, days, which, basic + leans, sizes, profile, [MAIN], workers)
    split = {"train": [r for r in rows if r["day"] in TRAIN_DAYS],
             "test": [r for r in rows if r["day"] in TEST_DAYS]}
    cost = {c: describe(split["train"], "TWAP", c, MAIN_SIZE, MAIN)["mean_bp"] for _, c in leans}
    lean = min(cost, key=cost.get)

    test = split["test"]
    base = table(test, "TWAP", "post")
    tests = {}
    for name, schedule, child, stat in HYPOTHESES:
        key = ("TWAP", lean) if schedule == "lean" else (schedule, child)
        tests[name] = {"schedule": " ".join(key), "against": "TWAP post"} \
            | compare(table(test, *key), base, stat)
    for name, ok in zip(tests, holm([t["p"] for t in tests.values()])):
        tests[name]["holm_reject"] = bool(ok)

    chosen = [("TWAP", "post"), ("VWAP", "post"), ("AC 3", "post"), ("TWAP", lean)]
    main_size = {MAIN_SIZE: sizes[MAIN_SIZE]}
    extra = run(raw, TEST_DAYS, which, chosen, main_size, profile, SENSITIVITY, workers)
    crossing = [("TWAP", "cross"), ("VWAP", "cross"), ("AC 3", "cross")]
    extra += run(raw, TEST_DAYS, which, crossing, main_size, profile, [MAIN], workers)
    sensitivity = [describe(extra, s, c, MAIN_SIZE, m, g) for m in SENSITIVITY for s, c in chosen]
    sensitivity += [describe(extra, s, c, MAIN_SIZE, MAIN, g) for s, c in crossing]

    mean_mid = float(np.mean([r["arrival_usd"] for r in test]))
    model = []
    for name, k in [("TWAP", 0.0)] + [(f"AC {k:g}", k) for k in KAPPA_T]:
        n = np.array(to_contracts(almgren_chriss(k), sizes[MAIN_SIZE]))
        e, v = model_cost(n, inp["eps_usd"], inp["eta_usd_s_per_usd"], inp["sigma2_usd2_per_s"])
        unit = 1e4 / (n.sum() * mean_mid)
        model.append({"schedule": name, "mean_bp": e * unit, "sd_bp": math.sqrt(v) * unit,
                      "risk_aversion_per_usd": risk_aversion(
                          k, inp["sigma2_usd2_per_s"], inp["eta_usd_s_per_usd"])})
    return {
        "data": "Deribit BTC-PERPETUAL, 12 first-of-month days",
        "setting": {"slots": SLOTS, "slot_s": SLOT_S, "lead_s": LEAD_US / 1e6,
                    "model": MAIN[0], "latency_us": MAIN[1], "block_pieces": BLOCK_PIECES,
                    "resamples": RESAMPLES, "seed": SEED, "hypothetical_taker_fee_bp":
                        TAKER_FEE_BP},
        "train_days": TRAIN_DAYS, "test_days": TEST_DAYS,
        "pieces": {d: len(which[d]) for d in days},
        "inputs": inp, "cost_model": {"mean_mid_usd": mean_mid, "schedules": model},
        "lean_selection": {"train_mean_bp": cost, "chosen": lean},
        "tests": tests,
        "schedules": [{"days": part} | describe(r, s, c, size, MAIN, g)
                      for part, r in split.items() for size in sizes
                      for s, c in basic + leans],
        "sensitivity": sensitivity,
    }


def rounded(x, digits: int = 6):
    if isinstance(x, dict):
        return {k: rounded(v, digits) for k, v in x.items()}
    if isinstance(x, list):
        return [rounded(v, digits) for v in x]
    return float(f"{x:.{digits}g}") if isinstance(x, float) else x


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--raw", type=Path, required=True)
    ap.add_argument("--processed", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=6)
    args = ap.parse_args(argv)
    result = rounded(analyse(args.raw, args.processed, args.workers))
    args.out.write_text(json.dumps(result, indent=1) + "\n", encoding="utf-8", newline="\n")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
