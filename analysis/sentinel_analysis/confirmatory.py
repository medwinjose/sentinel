"""The planned experiment on the depth weights: its pilot, its plan and its analysis.

Does discounting displayed depth by a trust score from an anonymous order feed lower the market
maker's adverse selection when a spoofer layers, and at what cost to honest depth? Every way of
reading depth runs on the same seeds, with and without the spoofer. Simulated, not real data.

`pilot` runs reserved seeds, measures how much the paired differences spread and writes a plan:
number of seeds, margin and limits, by rules fixed before it ran. `--confirm-seeds` asks for more
seeds than the rule gives, never fewer. `run` carries out a plan on its
own seeds and judges it. It refuses a plan that has not been approved. `plot` draws the result.

    python -m sentinel_analysis.confirmatory pilot --plan PLAN.json --confirm-seeds 1000
    python -m sentinel_analysis.confirmatory run --plan PLAN.json --runs RUNS.csv --out RESULT.json
    python -m sentinel_analysis.confirmatory plot --json RESULT.json --out FIGURE.svg

`--market informative` asks the same in the market whose honest depth is worth reading
(docs/informative-depth.md): the same comparisons and rules, without the settings that change how
strongly traders react to depth.

Needs the engine's `depth-trust` binary (`cargo build --release -p sentinel-agents`).
"""

from __future__ import annotations

import argparse
import json
import math
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd
from scipy import stats

from sentinel_analysis.depth_trust import RECOGNISED, SPOOFER, find_binary, learning
from sentinel_analysis.empirical.signals import holm_reject

THREE = ("anonymous", "ignore", "unweighted")
# Setting: the engine's options, and the ways of reading depth that run in it.
SETTINGS: dict[str, tuple[list[str], tuple[str, ...]]] = {
    "standard": ([], ("anonymous", "ignore", "unweighted", "widening", "owner")),
    "split_layer": (["--layer-orders", "25"], THREE),
    "noise_leans_less": (["--theta", "0.25"], THREE),
    "noise_leans_more": (["--theta", "0.75"], THREE),
    "maker_leans_less": (["--psi", "1"], THREE),
    "maker_leans_more": (["--psi", "4"], THREE),
}
SENSITIVITY = ("noise_leans_less", "noise_leans_more", "maker_leans_less", "maker_leans_more")

# Name: setting, spoofer, arm, the arm it is compared with. Differences are arm less other.
PRIMARY = {
    "weights_against_full_depth": ("standard", 1, "anonymous", "unweighted"),
    "weights_against_no_depth": ("standard", 1, "anonymous", "ignore"),
    "no_worse_without_spoofer": ("standard", 0, "anonymous", "unweighted"),
}
NOT_WORSE = "no_worse_without_spoofer"
SECONDARY = {
    "widening_against_full_depth": ("standard", 1, "widening", "unweighted"),
    "owner_against_full_depth": ("standard", 1, "owner", "unweighted"),
    "owner_against_weights": ("standard", 1, "owner", "anonymous"),
    "split_layer_against_full_depth": ("split_layer", 1, "anonymous", "unweighted"),
    "split_layer_against_no_depth": ("split_layer", 1, "anonymous", "ignore"),
    **{f"{s}_against_{name}": (s, 1, "anonymous", other) for s in SENSITIVITY
       for name, other in (("full_depth", "unweighted"), ("no_depth", "ignore"))},
}


@dataclass(frozen=True)
class Market:
    """The settings run in one market and the two families of comparisons."""

    settings: dict
    primary: dict
    secondary: dict


# Informed resting orders per second in the market of docs/informative-depth.md.
INFORMED_QUOTES = 3.59
KEPT_THERE = ("standard", "split_layer")
MARKETS = {
    "standard": Market(SETTINGS, PRIMARY, SECONDARY),
    "informative": Market(
        {s: ([*SETTINGS[s][0], "--informed-quotes", str(INFORMED_QUOTES)], SETTINGS[s][1])
         for s in KEPT_THERE},
        PRIMARY, {name: key for name, key in SECONDARY.items() if key[0] in KEPT_THERE}),
}
COSTS = ("honest_discounted_with_spoofer", "honest_discounted_without_spoofer",
         "seconds_to_recognise")

ALPHA = 0.05
POWER = 0.95
DRAWS = 10_000
CHUNK = 100  # seeds simulated at once; the orders of more do not fit well in memory
KEPT = ["setting", "seed", "spoofer", "arm", "adverse_selection", "effective_spread",
        "realised_spread", "pnl", "fills", "matured_fills", "inventory_variance"]


# --- simulation ---------------------------------------------------------------------------

def order_costs(orders: pd.DataFrame) -> pd.DataFrame:
    """What the anonymous weights did to honest depth, one row per seed: the share of honest
    displayed quantity discounted, with and without the spoofer, and the seconds from the first
    layer until one is recognised at sight (infinite if none was, missing without a layer)."""
    honest = orders[orders.owner != SPOOFER].groupby(["seed", "spoofer"])
    q = honest[["quantity_sum", "weighted_anonymous"]].sum()
    share = (1.0 - q["weighted_anonymous"] / q["quantity_sum"]).unstack("spoofer")
    out = pd.DataFrame({"honest_discounted_with_spoofer": share[1],
                        "honest_discounted_without_spoofer": share[0]})
    layers = orders[(orders.owner == SPOOFER) & (orders.spoofer == 1)]
    seconds = {}
    for seed, g in layers.groupby("seed"):
        s = learning(g, "anonymous")["seconds_to_recognise_median"]
        seconds[seed] = math.inf if s is None else s
    out["seconds_to_recognise"] = pd.Series(seconds, dtype=float)
    return out


def simulate(binary: Path, first_seed: int, seeds: int, chunk: int = CHUNK,
             market: str = "standard") -> tuple[pd.DataFrame, pd.DataFrame]:
    """Every run of every setting, and the costs to honest depth in the standard one."""
    runs, costs = [], []
    with tempfile.TemporaryDirectory() as tmp:
        for start in range(first_seed, first_seed + seeds, chunk):
            n = min(chunk, first_seed + seeds - start)
            for name, (options, arms) in MARKETS[market].settings.items():
                out, orders = Path(tmp) / "runs.csv", Path(tmp) / "orders.csv"
                kept = ["--orders", str(orders)] if name == "standard" else []
                subprocess.run([str(binary), "--out", str(out), "--arms", ",".join(arms),
                                "--first-seed", str(start), "--seeds", str(n), *options, *kept],
                               check=True)
                runs.append(pd.read_csv(out).assign(setting=name)[KEPT])
                if kept:
                    costs.append(order_costs(pd.read_csv(orders)))
    return pd.concat(runs, ignore_index=True), pd.concat(costs)


# --- statistics ---------------------------------------------------------------------------

def difference(runs: pd.DataFrame, setting: str, spoofer: int, arm: str,
               other: str) -> np.ndarray:
    """Adverse selection of one arm less another's, one value per seed, in the seeds' order."""
    r = runs[(runs.setting == setting) & (runs.spoofer == spoofer)]
    t = r.pivot(index="seed", columns="arm", values="adverse_selection").sort_index()
    d = (t[arm] - t[other]).to_numpy(dtype=float)
    if len(d) == 0 or not np.isfinite(d).all():
        raise ValueError(f"{setting}: {arm} and {other} do not have the same seeds")
    return d


def paired_t(d: np.ndarray, below: float = 0.0, one_sided: bool = False) -> float:
    """p of the paired t-test. Two-sided against a mean of `below`; or twice the one-sided p
    that the mean is lower than `below`, at most 1."""
    t = (d.mean() - below) / (d.std(ddof=1) / math.sqrt(len(d)))
    tail = stats.t.cdf(t, len(d) - 1) if one_sided else stats.t.sf(abs(t), len(d) - 1)
    return float(min(1.0, 2.0 * tail))


def resampled(values: np.ndarray, statistic, rng: np.random.Generator,
              draws: int = DRAWS) -> list[float]:
    """95 % percentile interval of a statistic, resampling seeds."""
    n = len(values)
    out = np.concatenate([statistic(values[rng.integers(0, n, (min(500, draws - i), n))])
                          for i in range(0, draws, 500)])
    # Order statistics, so that infinite values stay usable.
    return [float(np.quantile(out, 0.025, method="lower")),
            float(np.quantile(out, 0.975, method="higher"))]


def mean_of(x: np.ndarray) -> np.ndarray:
    return x.mean(axis=1)


def median_of(x: np.ndarray) -> np.ndarray:
    """The higher of the two middle values, so that infinite times never average with others."""
    return np.sort(x, axis=1)[:, x.shape[1] // 2]


def power(effect: float, sd: float, n: int, alpha: float) -> float:
    """Power of the two-sided paired t-test for a true mean `effect`, in that direction."""
    df = n - 1
    return float(stats.nct.sf(stats.t.isf(alpha / 2, df), df, abs(effect) / sd * math.sqrt(n)))


def seeds_needed(effect: float, sd: float, alpha: float, at_least: int = 200,
                 at_most: int = 2_000, step: int = 100) -> tuple[int, bool]:
    """The smallest multiple of `step` with the wanted power, and whether there is one."""
    for n in range(at_least, at_most + 1, step):
        if power(effect, sd, n, alpha) >= POWER:
            return n, True
    return at_most, False


def false_alarms(d: np.ndarray, n: int, rng: np.random.Generator, draws: int = DRAWS) -> float:
    """How often the t-test at 5 % rejects a mean of 0 in samples of `n` from the centred
    differences."""
    c = d - d.mean()
    hits = 0
    for i in range(0, draws, 500):
        x = c[rng.integers(0, len(c), (min(500, draws - i), n))]
        t = x.mean(axis=1) / (x.std(axis=1, ddof=1) / math.sqrt(n))
        hits += int((np.abs(t) > stats.t.isf(ALPHA / 2, n - 1)).sum())
    return hits / draws


# --- pilot and plan -----------------------------------------------------------------------

def means(runs: pd.DataFrame) -> dict:
    m = runs.groupby(["setting", "spoofer", "arm"])["adverse_selection"].mean()
    out: dict = {}
    for (setting, spoofer, arm), v in m.items():
        name = "with_spoofer" if spoofer else "without_spoofer"
        out.setdefault(setting, {}).setdefault(name, {})[arm] = float(v)
    return out


def make_plan(runs: pd.DataFrame, costs: pd.DataFrame, first_seed: int,
              seeds: int | None = None, market: str = "standard") -> dict:
    """The plan the pilot's numbers give under the rules fixed before it. `seeds` asks for more
    seeds than the rule gives; power and error rate are then those at that number."""
    rng = np.random.default_rng(23)
    families = MARKETS[market]
    base = means(runs)["standard"]["without_spoofer"]["unweighted"]
    margin = math.floor(0.1 * base)
    strictest = ALPHA / len(families.primary)
    planned, n = {}, 0
    for name, key in families.primary.items():
        d = difference(runs, *key)
        # Half of what the pilot shows; for "no worse", a true difference of nothing.
        effect = float(margin) if name == NOT_WORSE else abs(float(d.mean())) / 2
        need, reached = seeds_needed(effect, float(d.std(ddof=1)), strictest)
        planned[name] = {"pilot_mean": float(d.mean()), "pilot_sd": float(d.std(ddof=1)),
                         "powered_for": effect, "seeds_needed": need, "power_reached": reached}
        n = max(n, need)
    by_rule = n
    if seeds is not None:
        if seeds < by_rule:
            raise ValueError(f"{seeds} seeds are fewer than the {by_rule} the rule gives")
        n = seeds
    for name, key in families.primary.items():
        d, p = difference(runs, *key), planned[name]
        p["power_at_n"] = power(p["powered_for"], p["pilot_sd"], n, strictest)
        p["false_alarm_rate"] = false_alarms(d, n, rng)
    secondary = {}
    for name, key in families.secondary.items():
        d = difference(runs, *key)
        secondary[name] = {"pilot_mean": float(d.mean()), "pilot_sd": float(d.std(ddof=1))}
    limits, seen = {}, {}
    for c in COSTS:
        x = costs[c].dropna().to_numpy()
        value = float(median_of(x[None])[0]) if c == "seconds_to_recognise" else float(x.mean())
        unit = 1 if c == "seconds_to_recognise" else 100
        seen[c] = value
        limits[c] = math.ceil(value * 4 / 3 * unit) / unit
    return {
        "simulation": True,
        **named(market),
        "approved": None,
        "pilot": {"first_seed": int(runs.seed.min()), "seeds": int(runs.seed.nunique()),
                  "mean_adverse_selection": means(runs), "honest_depth": seen,
                  "primary": planned, "secondary": secondary},
        "first_seed": first_seed,
        "seeds": n,
        "seeds_by_rule": by_rule,
        "margin": margin,
        "limits": limits,
        "t_test_holds": all(p["false_alarm_rate"] <= 0.06 for p in planned.values()),
    }


def named(market: str) -> dict:
    """The market's name in a file; the standard one goes without."""
    return {} if market == "standard" else {"market": market}


# --- the experiment -----------------------------------------------------------------------

def compare(runs: pd.DataFrame, family: dict, margin: float, rng: np.random.Generator) -> dict:
    """Every comparison of a family, with Holm's correction over it. A comparison is lower or
    higher only if the corrected test and the bootstrap interval both say so."""
    out, p = {}, []
    for name, key in family.items():
        d = difference(runs, *key)
        not_worse = name == NOT_WORSE
        out[name] = {"mean": float(d.mean()), "sd": float(d.std(ddof=1)),
                     "interval": resampled(d, mean_of, rng), "seeds_lower": int((d < 0).sum()),
                     "seeds": len(d),
                     "p": paired_t(d, margin, True) if not_worse else paired_t(d)}
        p.append(out[name]["p"])
    for name, rejected in zip(family, holm_reject(np.array(p), ALPHA)):
        r = out[name]
        low, high = r["interval"]
        if name == NOT_WORSE:
            r["finding"] = "not worse" if rejected and high < margin else "not shown"
        elif rejected and high < 0:
            r["finding"] = "lower"
        elif rejected and low > 0:
            r["finding"] = "higher"
        else:
            r["finding"] = "no difference shown"
    return out


def judge(runs: pd.DataFrame, costs: pd.DataFrame, plan: dict) -> dict:
    rng = np.random.default_rng(24)
    market = plan.get("market", "standard")
    families = MARKETS[market]
    honest = {}
    for c in COSTS:
        x = costs[c].dropna().to_numpy()
        f = median_of if c == "seconds_to_recognise" else mean_of
        interval = resampled(x, f, rng)
        honest[c] = {"value": float(f(x[None])[0]), "interval": interval,
                     "limit": plan["limits"][c], "within": interval[1] <= plan["limits"][c]}
    return {
        "simulation": True, **named(market), "first_seed": plan["first_seed"], "seeds": plan["seeds"],
        "margin": plan["margin"], "unit": "ticks x lots per run",
        "recognised_below_weight": RECOGNISED,
        "mean_adverse_selection": means(runs),
        "primary": compare(runs, families.primary, plan["margin"], rng),
        "secondary": compare(runs, families.secondary, plan["margin"], rng),
        "honest_depth": honest,
    }


def rounded(x):
    if isinstance(x, dict):
        return {k: rounded(v) for k, v in x.items()}
    if isinstance(x, list):
        return [rounded(v) for v in x]
    if isinstance(x, float):
        return None if not math.isfinite(x) else float(f"{x:.6g}")
    return x


def write(path: Path, result: dict) -> None:
    path.write_text(json.dumps(rounded(result), indent=1) + "\n", encoding="utf-8", newline="\n")


ARM_NAMES = {"widening": "widens its spread\nby market-wide trust",
             "unweighted": "reads depth in full", "owner": "weights depth,\nowner ids",
             "anonymous": "weights depth,\nanonymous", "ignore": "ignores depth"}
SETTING_NAMES = {"standard": "standard", "split_layer": "layer in 25 orders",
                 "noise_leans_less": "noise trader leans less",
                 "noise_leans_more": "noise trader leans more",
                 "maker_leans_less": "market maker leans less",
                 "maker_leans_more": "market maker leans more"}


def comparison(result: dict, setting: str, other: str) -> dict:
    """The comparison of the anonymous weights with another arm, spoofer on."""
    for family, keys in (("primary", PRIMARY), ("secondary", SECONDARY)):
        for name, key in keys.items():
            if key == (setting, 1, "anonymous", other):
                return result[family][name]
    raise KeyError((setting, other))


def plot(result: dict, out: Path) -> None:
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    plt.rcParams.update({"svg.hashsalt": "confirmatory", "text.color": "#191919",
                         "axes.labelcolor": "#666666", "xtick.color": "#666666",
                         "axes.edgecolor": "#cccccc"})
    fig, (left, right) = plt.subplots(1, 2, figsize=(12, 4.6), width_ratios=[1, 1.15])
    market = result.get("market", "standard")
    means_ = result["mean_adverse_selection"]["standard"]
    for i, arm in enumerate(reversed(ARM_NAMES)):
        on, off = means_["with_spoofer"][arm], means_["without_spoofer"][arm]
        left.plot([off, on], [i, i], color="#cccccc", lw=2, zorder=1)
        left.plot(off, i, "o", mfc="white", mec="#666666", mew=1.6, ms=8,
                  label="without the spoofer" if i == 0 else None)
        left.plot(on, i, "o", color="#191919", ms=8, label="with it" if i == 0 else None)
        left.annotate(f"{off:.0f}", (off, i), (-9, 0), textcoords="offset points", ha="right",
                      va="center", fontsize=8)
        left.annotate(f"{on:.0f}", (on, i), (9, 0), textcoords="offset points", va="center",
                      fontsize=8)
    left.set_yticks(range(len(ARM_NAMES)), list(reversed(ARM_NAMES.values())))
    left.set(xlim=(0, 1.1 * max(means_["with_spoofer"].values())),
             ylim=(-0.6, len(ARM_NAMES) - 0.4),
             xlabel="mean adverse selection at 5 s, ticks × lots per run")
    left.set_title(f"{market.capitalize()} market, by what the market maker does", fontsize=10,
                   loc="left")
    names = [n for n in reversed(SETTING_NAMES) if n in MARKETS[market].settings]
    for other, label, colour, up in (
            ("unweighted", "against reading depth in full", "#257de0", 0.13),
            ("ignore", "against ignoring depth", "#f47230", -0.13)):
        c = [comparison(result, n, other) for n in names]
        m = np.array([x["mean"] for x in c])
        ci = np.array([x["interval"] for x in c])
        right.errorbar(m, np.arange(len(names)) + up, xerr=[m - ci[:, 0], ci[:, 1] - m], fmt="o",
                       color=colour, ms=4.5, lw=2, label=label)
    right.axvline(0, color="#999999", lw=1, zorder=0)
    labels = SETTING_NAMES if market == "standard" else {**SETTING_NAMES,
                                                         "standard": "standard spoofer"}
    right.set_yticks(range(len(names)), [labels[n] for n in names])
    right.set(ylim=(-0.6, len(names) - 0.4),
              xlabel="difference, ticks × lots per run (95 % interval over seeds)")
    right.set_title("Anonymous weights, spoofer on: left of 0 is better", fontsize=10, loc="left")
    for ax in (left, right):
        ax.spines[["top", "right", "left"]].set_visible(False)
        ax.tick_params(axis="y", length=0, labelcolor="#191919")
        ax.grid(axis="x", color="#eeeeee")
        ax.set_axisbelow(True)
        ax.legend(frameon=False, fontsize=8, loc="upper center", bbox_to_anchor=(0.5, -0.16),
                  ncols=2)
    where = "" if market == "standard" else ", honest depth informative"
    fig.suptitle(f"What the depth weights do for the market maker (simulation, {result['seeds']:,} "
                 f"seeds{where})", fontsize=12)
    fig.tight_layout()
    fig.savefig(out, metadata={"Date": None})
    plt.close(fig)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    p = sub.add_parser("pilot", help="measure on reserved seeds and write a plan")
    p.add_argument("--plan", type=Path, required=True)
    p.add_argument("--first-seed", type=int, default=900)
    p.add_argument("--seeds", type=int, default=100)
    p.add_argument("--confirm-from", type=int, default=30_000)
    p.add_argument("--market", choices=MARKETS, default="standard")
    p.add_argument("--confirm-seeds", type=int, help="more seeds than the rule gives")
    r = sub.add_parser("run", help="carry out an approved plan")
    r.add_argument("--plan", type=Path, required=True)
    r.add_argument("--runs", type=Path, required=True)
    r.add_argument("--out", type=Path, required=True)
    f = sub.add_parser("plot", help="draw a result")
    f.add_argument("--json", type=Path, required=True)
    f.add_argument("--out", type=Path, required=True)
    a = ap.parse_args(argv)
    if a.command == "plot":
        plot(json.loads(a.json.read_text(encoding="utf-8")), a.out)
        return 0
    if a.command == "pilot":
        runs, costs = simulate(find_binary(), a.first_seed, a.seeds, market=a.market)
        write(a.plan, make_plan(runs, costs, a.confirm_from, a.confirm_seeds,
                                a.market))
        return 0
    plan = json.loads(a.plan.read_text(encoding="utf-8"))
    if not plan.get("approved"):
        raise SystemExit(f"{a.plan} has not been approved: its seeds stay unused")
    if not plan["t_test_holds"]:
        raise SystemExit("the plan's test does not keep its error rate in the pilot")
    runs, costs = simulate(find_binary(), plan["first_seed"], plan["seeds"],
                           market=plan.get("market", "standard"))
    runs.to_csv(a.runs, index=False, lineterminator="\n")
    write(a.out, judge(runs, costs, plan))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
