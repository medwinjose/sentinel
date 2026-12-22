"""What delay costs a market maker: the replicated exchange's measured answer delays, their
effect in the simulation, and quoting against latency on the replayed market.

Three parts. The delays come from `consensus_bench latency --quantiles`; `latency_study` runs the
simulation with an exchange that holds its answers and market data for such delays, and with the
market maker or the informed trader farther away; this module runs the quoting study's rules on
the backtester at a grid of latencies and computes every statistic.

    python -m sentinel_analysis.latency replay --raw data/raw/tardis/deribit --out replay.json
    python -m sentinel_analysis.latency report --delays DIR --study study.csv \
        --replay replay.json --out docs/evidence/exchange-latency.json

The simulation is not calibrated and the replayed market does not react to the quotes.
"""

from __future__ import annotations

import argparse
import csv
import json
import re
from pathlib import Path

import numpy as np

from sentinel_analysis.execution import rounded
from sentinel_analysis.market_making import (
    EVIDENCE, HORIZONS_US, QTY, TEST_DAYS, TRAIN_DAYS, glft, holm, inputs, quote_options,
    run_grid,
)

LATENCIES_US = [0, 1_000, 2_000, 5_000, 10_000, 20_000, 50_000, 100_000]
GAMMA = 0.1  # the quoting study's choice for this rule on the training days
DAYS = TRAIN_DAYS + TEST_DAYS
FLIPS = 100_000
RESAMPLES = 10_000
SEED = 73
RUN_NAME = re.compile(r"(?P<config>\w+)-(?P<rate>\d+)-(?P<pass>\d+)\.q")
SERIES_NAME = re.compile(r"(?P<config>\w+)-(?P<pass>\d+)\.ser")
STALL_MS = 20.0


# -- delays ----------------------------------------------------------------------------------


def read_delays(folder: Path) -> dict[str, np.ndarray]:
    """Delays (ms) per configuration and rate, the passes pooled."""
    parts: dict[str, list[np.ndarray]] = {}
    for path in sorted(folder.glob("*.q")):
        m = RUN_NAME.fullmatch(path.name)
        if not m:
            raise ValueError(f"unexpected file {path.name}")
        parts.setdefault(f"{m['config']}@{m['rate']}", []).append(np.loadtxt(path, ndmin=1) / 1e3)
    return {k: np.sort(np.concatenate(v)) for k, v in parts.items()}


def read_series(folder: Path) -> dict[str, np.ndarray]:
    """Delays (ms) of each configuration in the order of time, the passes end to end."""
    parts: dict[str, list[np.ndarray]] = {}
    for path in sorted(folder.glob("*.ser")):
        m = SERIES_NAME.fullmatch(path.name)
        if not m:
            raise ValueError(f"unexpected file {path.name}")
        parts.setdefault(m["config"], []).append(np.loadtxt(path, ndmin=1) / 1e3)
    return {k: np.concatenate(v) for k, v in parts.items()}


def stalls(series: np.ndarray) -> tuple[int, int]:
    """Requests delayed by more than `STALL_MS`, and the unbroken stretches they form."""
    slow = series > STALL_MS
    starts = slow & ~np.concatenate([[False], slow[:-1]])
    return int(slow.sum()), int(starts.sum())


def describe_series(series: dict[str, np.ndarray]) -> dict:
    out = {}
    for name, v in series.items():
        slow, stretches = stalls(v)
        out[name] = describe_delays({name: v})[name] | {
            "requests": len(v), "slower_than_20_ms": slow, "stretches": stretches}
    return out


def describe_delays(delays: dict[str, np.ndarray]) -> dict:
    return {k: {"median_ms": float(np.quantile(v, 0.5)), "p90_ms": float(np.quantile(v, 0.9)),
                "p99_ms": float(np.quantile(v, 0.99)), "mean_ms": float(v.mean())}
            for k, v in delays.items()}


# -- paired statistics -----------------------------------------------------------------------


def sign_flip(d: np.ndarray, seed: int = SEED) -> float:
    """Two-sided p-value of mean(d) = 0 under random signs: every pattern for up to 16 pairs,
    otherwise a sample of them."""
    n = len(d)
    if n <= 16:
        signs = 1 - 2 * ((np.arange(2**n)[:, None] >> np.arange(n)) & 1)
        extra = 0
    else:
        signs = np.random.default_rng(seed).choice([-1, 1], size=(FLIPS, n))
        extra = 1
    means = np.abs(signs @ d) / n
    return float(((means >= abs(d.mean()) * (1 - 1e-12)).sum() + extra) / (len(signs) + extra))


def paired(x: np.ndarray, y: np.ndarray, seed: int = SEED) -> dict:
    """x minus y: mean, bootstrap interval over the pairs and sign-flip p-value."""
    d = np.asarray(x, float) - np.asarray(y, float)
    idx = np.random.default_rng(seed).integers(0, len(d), size=(RESAMPLES, len(d)))
    return {"baseline": float(np.mean(y)), "difference": float(d.mean()),
            "interval": [float(v) for v in np.percentile(d[idx].mean(1), [2.5, 97.5])],
            "p": sign_flip(d), "pairs": len(d), "pairs_above_zero": int((d > 0).sum())}


# -- simulation ------------------------------------------------------------------------------


def read_study(path: Path) -> dict[str, dict[str, np.ndarray]]:
    """{arm: {column: values in seed order}}; every arm must have the same seeds."""
    with path.open(encoding="utf-8", newline="") as f:
        rows = list(csv.DictReader(f))
    out: dict = {}
    for arm in dict.fromkeys(r["arm"] for r in rows):
        mine = sorted((r for r in rows if r["arm"] == arm), key=lambda r: int(r["seed"]))
        out[arm] = {k: np.array([float(r[k]) for r in mine]) for k in rows[0] if k != "arm"}
    first = next(iter(out.values()))["seed"]
    if any(not np.array_equal(v["seed"], first) for v in out.values()):
        raise ValueError("the arms ran on different seeds")
    return out


def per_lot(arm: dict, who: str, field: str) -> np.ndarray:
    lots = arm[f"{who}_matured_lots"]
    return np.divide(arm[f"{who}_{field}"], lots, out=np.zeros_like(lots), where=lots > 0)


def loss_to(arm: dict, who: str) -> np.ndarray:
    """What the market maker lost to `who` by the horizon, ticks x lots per run."""
    return arm[f"{who}_adverse_selection"] - arm[f"{who}_effective_spread"]


def describe_arm(arm: dict) -> dict:
    out = {"pnl": float(arm["pnl"].mean()),
           "cancels_too_late": float(arm["cancels_not_found"].mean())}
    for who in ("all", "noise", "informed", "spoofer"):
        lots = arm[f"{who}_matured_lots"].sum()
        out[who] = {"fills": float(arm[f"{who}_fills"].mean()),
                    "lots": float(arm[f"{who}_matured_lots"].mean()),
                    "effective_spread_per_lot": float(arm[f"{who}_effective_spread"].sum() / lots),
                    "adverse_selection_per_lot": float(
                        arm[f"{who}_adverse_selection"].sum() / lots),
                    "loss": float(loss_to(arm, who).mean())}
    return out


# -- replay ----------------------------------------------------------------------------------


def replay(raw: Path, workers: int) -> dict:
    inp = inputs()
    h, w = glft(GAMMA, inp["sigma2"], inp["k"], inp["A"])
    rules = {"S0": ["--strategy", "join-touch", "--max-position", str(10 * QTY)],
             "S2": quote_options(h, w, 0.0)}
    extra = ["--models", "proportional", "--latencies-us", ",".join(map(str, LATENCIES_US)),
             "--qty", str(QTY), "--maker-fee-bp", "0.0", "--taker-fee-bp", "0.0", "--contract",
             "inverse", "--horizons-us", HORIZONS_US, "--attribution-horizon-us", "1000000"]
    rows = run_grid(raw, DAYS, rules, extra, workers)
    keep = ("maker_fills", "maker_qty", "taker_fills", "taker_qty", "spread_capture",
            "adverse_selection", "equity_at_last_mid")
    mid = inp["mean_mid_usd"]
    return {"days": DAYS, "latencies_us": LATENCIES_US,
            "rows": [{"name": r["name"], "day": r["day"], "latency_us": r["latency_us"],
                      "mean_mid_usd": mid[r["day"]]} | {k: r[k] for k in keep} for r in rows]}


def replay_table(data: dict) -> dict:
    """{(rule, latency us): {field: values in day order}}; bp of the BTC value traded."""
    out = {}
    for name in ("S0", "S2"):
        for lat in data["latencies_us"]:
            sel = {r["day"]: r for r in data["rows"]
                   if r["name"] == name and r["latency_us"] == lat}
            rows = [sel[d] for d in data["days"]]
            qty = np.array([r["maker_qty"] + r["taker_qty"] for r in rows], float)
            btc = qty / np.array([r["mean_mid_usd"] for r in rows])
            col = {k: np.array([r[k] for r in rows], float)
                   for k in ("spread_capture", "adverse_selection", "equity_at_last_mid")}
            out[name, lat] = {"qty": qty, "pnl_btc": col["equity_at_last_mid"],
                              **{f"{k}_bp": 1e4 * v / btc for k, v in col.items()
                                 if k != "equity_at_last_mid"}}
    return out


# -- report ----------------------------------------------------------------------------------


def report(delays: dict, study: dict, replayed: dict, series: dict | None = None) -> dict:
    base, held = study["exchange:none"], study["exchange:n3always"]
    near, far = study["mm:1"], study["mm:20"]
    table = replay_table(replayed)
    fast, slow = table["S2", 0], table["S2", 10_000]

    def adverse(arm):
        return per_lot(arm, "informed", "adverse_selection")

    tests = {
        "adverse selection per lot against the informed trader, 3-node delay against none":
            paired(adverse(held), adverse(base)),
        "adverse selection per lot against the informed trader, market maker 20 ms against 1 ms":
            paired(adverse(far), adverse(near)),
        "replay: adverse selection per unit traded (bp), 10 ms against 0":
            paired(slow["adverse_selection_bp"], fast["adverse_selection_bp"]),
        "replay: quantity traded per day (USD), 10 ms against 0":
            paired(slow["qty"], fast["qty"]),
        "loss to the informed trader, 3-node delay against none":
            paired(loss_to(held, "informed"), loss_to(base, "informed")),
        "loss to the informed trader, market maker 20 ms against 1 ms":
            paired(loss_to(far, "informed"), loss_to(near, "informed")),
    }
    for name, ok in zip(tests, holm([t["p"] for t in tests.values()])):
        tests[name]["holm_reject"] = bool(ok)
    against = {arm: {"pnl": paired(v["pnl"], base["pnl"]),
                     "loss_to_informed": paired(loss_to(v, "informed"),
                                                loss_to(base, "informed")),
                     "loss_to_all": paired(loss_to(v, "all"), loss_to(base, "all"))}
               for arm, v in study.items() if arm not in ("exchange:none", "mm:1")}
    return {
        "delays": describe_delays(delays),
        "delay_series": describe_series(series or {}),
        "simulation": {"seeds": [int(base["seed"][0]), int(base["seed"][-1])],
                       "units": "loss, pnl: ticks x lots per run; per lot: ticks",
                       "arms": {k: describe_arm(v) for k, v in study.items()},
                       "against_no_delay": against},
        "replay": {"days": replayed["days"], "rows": [
            {"rule": name, "latency_ms": lat / 1e3, "qty_usd_per_day": float(v["qty"].mean()),
             "pnl_btc_per_day": float(v["pnl_btc"].mean()),
             "days_with_loss": int((v["pnl_btc"] < 0).sum()),
             "spread_capture_bp": float(v["spread_capture_bp"].mean()),
             "adverse_selection_bp": float(v["adverse_selection_bp"].mean())}
            for (name, lat), v in table.items()]},
        "tests": tests,
    }


def write(path: Path, data: dict) -> None:
    path.write_text(json.dumps(rounded(data), indent=1) + "\n", encoding="utf-8", newline="\n")
    print(f"wrote {path}")


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    r = sub.add_parser("replay")
    r.add_argument("--raw", type=Path, required=True)
    r.add_argument("--out", type=Path, required=True)
    r.add_argument("--workers", type=int, default=6)
    p = sub.add_parser("report")
    p.add_argument("--delays", type=Path, required=True)
    p.add_argument("--study", type=Path, required=True)
    p.add_argument("--replay", type=Path, required=True)
    p.add_argument("--out", type=Path, default=EVIDENCE / "exchange-latency.json")
    args = ap.parse_args(argv)
    if args.command == "replay":
        write(args.out, replay(args.raw, args.workers))
    else:
        write(args.out, report(read_delays(args.delays), read_study(args.study),
                               json.loads(args.replay.read_text(encoding="utf-8")),
                               read_series(args.delays)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
