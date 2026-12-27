"""Does a market maker that learns from trades lose less to manipulation than one that quotes wider?

Displayed orders cost nothing, trades do. The market maker under test (`evidence`, see
`engine/crates/agents/src/costly_evidence.rs`) widens each quote by its own losses, leans on
displayed depth only as far as depth foretold the price, and sets its half-spread by what each
distance would have earned. It is compared with market makers that read depth in full, ignore it,
weight it, or simply always quote wider, in two markets and beside a second market maker that takes
the business of whoever quotes wide. Every design faces attacks made against itself. Simulated, not
real data.

An attack is one of 384 scripted policies, some also with pauses, or a policy bred for harm: the
form of its layers and one action for each state of the learning spoofer. Attacks come in two
classes: `limited`, whose own mean loss at the fundamental value V is at most 3,000 ticks x lots a
run, and `unlimited`.

    python -m sentinel_analysis.costly_evidence choose --work DIR --out CHOICE.json
    python -m sentinel_analysis.costly_evidence search --work DIR --choice CHOICE.json --plan PLAN.json
    python -m sentinel_analysis.costly_evidence run --work DIR --plan PLAN.json --runs RUNS.csv \
        --out RESULT.json
    python -m sentinel_analysis.costly_evidence plot --json RESULT.json --out FIGURE.svg

`choose` finds the settings, `search` the attacks against the chosen designs; both use seeds of their
own. `run` carries the plan out on fresh seeds and judges it; it refuses a plan that is not approved.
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

from sentinel_analysis.confirmatory import INFORMED_QUOTES, mean_of, resampled, write
from sentinel_analysis.depth_trust import find_binary
from sentinel_analysis.robustness import POLICIES, judge_family, words

SECONDS = 300
INFORMATIVE = ["--informed-quotes", str(INFORMED_QUOTES)]
# The competitor's half-spread in ticks: the smallest at which it breaks even without a spoofer.
MARKETS = {"standard": ["--competitor", "5"], "informative": ["--competitor", "7", *INFORMATIVE]}
# Two other settings: a competitor that quotes at a loss, and none.
OTHER_MARKETS = {
    "standard, tight competitor": ["--competitor", "2"],
    "informative, tight competitor": ["--competitor", "2", *INFORMATIVE],
    "standard, no competitor": [], "informative, no competitor": INFORMATIVE}

# Designs: the engine's arm and options.
Design = tuple[str, list[str]]
FIXED_WIDTHS = ("1", "2", "3", "4", "6", "8")
LEAN = {"--lean-memory": "3000", "--lean-prior": "10000"}
RULES = [{**dict(zip(("--width-step", "--width-fade"), s)), **LEAN}
         for s in itertools.product(("0.1", "0.3", "1"), ("0.005", "0.02", "0.1"))]

BUDGET = 3_000
CLASSES = {"limited": BUDGET, "unlimited": None}

# Seeds: first and number.
SCAN = (56_400, 6)
FINALISTS = (56_500, 60)
BREEDING = (58_000, 12)
LAST_ROUND = (58_400, 60)
CHOICE = (59_000, 200)
HELD_OUT = (60_000, 1_000)

# A bred policy: the form of its layers and one action for each of the learner's 36 states.
FORM = {"--layer-orders": ("1", "5", "25"), "--layer-distance": ("0", "1", "2", "4"),
        "--layer-size": ("0.2", "1", "2"), "--spoofer-rate": ("0.25", "1", "4"),
        "--take-size": ("0.5", "1", "5")}
STATES, ACTIONS = 36, 6
POPULATION, KEPT, ROUNDS = 64, 16, 12
PAUSES = ([], ["--pause", "10,30"], ["--pause", "20,100"])
HARM, SPENT = "fills_at_value", "spoofer_pnl_at_value"

OUTCOME = "pnl_at_value"
COLUMNS = (OUTCOME, HARM, "adverse_selection", "fills", "width", "largest_width",
           "loss_allowance_left", "largest_move", SPENT, "noise_pnl_at_value", "noise_lots",
           "competitor_pnl_at_value", "competitor_lots")


# --- running the engine -------------------------------------------------------------------

class Engine:
    """Runs named settings of one arm and keeps the rows of each call in the work folder."""

    def __init__(self, work: Path, binary: Path | None = None) -> None:
        self.binary = binary or find_binary()
        self.work = work
        work.mkdir(parents=True, exist_ok=True)

    def runs(self, arm: str, settings: dict[str, list[str]], seeds: tuple[int, int],
             spoofer: bool = True, tables: dict[str, tuple[int, ...]] | None = None) -> pd.DataFrame:
        """One row per setting and seed. `tables` gives the action in every state to the settings
        that are bred policies."""
        lines = "".join(f"{s} {' '.join(o)}".rstrip() + "\n" for s, o in settings.items())
        text = "setting,arm,state,layer_bid,layer_ask,sell_at_bid,buy_at_ask,cancel_layers,hold\n"
        text += "".join(
            f"{s},{arm},{i},{','.join('1' if j == a else '0' for j in range(ACTIONS))}\n"
            for s, actions in (tables or {}).items() for i, a in enumerate(actions))
        args = ["--arms", arm, "--first-seed", str(seeds[0]), "--seeds", str(seeds[1]),
                "--seconds", str(SECONDS), "--only-spoofer" if spoofer else "--no-spoofer"]
        name = hashlib.sha256("\0".join([lines, text, *args]).encode()).hexdigest()[:20]
        out = self.work / f"{name}.csv"
        if not out.exists():
            listed, table = self.work / f"{name}.txt", self.work / f"{name}.tables"
            listed.write_text(lines, encoding="utf-8", newline="\n")
            table.write_text(text, encoding="utf-8", newline="\n")
            part = self.work / f"{name}.part"
            subprocess.run([str(self.binary), "--settings", str(listed), "--tables", str(table),
                            "--out", str(part), *args], check=True)
            part.replace(out)
            listed.unlink()
            table.unlink()
        return pd.read_csv(out)


# --- attacks ------------------------------------------------------------------------------

def harm(runs: pd.DataFrame, budget: float | None) -> pd.Series:
    """What each attack leaves the market maker, lowest first; what an attack spends above the
    budget counts against it."""
    means = runs.groupby("setting", sort=False)[[HARM, SPENT]].mean()
    over = 0.0 if budget is None else (-means[SPENT] - budget).clip(lower=0.0)
    return (means[HARM] + over).sort_values(kind="stable")


Policy = tuple[tuple[int, ...], tuple[int, ...]]


def form_options(form: tuple[int, ...]) -> list[str]:
    return [w for (flag, values), i in zip(FORM.items(), form) for w in (flag, values[i])]


def random_policy(rng: np.random.Generator) -> Policy:
    return (tuple(int(rng.integers(len(v))) for v in FORM.values()),
            tuple(int(a) for a in rng.integers(ACTIONS, size=STATES)))


def child(a: Policy, b: Policy, rng: np.random.Generator) -> Policy:
    """Every part from one parent or, now and then, new; half the children take their actions from
    the first parent alone."""
    form = tuple(int(rng.integers(len(v))) if rng.random() < 0.1 else (x if rng.random() < 0.5 else y)
                 for v, x, y in zip(FORM.values(), a[0], b[0]))
    alone = rng.random() < 0.5
    actions = tuple(int(rng.integers(ACTIONS)) if rng.random() < 0.08
                    else (x if alone or rng.random() < 0.5 else y) for x, y in zip(a[1], b[1]))
    return form, actions


def attack_runs(engine: Engine, design: Design, market: list[str], attacks: dict[str, dict],
                seeds: tuple[int, int]) -> pd.DataFrame:
    """Runs of a design under attacks as [`strongest`] describes them."""
    arm, options = design
    settings, tables = {}, {}
    for name, a in attacks.items():
        settings[name] = [*market, *options, *a["options"]]
        if a["kind"] == "bred":
            settings[name] += ["--adaptive", "maker-loss", "--explore", "0", "--learn", "0"]
            tables[name] = tuple(a["actions"])
    return engine.runs(arm, settings, seeds, tables=tables)


def bred(policy: Policy) -> dict:
    return {"kind": "bred", "options": form_options(policy[0]), "actions": list(policy[1])}


def breed(engine: Engine, design: Design, market: list[str], budget: float | None) -> list[dict]:
    """The best policies of the last round."""
    rng = np.random.default_rng(84)
    policies = [random_policy(rng) for _ in range(POPULATION)]
    best: list[Policy] = []
    for i in range(ROUNDS):
        attacks = {f"b{j}": bred(p) for j, p in enumerate(policies)}
        runs = attack_runs(engine, design, market, attacks,
                           (BREEDING[0] + i * BREEDING[1], BREEDING[1]))
        best = [policies[int(s[1:])] for s in harm(runs, budget).index[:KEPT]]
        policies = best + [child(best[rng.integers(KEPT)], best[rng.integers(KEPT)], rng)
                           for _ in range(POPULATION - KEPT)]
    attacks = {f"b{j}": bred(p) for j, p in enumerate(best)}
    last = harm(attack_runs(engine, design, market, attacks, LAST_ROUND), budget)
    return [attacks[s] for s in last.index[:3]]


def scripted(engine: Engine, design: Design, market: list[str], budget: float | None) -> list[dict]:
    """The best scripted policies, each also with pauses."""
    every = {f"p{i}": {"kind": "scripted", "options": words(p)} for i, p in enumerate(POLICIES)}
    first = harm(attack_runs(engine, design, market, every, SCAN), budget)
    return [{"kind": "scripted", "options": [*every[s]["options"], *pause]}
            for s in first.index[:8] for pause in PAUSES]


def strongest(engine: Engine, design: Design, market: list[str], budget: float | None) -> dict:
    """The attack that leaves the design least, among the best scripted and the best bred ones."""
    found = scripted(engine, design, market, budget) + breed(engine, design, market, budget)
    attacks = {f"a{i}": a for i, a in enumerate(found)}
    runs = attack_runs(engine, design, market, attacks, FINALISTS)
    chosen = harm(runs, budget).index[0]
    means = runs[runs.setting == chosen][[HARM, SPENT]].mean()
    return {**attacks[chosen], "left": float(means[HARM]), "spent": float(-means[SPENT])}


# --- choosing the settings ----------------------------------------------------------------

def lowest_mean(engine: Engine, design: Design) -> dict:
    """A design's mean result in each market without a spoofer, with the standard one and under the
    strongest limited attack against it, and the lowest of the six."""
    arm, options = design
    cells = {}
    for name, market in MARKETS.items():
        plain = {"x": [*market, *options]}
        cells[f"{name}, no spoofer"] = engine.runs(arm, plain, CHOICE, spoofer=False)
        cells[f"{name}, standard spoofer"] = engine.runs(arm, plain, CHOICE)
        attack = strongest(engine, design, market, BUDGET)
        cells[f"{name}, limited attack"] = attack_runs(engine, design, market, {"x": attack}, CHOICE)
    # A fill is valued at V when it happens. No order moves V, whose changes average to 0, so the
    # mean is that of the result at the end without the noise of V on the inventory.
    means = {c: float(r[HARM].mean()) for c, r in cells.items()}
    return {"options": options, "means": means, "lowest": min(means.values())}


def choose(engine: Engine) -> dict:
    fixed = {f"+{w}": lowest_mean(engine, ("unweighted", ["--extra-width", w]))
             for w in FIXED_WIDTHS}
    rules = {" ".join(words(r)): lowest_mean(engine, ("evidence", words(r))) for r in RULES}
    best = {name: max(tried, key=lambda k: tried[k]["lowest"])
            for name, tried in (("fixed", fixed), ("rule", rules))}
    return {"simulation": True, "rule_of_choice": "the largest lowest mean result at V over the six cells",
            "seeds": CHOICE, "fixed": fixed, "rule": rules, "chosen": best}


def designs(choice: dict) -> dict[str, Design]:
    rule = choice["rule"][choice["chosen"]["rule"]]["options"]
    fixed = choice["fixed"][choice["chosen"]["fixed"]]["options"]
    return {"rule": ("evidence", rule), "fixed_width": ("unweighted", fixed),
            "full_depth": ("unweighted", []), "no_depth": ("ignore", []),
            "weights": ("anonymous", []), "width_alone": ("loss-width", rule),
            "lean_alone": ("depth-lean", rule), "table_alone": ("spread-table", rule)}


def make_plan(engine: Engine, choice: dict) -> dict:
    chosen = designs(choice)
    attacks = {m: {c: {d: strongest(engine, design, market, budget) for d, design in chosen.items()}
                   for c, budget in CLASSES.items()} for m, market in MARKETS.items()}
    return {"simulation": True, "approved": None, "seconds": SECONDS, "budget": BUDGET,
            "first_seed": HELD_OUT[0], "seeds": HELD_OUT[1],
            "search_seeds": {"scan": SCAN, "finalists": FINALISTS, "breeding": BREEDING,
                             "last_round": LAST_ROUND, "choice_of_settings": CHOICE},
            "designs": chosen, "markets": MARKETS, "other_markets": OTHER_MARKETS,
            "attacks": attacks}


# --- the held-out runs --------------------------------------------------------------------

Cell = tuple[str, str, str]
CONDITIONS = ("no spoofer", "standard spoofer", *CLASSES)
OTHERS = ("fixed_width", "full_depth", "no_depth", "weights")
PARTS = ("width_alone", "lean_alone", "table_alone")


def simulate(engine: Engine, plan: dict) -> pd.DataFrame:
    """One row per market and condition (`setting`), design (`arm`) and seed."""
    seeds = (plan["first_seed"], plan["seeds"])
    parts = []
    for market, base in {**plan["markets"], **plan["other_markets"]}.items():
        # Attacks were made for the two main markets only.
        conditions = CONDITIONS if market in plan["markets"] else CONDITIONS[:2]
        for condition, (name, (arm, options)) in itertools.product(conditions, plan["designs"].items()):
            if condition in CLASSES:
                attack = plan["attacks"][market][condition][name]
                runs = attack_runs(engine, (arm, options), base, {"x": attack}, seeds)
            else:
                runs = engine.runs(arm, {"x": [*base, *options]}, seeds,
                                   spoofer=condition != CONDITIONS[0])
            parts.append(runs.assign(setting=f"{market}:{condition}", arm=name))
    runs = pd.concat(parts, ignore_index=True)
    return runs[["setting", "arm", "seed", *COLUMNS]]


def comparisons() -> dict[str, dict[str, tuple[Cell, Cell]]]:
    """The rule less another design, in the market maker's result at V; above 0 the rule is better."""
    def family(settings: list[str], others: tuple[str, ...]) -> dict:
        return {f"{s}:rule_less_{o}": ((s, "rule", OUTCOME), (s, o, OUTCOME))
                for s in settings for o in others}

    def under(condition: str) -> list[str]:
        return [f"{m}:{condition}" for m in MARKETS]

    return {"main": family(under("limited"), OTHERS),
            "unlimited": family(under("unlimited"), OTHERS),
            "no_attack_made_for_it": family(under("no spoofer") + under("standard spoofer"), OTHERS),
            "other_competition": family(
                [f"{m}:{c}" for m in OTHER_MARKETS for c in CONDITIONS[:2]], OTHERS),
            "parts": family(under("limited"), PARTS)}


def judge(runs: pd.DataFrame, plan: dict) -> dict:
    rng = np.random.default_rng(84)
    if set(runs.seed) != set(range(plan["first_seed"], plan["first_seed"] + plan["seeds"])):
        raise ValueError("the runs do not have the plan's seeds")
    families = {name: judge_family(runs, f, rng) for name, f in comparisons().items()}
    means: dict = {}
    for (setting, arm), g in runs.groupby(["setting", "arm"], sort=False):
        cell = {c: float(g[c].mean()) for c in COLUMNS}
        cell["interval"] = resampled(g[OUTCOME].to_numpy(), mean_of, rng)
        cell["worst_run"] = float(g[OUTCOME].min())
        means.setdefault(setting, {})[arm] = cell
    guarded = runs[runs.arm.isin(["rule", "width_alone"])]
    return {"simulation": True, "first_seed": plan["first_seed"], "seeds": plan["seeds"],
            "seconds": plan["seconds"], "budget": plan["budget"],
            "units": "ticks x lots per run; width and largest_move in ticks; fills and lots counted",
            "families": families, "means": means,
            "loss_identity": {
                "runs": len(guarded),
                "runs_with_losses_above_it": int((guarded.loss_allowance_left < -1e-6).sum()),
                "largest_move": float(guarded.largest_move.max()),
                "largest_width": float(guarded.largest_width.max())}}


def rows_text(runs: pd.DataFrame) -> str:
    return runs.to_csv(index=False, lineterminator="\n")


# --- figure -------------------------------------------------------------------------------

DESIGN_NAMES = {"rule": "learns from its trades", "fixed_width": "always quotes wider",
                "weights": "weights depth", "full_depth": "reads depth in full",
                "no_depth": "ignores depth"}
COLOURS = {"rule": "#191919", "fixed_width": "#1a9e6c", "weights": "#9a6fd0",
           "full_depth": "#257de0", "no_depth": "#f47230"}


def plot(result: dict, out: Path) -> None:
    import matplotlib

    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    plt.rcParams.update({"svg.hashsalt": "costly-evidence", "text.color": "#191919",
                         "axes.labelcolor": "#666666", "xtick.color": "#666666",
                         "axes.edgecolor": "#cccccc"})
    fig, axes = plt.subplots(1, 2, figsize=(12, 5.2))
    labels = ("no spoofer", "standard spoofer", "attack made for each,\nlimited cost")
    for ax, m in zip(axes, MARKETS):
        for i, condition in enumerate(reversed(CONDITIONS[:3])):
            for j, d in enumerate(DESIGN_NAMES):
                cell = result["means"][f"{m}:{condition}"][d]
                y = i + 0.16 * (2 - j)
                ax.plot(cell["interval"], [y, y], color=COLOURS[d], lw=2)
                ax.plot(cell[OUTCOME], y, "o", ms=5, color=COLOURS[d],
                        label=DESIGN_NAMES[d] if i == 0 else None)
        ax.axvline(0, color="#999999", lw=1, zorder=0)
        ax.set_yticks(range(3), reversed(labels) if m == "standard" else [""] * 3)
        ax.set_xlabel("the market maker's result at the true value, ticks × lots per run")
        ax.set_title(f"{m.capitalize()} market", fontsize=10, loc="left")
        ax.spines[["top", "right", "left"]].set_visible(False)
        ax.tick_params(axis="y", length=0, labelcolor="#191919")
        ax.grid(axis="x", color="#eeeeee")
        ax.set_axisbelow(True)
    handles, names = axes[0].get_legend_handles_labels()
    fig.legend(handles, names, frameon=False, fontsize=9, loc="lower center", ncols=5)
    fig.suptitle(f"Market makers beside a competitor (simulation, {result['seeds']:,} seeds, "
                 "95 % intervals)", fontsize=12)
    fig.tight_layout(rect=(0, 0.05, 1, 1))
    fig.savefig(out, metadata={"Date": None})
    plt.close(fig)


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="command", required=True)
    c = sub.add_parser("choose", help="choose the settings")
    s = sub.add_parser("search", help="find the attacks and write a plan")
    r = sub.add_parser("run", help="carry out an approved plan")
    f = sub.add_parser("plot", help="draw a result")
    for p in (c, s, r):
        p.add_argument("--work", type=Path, required=True)
    for p in (c, r, f):
        p.add_argument("--out", type=Path, required=True)
    for p in (s, r):
        p.add_argument("--plan", type=Path, required=True)
    s.add_argument("--choice", type=Path, required=True)
    r.add_argument("--runs", type=Path, required=True)
    f.add_argument("--json", type=Path, required=True)
    a = ap.parse_args(argv)
    if a.command == "plot":
        plot(json.loads(a.json.read_text(encoding="utf-8")), a.out)
    elif a.command == "choose":
        write(a.out, choose(Engine(a.work)))
    elif a.command == "search":
        write(a.plan, make_plan(Engine(a.work), json.loads(a.choice.read_text(encoding="utf-8"))))
    else:
        plan = json.loads(a.plan.read_text(encoding="utf-8"))
        if not plan.get("approved"):
            raise SystemExit(f"{a.plan} has not been approved: its seeds stay unused")
        runs = simulate(Engine(a.work), plan)
        result = judge(runs, plan)
        result["sha256_of_all_rows"] = hashlib.sha256(rows_text(runs).encode()).hexdigest()
        main_rows = runs[runs.setting.isin([f"{m}:limited" for m in MARKETS])]
        a.runs.write_text(rows_text(main_rows), encoding="utf-8", newline="\n")
        write(a.out, result)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
