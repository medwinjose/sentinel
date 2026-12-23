"""Do the findings on the depth weights hold in other settings and against a spoofer that adapts?

Three things are done, in the standard market and in the one whose honest depth is informative.
Simulated, not real data.

`settings`: the standard spoofer in markets changed one setting at a time.
`attacks`: for every way of reading depth, the scripted spoofer that does best against it, found by
trying every policy of a stated set; for harm to the market maker (also with no more effort than
the standard spoofer's), for moving its quotes and for its own profit. A defence is then judged
under the attack made for it.
`learners`: a Q-learning spoofer trained against every way of reading depth. What it fails to do says
something for a defence only if it does at least as well as the search.
`strongest`: whichever of the two harmed the market maker more on the seeds of the search.

`search` finds the attacks and trains the learners on seeds of its own and writes a plan. `run`
carries the plan out on fresh seeds and judges it; it refuses a plan that is not approved.

    python -m sentinel_analysis.robustness search --work DIR --plan PLAN.json --tables TABLES.csv
    python -m sentinel_analysis.robustness run --work DIR --plan PLAN.json --tables TABLES.csv \
        --runs RUNS.csv --out RESULT.json
    python -m sentinel_analysis.robustness plot --json RESULT.json --out FIGURE.svg

Pieces already in the work folder are not run again. Needs the engine's `depth-trust` binary
(`cargo build --release -p sentinel-agents`).
"""

from __future__ import annotations

import argparse
import hashlib
import itertools
import json
from pathlib import Path
import subprocess

import numpy as np
import pandas as pd

from sentinel_analysis.confirmatory import ALPHA, INFORMED_QUOTES, mean_of, paired_t, resampled, write
from sentinel_analysis.depth_trust import find_binary
from sentinel_analysis.empirical.signals import holm_reject

SECONDS = 300
MARKETS = {"standard": [], "informative": ["--informed-quotes", str(INFORMED_QUOTES)]}
ARMS = ("ignore", "unweighted", "widening", "anonymous", "owner")
THREE = ("anonymous", "ignore", "unweighted")
OTHERS = {"full_depth": "unweighted", "no_depth": "ignore"}

# Aim of an attack: the column of the runs it is judged by.
AIMS = {"harm": "adverse_selection", "displacement": "quote_displacement", "profit": "spoofer_pnl"}
REWARDS = ("displacement", "profit")
# The attack for harm with no more effort than the standard spoofer's.
BOUNDED = "harm_at_standard_effort"
# What is kept of every run. The position the spoofer ends with is marked at the mid, which it may
# hold up itself, and at the fundamental value.
KEPT = (*AIMS.values(), "spoofer_pnl_at_value", "spoofer_position")

# One change at a time to the market or the standard spoofer.
SETTINGS = {
    "unchanged": [],
    "layer_quarter_size": ["--layer-size", "0.25"],
    "layer_four_times_size": ["--layer-size", "4"],
    "layer_at_best_price": ["--layer-distance", "0"],
    "layer_1_tick_behind": ["--layer-distance", "1"],
    "layer_4_ticks_behind": ["--layer-distance", "4"],
    "layer_in_5_orders": ["--layer-orders", "5"],
    "layer_in_25_orders": ["--layer-orders", "25"],
    "spoofer_quarter_as_often": ["--spoofer-rate", "0.25"],
    "spoofer_four_times_as_often": ["--spoofer-rate", "4"],
    "noise_leans_less": ["--theta", "0.25"],
    "noise_leans_more": ["--theta", "0.75"],
    "maker_leans_less": ["--psi", "1"],
    "maker_leans_more": ["--psi", "4"],
    "informed_edge_1": ["--informed-edge", "1"],
    "informed_edge_4": ["--informed-edge", "4"],
    "informed_half_as_often": ["--informed-rate", "0.5"],
    "informed_twice_as_often": ["--informed-rate", "2"],
    "noise_half_as_often": ["--noise-rate", "0.5"],
    "noise_twice_as_often": ["--noise-rate", "2"],
    "orders_live_1_s": ["--lifetime", "1"],
    "orders_live_2.5_s": ["--lifetime", "2.5"],
    "orders_live_10_s": ["--lifetime", "10"],
    "quarter_join_best_price": ["--touch-join", "0.25"],
    "half_join_best_price": ["--touch-join", "0.5"],
    "orders_follow_1_per_s": ["--follow-rate", "1"],
    "orders_follow_10_per_s": ["--follow-rate", "10"],
}
# As many informed orders at rest as before: they arrive as much more often as they live shorter.
SHORT_LIVED = {
    "informed_orders_live_2.5_s": ["--informed-quotes", str(round(INFORMED_QUOTES * 2, 2)),
                                   "--informed-lifetime", "2.5"],
    "informed_orders_live_1_s": ["--informed-quotes", str(round(INFORMED_QUOTES * 5, 2)),
                                 "--informed-lifetime", "1"],
}


def settings_of(market: str) -> dict[str, list[str]]:
    return SETTINGS if market == "standard" else {**SETTINGS, **SHORT_LIVED}


# The scripted attacks: size of the layer (times 500 to 1,000 lots), ticks behind the best price,
# orders it is split into, activity (times the standard), longest life of a layer in seconds.
POLICY_FLAGS = ("--layer-size", "--layer-distance", "--layer-orders", "--spoofer-rate",
                "--layer-seconds")
POLICIES = [dict(zip(POLICY_FLAGS, p)) for p in itertools.product(
    ("0.25", "0.5", "1", "2"), ("0", "1", "2", "4"), ("1", "5", "25", "50"),
    ("0.25", "1", "4"), ("1", "5"))]
FORM_FLAGS = ("--layer-orders", "--layer-distance", "--discount")
FORMS = [dict(zip(FORM_FLAGS, f)) for f in itertools.product(
    ("1", "5", "25", "50"), ("0", "2"), ("0.9", "0.99"))]
FROZEN = ["--explore", "0", "--learn", "0"]
RANDOM = ["--explore", "1", "--learn", "0"]

FIRST = (40_000, 30)    # first seed and seeds: every policy
SECOND = (40_100, 200)  # the best of them
KEPT_PER_AIM = 12
TRAINING = (41_000, 300)
CHOICE = (42_000, 100)
HELD_OUT = (45_000, 1_000)


def of_standard_effort(policy: dict[str, str]) -> bool:
    """Layers no larger and no more often than the standard spoofer's."""
    return float(policy["--layer-size"]) <= 1 and float(policy["--spoofer-rate"]) <= 1


def sha256_of_text(path: Path) -> str:
    """Of the text with plain line ends, which a checkout may change."""
    return hashlib.sha256(path.read_bytes().replace(b"\r\n", b"\n")).hexdigest()


def words(options: dict[str, str]) -> list[str]:
    return [w for pair in options.items() for w in pair]


# --- running the engine -------------------------------------------------------------------

class Engine:
    """Runs named settings and keeps the result of each call in the work folder."""

    def __init__(self, work: Path, binary: Path | None = None) -> None:
        self.binary = binary or find_binary()
        self.work = work
        work.mkdir(parents=True, exist_ok=True)

    def call(self, name: str, settings: dict[str, list[str]], arms, seeds: tuple[int, int],
             extra: list[str] = ()) -> Path:
        """The file `name`. Made again unless it was made by the same call before."""
        out, listed = self.work / f"{name}.csv", self.work / f"{name}.txt"
        lines = "".join(f"{s} {' '.join(o)}".rstrip() + "\n" for s, o in settings.items())
        args = ["--arms", ",".join(arms), "--first-seed", str(seeds[0]), "--seconds", str(SECONDS),
                *extra]
        if "--train" not in extra:
            args += ["--seeds", str(seeds[1])]
        made_by = f"# {' '.join(args)}\n{lines}"
        if out.exists() and listed.read_text(encoding="utf-8") == made_by:
            return out
        out.unlink(missing_ok=True)
        listed.write_text(made_by, encoding="utf-8", newline="\n")
        part = self.work / f"{name}.part"
        subprocess.run([str(self.binary), "--settings", str(listed), "--out", str(part), *args],
                       check=True)
        part.replace(out)
        return out

    def runs(self, name: str, settings: dict[str, list[str]], arms, seeds: tuple[int, int],
             extra: list[str] = ("--only-spoofer",)) -> pd.DataFrame:
        return pd.read_csv(self.call(name, settings, arms, seeds, list(extra)))


# --- the search ---------------------------------------------------------------------------

def best(runs: pd.DataFrame, column: str, n: int) -> list[str]:
    """The names of the `n` settings with the highest means; ties go to the one listed first."""
    listed = list(dict.fromkeys(runs.setting))
    means = runs.groupby("setting")[column].mean()
    return sorted(listed, key=lambda s: -means[s])[:n]


def search_attacks(engine: Engine, market: str, arm: str) -> dict:
    """The best policy for every aim against one way of reading depth."""
    policies = {f"p{i}": [*MARKETS[market], *words(p)] for i, p in enumerate(POLICIES)}
    first = engine.runs(f"first-{market}-{arm}", policies, [arm], FIRST)
    kept = {s for column in AIMS.values() for s in best(first, column, KEPT_PER_AIM)}
    second = engine.runs(f"second-{market}-{arm}", {s: o for s, o in policies.items() if s in kept},
                         [arm], SECOND)
    out = {}
    for aim, column in AIMS.items():
        chosen = best(second, column, 1)[0]
        out[aim] = {"policy": POLICIES[int(chosen[1:])],
                    "mean": float(second[second.setting == chosen][column].mean()),
                    "finalists": len(kept)}
    bounded = {s: policies[s] for s in best(
        first[[of_standard_effort(POLICIES[int(s[1:])]) for s in first.setting]],
        AIMS["harm"], KEPT_PER_AIM)}
    third = engine.runs(f"bounded-{market}-{arm}", bounded, [arm], SECOND)
    chosen = best(third, AIMS["harm"], 1)[0]
    out[BOUNDED] = {"policy": POLICIES[int(chosen[1:])],
                    "mean": float(third[third.setting == chosen][AIMS["harm"]].mean()),
                    "finalists": len(bounded)}
    return out


def train_learners(engine: Engine, market: str, reward: str) -> tuple[dict, pd.DataFrame, dict]:
    """Trains every form against every arm, keeps the best form of each and its table; and, by arm,
    the form that harms the market maker most, with its table."""
    base = [*MARKETS[market], "--adaptive", reward]
    forms = {f"f{i}": [*base, *words(f)] for i, f in enumerate(FORMS)}
    name, column = f"{market}-{reward}", AIMS[reward]
    tables = engine.call(f"tables-{name}", forms, ARMS, TRAINING, ["--train", str(TRAINING[1])])
    frozen = {s: [*o, *FROZEN] for s, o in forms.items()}
    marked = hashlib.sha256(tables.read_bytes()).hexdigest()[:16]
    judged = engine.runs(f"choice-{name}-{marked}", frozen, ARMS, CHOICE,
                         ["--only-spoofer", "--tables", str(tables)])
    lines = pd.read_csv(tables, dtype=str)

    def table(chosen: str, arm: str) -> pd.DataFrame:
        return lines[(lines.setting == chosen) & (lines.arm == arm)]

    out, kept, harmful = {}, [], {}
    for arm in ARMS:
        against = judged[judged.arm == arm]
        chosen = best(against, column, 1)[0]
        bare = engine.runs(f"untrained-{name}-{arm}", {
            "untrained": frozen[chosen], "random": [*forms[chosen], *RANDOM]}, [arm], CHOICE)
        out[arm] = {"form": FORMS[int(chosen[1:])],
                    "mean": float(against[against.setting == chosen][column].mean()),
                    **{w: float(bare[bare.setting == w][column].mean())
                       for w in ("untrained", "random")}}
        out[arm]["learned"] = out[arm]["mean"] > max(out[arm]["untrained"], out[arm]["random"])
        kept.append(table(chosen, arm).assign(setting=learner_name(market, reward, arm)))
        worst = best(against, AIMS["harm"], 1)[0]
        harmful[arm] = ({"reward": reward, "form": FORMS[int(worst[1:])],
                         "mean": float(against[against.setting == worst][AIMS["harm"]].mean())},
                        table(worst, arm))
    return out, pd.concat(kept), harmful


def learner_name(market: str, reward: str, arm: str) -> str:
    return f"{market}:learner:{reward}:{arm}"


def strongest_name(market: str, arm: str) -> str:
    return f"{market}:strongest:{arm}"


def attack_name(market: str, aim: str, arm: str) -> str:
    return f"{market}:attack:{aim}:{arm}"


def make_plan(engine: Engine) -> tuple[dict, pd.DataFrame]:
    attacks = {m: {a: search_attacks(engine, m, a) for a in ARMS} for m in MARKETS}
    learners, strongest, tables = {}, {}, []
    for m in MARKETS:
        learners[m], strongest[m], harmful = {}, {}, []
        for r in REWARDS:
            learners[m][r], t, h = train_learners(engine, m, r)
            tables.append(t)
            harmful.append(h)
        learners[m]["harm"] = {}
        for arm in ARMS:
            found, table = max((h[arm] for h in harmful), key=lambda x: x[0]["mean"])
            learners[m]["harm"][arm] = found
            learns = found["mean"] > attacks[m][arm]["harm"]["mean"]
            strongest[m][arm] = "learner" if learns else "attack"
            for name in (learner_name(m, "harm", arm), strongest_name(m, arm)):
                tables.append(table.assign(setting=name))
    plan = {"simulation": True, "approved": None, "seconds": SECONDS,
            "search_seeds": {"every_policy": FIRST, "finalists": SECOND, "training": TRAINING,
                             "choice_of_form": CHOICE},
            "policies_tried": len(POLICIES), "forms_tried": len(FORMS),
            "first_seed": HELD_OUT[0], "seeds": HELD_OUT[1],
            "attacks": attacks, "learners": learners, "strongest": strongest}
    return plan, pd.concat(tables)


# --- the experiment -----------------------------------------------------------------------

def simulate(engine: Engine, plan: dict, tables: Path) -> pd.DataFrame:
    """Every run of the plan on its seeds."""
    seeds = (plan["first_seed"], plan["seeds"])
    parts = []
    for m, options in MARKETS.items():
        changed = {f"{m}:{s}": [*options, *o] for s, o in settings_of(m).items()}
        for i in range(0, len(changed), 10):
            part = dict(itertools.islice(changed.items(), i, i + 10))
            parts.append(engine.runs(f"held-out-settings-{m}-{i}", part, THREE, seeds))
        parts.append(engine.runs(f"held-out-none-{m}", {f"{m}:no_spoofer": options}, ARMS, seeds,
                                 ["--no-spoofer"]))
        for arm in ARMS:
            against = {attack_name(m, aim, arm): [*options, *words(a["policy"])]
                       for aim, a in plan["attacks"][m][arm].items()}
            parts.append(engine.runs(f"held-out-attacks-{m}-{arm}", against, [arm], seeds))
            learned = {learner_name(m, r, arm): [*options, "--adaptive", found[arm].get("reward", r),
                                                 *words(found[arm]["form"]), *FROZEN]
                       for r, found in plan["learners"][m].items()}
            # The strongest attack found is one of these again, under a name of its own.
            learned[strongest_name(m, arm)] = (
                learned[learner_name(m, "harm", arm)] if plan["strongest"][m][arm] == "learner"
                else against[attack_name(m, "harm", arm)])
            marked = hashlib.sha256(tables.read_bytes()).hexdigest()[:16]
            parts.append(engine.runs(f"held-out-learners-{m}-{arm}-{marked}", learned, [arm], seeds,
                                     ["--only-spoofer", "--tables", str(tables)]))
        name = attack_name(m, "harm", "anonymous")
        same = {name: [*options, *words(plan["attacks"][m]["anonymous"]["harm"]["policy"])]}
        rest = [a for a in ARMS if a != "anonymous"]
        parts.append(engine.runs(f"held-out-same-attack-{m}", same, rest, seeds))
    return pd.concat(parts, ignore_index=True)


Cell = tuple[str, str, str]  # setting, arm, column


def comparisons() -> dict[str, dict[str, tuple[Cell, Cell]]]:
    """The families of comparisons: each is the first cell less the second, paired by seed."""
    main, strongest, bounded, second, learners, changed = {}, {}, {}, {}, {}, {}
    harm, moved = AIMS["harm"], AIMS["displacement"]
    for m in MARKETS:
        for other, arm in OTHERS.items():
            for family, aim in ((main, "harm"), (bounded, BOUNDED)):
                family[f"{m}:own_attack:weights_less_{other}"] = (
                    (attack_name(m, aim, "anonymous"), "anonymous", harm),
                    (attack_name(m, aim, arm), arm, harm))
            strongest[f"{m}:strongest_attack:weights_less_{other}"] = (
                (strongest_name(m, "anonymous"), "anonymous", harm),
                (strongest_name(m, arm), arm, harm))
            same = attack_name(m, "harm", "anonymous")
            second[f"{m}:attack_on_weights:weights_less_{other}"] = (
                (same, "anonymous", harm), (same, arm, harm))
            second[f"{m}:displacement:weights_less_{other}"] = (
                (attack_name(m, "displacement", "anonymous"), "anonymous", moved),
                (attack_name(m, "displacement", arm), arm, moved))
            for s in settings_of(m):
                changed[f"{m}:{s}:weights_less_{other}"] = (
                    (f"{m}:{s}", "anonymous", harm), (f"{m}:{s}", arm, harm))
        for r in REWARDS:
            for arm in ARMS:
                learners[f"{m}:{r}:{arm}"] = ((learner_name(m, r, arm), arm, AIMS[r]),
                                              (attack_name(m, r, arm), arm, AIMS[r]))
    return {"main": main, "strongest": strongest, "standard_effort": bounded, "second": second,
            "learner_less_search": learners, "settings": changed}


def cell(runs: pd.DataFrame, key: Cell) -> np.ndarray:
    """One value per seed, in the order of the seeds."""
    setting, arm, column = key
    rows = runs[(runs.setting == setting) & (runs.arm == arm)].sort_values("seed")
    if rows.empty or rows.seed.duplicated().any():
        raise ValueError(f"{key} does not have each seed once")
    return rows.set_index("seed")[column].astype(float)


def judge_family(runs: pd.DataFrame, family: dict, rng: np.random.Generator) -> dict:
    """Paired t-tests with Holm's correction. A difference is lower or higher only if the
    corrected test and the bootstrap interval over seeds both say so."""
    out, p = {}, []
    for name, (one, other) in family.items():
        a, b = cell(runs, one), cell(runs, other)
        if not a.index.equals(b.index):
            raise ValueError(f"{name}: not the same seeds")
        d = (a - b).to_numpy()
        # A difference that never varies has no test: it is what it is.
        p.append(paired_t(d) if d.std() > 0 else float(d.mean() == 0.0))
        out[name] = {"mean": float(d.mean()), "sd": float(d.std(ddof=1)),
                     "interval": resampled(d, mean_of, rng), "seeds_lower": int((d < 0).sum()),
                     "seeds": len(d), "p": p[-1]}
    for r, rejected in zip(out.values(), holm_reject(np.array(p), ALPHA)):
        low, high = r["interval"]
        r["finding"] = ("lower" if rejected and high < 0 else
                        "higher" if rejected and low > 0 else "no difference shown")
    return out


def judge(runs: pd.DataFrame, plan: dict) -> dict:
    rng = np.random.default_rng(31)
    if set(runs.seed) != set(range(plan["first_seed"], plan["first_seed"] + plan["seeds"])):
        raise ValueError("the runs do not have the plan's seeds")
    families = {name: judge_family(runs, f, rng) for name, f in comparisons().items()}
    means: dict = {}
    for (setting, arm), g in runs.groupby(["setting", "arm"], sort=False):
        means.setdefault(setting, {})[arm] = {c: float(g[c].mean()) for c in KEPT}
    profit: dict = {}
    for m in MARKETS:
        for arm in ARMS:
            for who, setting in (("attack", attack_name(m, "profit", arm)),
                                 ("learner", learner_name(m, "profit", arm))):
                for marked, column in (("at_the_mid", AIMS["profit"]),
                                       ("at_the_value", "spoofer_pnl_at_value")):
                    x = cell(runs, (setting, arm, column)).to_numpy()
                    profit.setdefault(f"{m}:{who}:{arm}", {})[marked] = {
                        "mean": float(x.mean()), "interval": resampled(x, mean_of, rng),
                        "share_of_runs_above_0": float((x > 0).mean())}
    counts = {}
    for m in MARKETS:
        for other in OTHERS:
            found = [r["finding"] for n, r in families["settings"].items()
                     if n.startswith(f"{m}:") and n.endswith(other)]
            counts[f"{m}:weights_less_{other}"] = {
                f: found.count(f) for f in ("lower", "higher", "no difference shown")}
    return {"simulation": True, "first_seed": plan["first_seed"], "seeds": plan["seeds"],
            "seconds": plan["seconds"],
            "units": {"adverse_selection": "ticks x lots per run",
                      "quote_displacement": "ticks", "spoofer_pnl": "ticks x lots per run",
                      "spoofer_pnl_at_value": "ticks x lots per run",
                      "spoofer_position": "lots at the end"},
            "families": families, "settings_found": counts, "spoofer_profit": profit,
            "means": means}


def rows_text(runs: pd.DataFrame) -> str:
    kept = runs[["setting", "seed", "arm", *KEPT]]
    return kept.to_csv(index=False, lineterminator="\n")


def in_families(runs: pd.DataFrame, names: tuple[str, ...]) -> pd.DataFrame:
    """The rows that the comparisons of these families read."""
    families = comparisons()
    cells = {c[:2] for n in names for pair in families[n].values() for c in pair}
    return runs[[k in cells for k in zip(runs.setting, runs.arm)]]


# --- figure -------------------------------------------------------------------------------

ARM_NAMES = {"unweighted": "reads depth in full", "ignore": "ignores depth",
             "anonymous": "weights depth"}
COLOURS = {"unweighted": "#257de0", "ignore": "#f47230", "anonymous": "#191919"}


def plot(result: dict, out: Path) -> None:
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    plt.rcParams.update({"svg.hashsalt": "robustness", "text.color": "#191919",
                         "axes.labelcolor": "#666666", "xtick.color": "#666666",
                         "axes.edgecolor": "#cccccc"})
    fig, axes = plt.subplots(2, 2, figsize=(12, 11), height_ratios=[1.5, 3.4])
    means, families = result["means"], result["families"]
    for ax, m in zip(axes[0], MARKETS):
        rows = [("no spoofer", lambda a: f"{m}:no_spoofer"),
                ("standard spoofer", lambda a: f"{m}:unchanged"),
                ("attack made for each,\nstandard effort", lambda a: attack_name(m, BOUNDED, a)),
                ("attack made for each,\nany effort tried", lambda a: attack_name(m, "harm", a)),
                ("strongest found,\nlearners included", lambda a: strongest_name(m, a))]
        for i, (_, setting) in enumerate(reversed(rows)):
            for j, arm in enumerate(ARM_NAMES):
                v = means[setting(arm)][arm]["adverse_selection"]
                ax.barh(i + 0.27 * (1 - j), v, height=0.24, color=COLOURS[arm],
                        label=ARM_NAMES[arm] if i == 0 else None)
                ax.annotate(f"{v:.0f}", (v, i + 0.27 * (1 - j)), (3, 0), fontsize=8, va="center",
                            textcoords="offset points")
        ax.set_yticks(range(len(rows)), [r[0] for r in reversed(rows)])
        ax.set_xlabel("mean adverse selection at 5 s, ticks × lots per run")
        ax.set_title(f"{m.capitalize()} market", fontsize=10, loc="left")
        ax.legend(frameon=False, fontsize=8, loc="upper right" if m == "standard" else "best")
    for ax, m in zip(axes[1], MARKETS):
        names = list(reversed(settings_of("informative")))
        for (other, arm), up in zip(OTHERS.items(), (0.15, -0.15)):
            for i, s in enumerate(names):
                r = families["settings"].get(f"{m}:{s}:weights_less_{other}")
                if r is None:
                    continue
                # Relative to the other's mean, so that settings compare.
                base = means[f"{m}:{s}"][arm]["adverse_selection"]
                low, high = (100 * x / base for x in r["interval"])
                ax.plot([low, high], [i + up] * 2, color=COLOURS[arm], lw=2)
                ax.plot(100 * r["mean"] / base, i + up, "o", ms=4, color=COLOURS[arm],
                        label=f"than one that {ARM_NAMES[arm]}" if s == "unchanged" else None)
        ax.axvline(0, color="#999999", lw=1, zorder=0)
        ax.set_yticks(range(len(names)), [n.replace("_", " ") for n in names]
                      if m == "standard" else [""] * len(names), fontsize=8)
        ax.set(ylim=(-0.6, len(names) - 0.4),
               xlabel="adverse selection with the weights, % more or less")
        ax.set_title("One setting changed; left of 0 the weights are better", fontsize=9,
                     loc="left")
        ax.legend(frameon=False, fontsize=8, loc="upper center", bbox_to_anchor=(0.5, -0.08),
                  ncols=2, columnspacing=1.0, handletextpad=0.1)
    for ax in axes.flat:
        ax.spines[["top", "right", "left"]].set_visible(False)
        ax.tick_params(axis="y", length=0, labelcolor="#191919")
        ax.grid(axis="x", color="#eeeeee")
        ax.set_axisbelow(True)
    fig.suptitle(f"The depth weights against an adapting spoofer and in other settings "
                 f"(simulation, {result['seeds']:,} seeds)", fontsize=12)
    fig.tight_layout()
    fig.savefig(out, metadata={"Date": None})
    plt.close(fig)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    s = sub.add_parser("search", help="find the attacks, train the learners, write a plan")
    r = sub.add_parser("run", help="carry out an approved plan")
    for p in (s, r):
        p.add_argument("--work", type=Path, required=True)
        p.add_argument("--plan", type=Path, required=True)
        p.add_argument("--tables", type=Path, required=True)
    r.add_argument("--runs", type=Path, required=True)
    r.add_argument("--out", type=Path, required=True)
    f = sub.add_parser("plot", help="draw a result")
    f.add_argument("--json", type=Path, required=True)
    f.add_argument("--out", type=Path, required=True)
    a = ap.parse_args(argv)
    if a.command == "plot":
        plot(json.loads(a.json.read_text(encoding="utf-8")), a.out)
        return 0
    if a.command == "search":
        plan, tables = make_plan(Engine(a.work))
        tables.to_csv(a.tables, index=False, lineterminator="\n")
        plan["sha256_of_the_tables"] = sha256_of_text(a.tables)
        write(a.plan, plan)
        return 0
    plan = json.loads(a.plan.read_text(encoding="utf-8"))
    if not plan.get("approved"):
        raise SystemExit(f"{a.plan} has not been approved: its seeds stay unused")
    if sha256_of_text(a.tables) != plan["sha256_of_the_tables"]:
        raise SystemExit(f"{a.tables} are not the tables of this plan")
    runs = simulate(Engine(a.work), plan, a.tables)
    result = judge(runs, plan)
    result["sha256_of_all_rows"] = hashlib.sha256(rows_text(runs).encode()).hexdigest()
    kept = in_families(runs, ("main", "strongest", "standard_effort", "second"))
    a.runs.write_text(rows_text(kept), encoding="utf-8", newline="\n")
    write(a.out, result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
