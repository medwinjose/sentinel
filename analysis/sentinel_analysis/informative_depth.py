"""How well displayed depth foretells the price, in the simulation and in exchange data.

The order imbalance I = (bid - ask) / (bid + ask) at every whole second, against the direction of
the next change of the mid if it comes within 60 s: the area under the ROC curve (AUC) of I for
"up". Beside it the slope of the mid's change over the next 5 s on I, in ticks. No spoofer.

`match` finds how many resting orders per second must come from people who observe the value for
the imbalance at the best prices to be as informative as in the data, and checks it on other seeds.
`gate` then asks, still without a spoofer, whether the market maker is better off reading depth in
full than ignoring it. Both rules were fixed before the first run.

    python -m sentinel_analysis.informative_depth match --processed DIR --out RESULT.json
    python -m sentinel_analysis.informative_depth gate --out RESULT.json

Needs the engine's `depth-trust` binary (`cargo build --release -p sentinel-agents`).
"""

from __future__ import annotations

import argparse
import json
import subprocess
import tempfile
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np
import pandas as pd

from sentinel_analysis.confirmatory import mean_of, resampled, write
from sentinel_analysis.depth_trust import find_binary
from sentinel_analysis.empirical.agent_calibration import depth_paths, read_series
from sentinel_analysis.empirical.microstructure import weighted_auc

MEASURES = ("touch", "touch_others", "near_others")
NEXT_MOVE_SECONDS = 60
AHEAD_SECONDS = 5
DRAWS = 400
# AUC of the imbalance at the best prices on the test days, with its 95 % interval
# (docs/evidence/microstructure.json).
ANCHOR, ANCHOR_INTERVAL = 0.673, (0.665, 0.681)
GRID = tuple(range(11))  # informed resting orders per second
FIT_SEEDS, CHECK_SEEDS, GATE_SEEDS = 31_000, 31_500, 32_000
SEEDS = 500
RATE = 3.59  # what `match` gave; fixed before any spoofer or defence was run in this market
GATE_MARGIN = 0.10  # of the adverse selection of the market maker that ignores depth
TEST_DAYS = [f"2026-{m:02d}-01" for m in range(6, 12)]


def quality(x: np.ndarray, move: np.ndarray, change: np.ndarray, group: np.ndarray,
            draws: int = DRAWS) -> dict:
    """AUC and slope of one imbalance, with 95 % intervals that resample whole groups (seeds, or
    half hours). `move` is +1, -1 or 0 for none in time; `change` may be missing."""
    seen = np.isfinite(x)
    x, move, change, group = x[seen], move[seen], change[seen], group[seen]
    _, g = np.unique(group, return_inverse=True)
    n = int(g.max()) + 1
    moved, known = move != 0, np.isfinite(change)
    xm, up, gm = x[moved], (move[moved] > 0).astype(float), g[moved]
    xc, c, gc = x[known], change[known], g[known]
    sums = np.stack([np.bincount(gc, v, n) for v in (np.ones(len(xc)), xc, xc * xc, c, xc * c)])

    def slope(s: np.ndarray) -> float:
        return float((s[0] * s[4] - s[1] * s[3]) / (s[0] * s[2] - s[1] ** 2))

    rng = np.random.default_rng(79)
    weights = rng.multinomial(n, np.full(n, 1 / n), draws).astype(float)
    auc = [weighted_auc(xm, up, w[gm]) for w in weights]
    slopes = [slope(sums @ w) for w in weights]
    return {
        "auc": weighted_auc(xm, up), "auc_interval": np.quantile(auc, [0.025, 0.975]).tolist(),
        "slope": slope(sums.sum(axis=1)),
        "slope_interval": np.quantile(slopes, [0.025, 0.975]).tolist(),
        "samples": int(moved.sum()), "dropped": float(1 - moved.mean()), "groups": n,
    }


# --- simulation ---------------------------------------------------------------------------

def signal(options: list[str], first_seed: int, seeds: int, arm: str = "unweighted",
           binary: Path | None = None) -> pd.DataFrame:
    """The recorded seconds of every run without a spoofer, and the change of the mid ahead."""
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "signal.csv"
        subprocess.run([str(binary or find_binary()), "--out", str(Path(tmp) / "runs.csv"),
                        "--signal", str(out), "--no-spoofer", "--arms", arm,
                        "--first-seed", str(first_seed), "--seeds", str(seeds), *options],
                       check=True)
        s = pd.read_csv(out)
    # One row per second and run, so the row ahead is the second ahead.
    s["change"] = s.groupby("seed")["mid"].shift(-AHEAD_SECONDS) - s["mid"]
    return s


def measure(s: pd.DataFrame, names: tuple[str, ...] = MEASURES, draws: int = DRAWS) -> dict:
    return {m: quality(s[m].to_numpy(), s["next_move"].to_numpy(), s["change"].to_numpy(),
                       s["seed"].to_numpy(), draws) for m in names}


def rate_for(rates: tuple[float, ...], aucs: list[float], target: float) -> float | None:
    """The lowest rate at which straight lines between the points reach the target."""
    for (x0, y0), (x1, y1) in zip(zip(rates, aucs), zip(rates[1:], aucs[1:])):
        if y0 < target <= y1:
            return round(x0 + (x1 - x0) * (target - y0) / (y1 - y0), 2)
    return None


def at_rate(rate: float, first_seed: int, seeds: int, draws: int) -> dict:
    s = signal(["--informed-quotes", str(rate)], first_seed, seeds)
    return {"rate": rate, **measure(s, draws=draws)}


def match(first_seed: int = FIT_SEEDS, check_seed: int = CHECK_SEEDS, seeds: int = SEEDS,
          workers: int = 4) -> dict:
    n = len(GRID)
    with ProcessPoolExecutor(max_workers=workers) as pool:
        grid = list(pool.map(at_rate, GRID, [first_seed] * n, [seeds] * n, [100] * n))
    rate = rate_for(GRID, [g["touch"]["auc"] for g in grid], ANCHOR)
    out: dict = {"anchor": ANCHOR, "anchor_interval": list(ANCHOR_INTERVAL),
                 "first_seed": first_seed, "seeds": seeds, "grid": grid, "rate": rate}
    if rate is not None:
        low, high = ANCHOR_INTERVAL
        c = at_rate(rate, check_seed, seeds, DRAWS)
        out["check"] = {"first_seed": check_seed, "seeds": seeds, **c,
                        "matched": low <= c["touch"]["auc"] <= high}
    return out


def judge_gate(runs: pd.DataFrame) -> dict:
    """Reading depth in full less ignoring it, without a spoofer, paired by seed."""
    out: dict = {}
    rng = np.random.default_rng(80)
    for what in ("adverse_selection", "pnl"):
        t = runs.pivot(index="seed", columns="arm", values=what).sort_index()
        d = (t["unweighted"] - t["ignore"]).to_numpy(dtype=float)
        out[what] = {"read": float(t["unweighted"].mean()), "ignored": float(t["ignore"].mean()),
                     "difference": float(d.mean()), "sd": float(d.std(ddof=1)),
                     "interval": resampled(d, mean_of, rng), "seeds_lower": int((d < 0).sum())}
    a = out["adverse_selection"]
    out["seeds"] = len(d)
    out["needed"] = -GATE_MARGIN * a["ignored"]
    out["passed"] = a["difference"] <= out["needed"] and a["interval"][1] < 0
    return out


def gate(rate: float, first_seed: int = GATE_SEEDS, seeds: int = SEEDS) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        out = Path(tmp) / "runs.csv"
        subprocess.run([str(find_binary()), "--out", str(out), "--no-spoofer",
                        "--arms", "ignore,unweighted", "--informed-quotes", str(rate),
                        "--first-seed", str(first_seed), "--seeds", str(seeds)], check=True)
        return {"rate": rate, "first_seed": first_seed, **judge_gate(pd.read_csv(out))}


# --- exchange data ------------------------------------------------------------------------

def next_moves(ts: np.ndarray, segment: np.ndarray, mid: np.ndarray) -> np.ndarray:
    """Direction of the first later change of the mid within a minute and the segment, or 0."""
    n = len(mid)
    new = np.empty(n, dtype=bool)
    new[0] = True
    new[1:] = (mid[1:] != mid[:-1]) | (segment[1:] != segment[:-1])
    starts = np.append(np.nonzero(new)[0], n)
    j = starts[np.searchsorted(starts, np.arange(n), side="right")]
    ok = j < n
    k = np.where(ok, j, 0)
    ok &= (segment[k] == segment) & (ts[k] - ts <= NEXT_MOVE_SECONDS * 1_000_000)
    return np.where(ok, np.sign(mid[k] - mid), 0)


def data_seconds(series: np.ndarray, day: int) -> pd.DataFrame:
    """The whole seconds of one day's 0.1 s series, in the shape of `signal`."""
    ts, seg, mid = series["ts"], series["segment"], series["mid"]
    move = next_moves(ts, seg, mid)
    ahead = ts + AHEAD_SECONDS * 1_000_000
    j = np.minimum(np.searchsorted(ts, ahead), len(ts) - 1)
    ok = (ts[j] == ahead) & (seg[j] == seg)
    whole = ts % 1_000_000 == 0
    return pd.DataFrame({"near": series["imbalance"], "next_move": move,
                         "change": np.where(ok, mid[j] - mid, np.nan),
                         "group": day * 1_000 + (ts // 1_800_000_000) % 48})[whole]


def data(processed: Path, days: list[str]) -> dict:
    s = pd.concat([data_seconds(read_series(depth_paths(processed, d)[1]), i)
                   for i, d in enumerate(days)])
    return quality(s["near"].to_numpy(), s["next_move"].to_numpy(), s["change"].to_numpy(),
                   s["group"].to_numpy())


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    m = sub.add_parser("match", help="set the rate of informed resting orders")
    m.add_argument("--processed", type=Path, required=True)
    g = sub.add_parser("gate", help="is depth worth reading there, without a spoofer?")
    for p in (m, g):
        p.add_argument("--out", type=Path, required=True)
    a = ap.parse_args(argv)
    if a.command == "match":
        result = {"simulation": True, "data_within_5_ticks": data(a.processed, TEST_DAYS),
                  "match": match()}
    else:
        result = json.loads(a.out.read_text(encoding="utf-8"))
        if not result["match"].get("check", {}).get("matched"):
            raise SystemExit("no matched market to judge")
        result["gate"] = gate(result["match"]["rate"])
    write(a.out, result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
