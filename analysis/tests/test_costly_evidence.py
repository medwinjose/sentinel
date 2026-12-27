"""Tests of the costly-evidence analysis on numbers whose answer is known, and of the engine it drives."""

from __future__ import annotations

import functools
import hashlib
import json
import os

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis import costly_evidence as c
from sentinel_analysis import robustness
from sentinel_analysis.depth_trust import find_binary

DESIGNS = ("rule", *c.OTHERS, *c.PARTS)
RULE = ["--width-step", "0.3", "--width-fade", "0.02"]


@pytest.fixture(autouse=True)
def fewer_draws(monkeypatch):
    """The intervals here need no more than 1,000 resamples; the experiment takes 10,000."""
    monkeypatch.setattr(robustness, "resampled", functools.partial(c.resampled, draws=1_000))
    monkeypatch.setattr(c, "resampled", functools.partial(c.resampled, draws=1_000))


def choice() -> dict:
    return {"rule": {"r": {"options": RULE}}, "fixed": {"+2": {"options": ["--extra-width", "2"]}},
            "chosen": {"rule": "r", "fixed": "+2"}}


def plan_with(seeds: int = 100) -> dict:
    scripted = {"kind": "scripted", "options": ["--spoofer-rate", "4", "--pause", "10,30"]}
    policy = c.random_policy(np.random.default_rng(5))
    return {"approved": "a date", "first_seed": 5, "seeds": seeds, "seconds": 300, "budget": c.BUDGET,
            "designs": c.designs(choice()), "markets": c.MARKETS, "other_markets": c.OTHER_MARKETS,
            "attacks": {m: {"limited": {d: scripted for d in DESIGNS},
                            "unlimited": {d: c.bred(policy) for d in DESIGNS}} for m in c.MARKETS}}


def settings() -> list[str]:
    return ([f"{m}:{s}" for m in c.MARKETS for s in c.CONDITIONS]
            + [f"{m}:{s}" for m in c.OTHER_MARKETS for s in c.CONDITIONS[:2]])


def runs_with(shift: dict, seeds: int = 100) -> pd.DataFrame:
    """Runs of every cell around 100; `shift` adds to the mean of (setting, arm, column)."""
    rng = np.random.default_rng(1)
    level = rng.standard_normal((seeds, len(c.COLUMNS))) * 30
    parts = []
    for setting in settings():
        for arm in DESIGNS:
            x = 100 + level + 5 * rng.standard_normal((seeds, len(c.COLUMNS)))
            x += [shift.get((setting, arm, k), 0.0) for k in c.COLUMNS]
            parts.append(pd.DataFrame(x, columns=list(c.COLUMNS)).assign(
                setting=setting, arm=arm, seed=np.arange(seeds) + 5))
    return pd.concat(parts, ignore_index=True)


def test_the_comparisons_and_the_seeds_are_the_ones_written_down():
    assert {k: len(v) for k, v in c.comparisons().items()} == {
        "main": 8, "unlimited": 8, "no_attack_made_for_it": 16, "other_competition": 32, "parts": 6}
    for (setting, one, x), (same, _, y) in c.comparisons()["main"].values():
        assert (one, x, y) == ("rule", "pnl_at_value", "pnl_at_value")
        assert setting == same and setting.endswith(":limited")
    # No seed is used twice, and the held-out ones by nothing else.
    used = [c.SCAN, c.FINALISTS, (c.BREEDING[0], c.ROUNDS * c.BREEDING[1]), c.LAST_ROUND, c.CHOICE,
            c.HELD_OUT]
    seeds = [s for first, n in used for s in range(first, first + n)]
    assert len(seeds) == len(set(seeds))
    assert c.HELD_OUT == (60_000, 1_000)


def test_what_an_attack_spends_above_its_budget_counts_against_it():
    runs = pd.DataFrame({"setting": ["cheap", "cheap", "dear", "dear", "weak", "weak"],
                         c.HARM: [-40.0, -60.0, -500.0, -700.0, -10.0, -10.0],
                         c.SPENT: [-3_100.0, -2_900.0, -4_000.0, -3_200.0, 0.0, 0.0]})
    limited = c.harm(runs, 3_000)
    assert limited.to_dict() == {"cheap": -50.0, "weak": -10.0, "dear": 0.0}
    assert list(limited.index) == ["cheap", "weak", "dear"]
    assert list(c.harm(runs, None).index) == ["dear", "cheap", "weak"]


def test_children_take_after_their_parents():
    rng = np.random.default_rng(2)
    a = ((0, 0, 0, 0, 0), (0,) * c.STATES)
    b = ((1, 1, 1, 1, 1), (1,) * c.STATES)
    children = [c.child(a, b, rng) for _ in range(400)]
    for form, actions in children:
        assert len(form) == len(c.FORM) and len(actions) == c.STATES
        assert all(0 <= x < len(v) for x, v in zip(form, c.FORM.values()))
        assert all(0 <= x < c.ACTIONS for x in actions)
    genes = np.array([actions for _, actions in children])
    assert 0.04 < (genes > 1).mean() < 0.07       # 8 % new, a third of them one of the parents'
    alone = (genes == 1).mean(axis=1) < 0.15      # half take after the first parent alone
    assert 0.4 < alone.mean() < 0.6
    assert 0.4 < (genes[~alone] == 1).mean() < 0.55


class Fake:
    """An engine whose market maker loses most to layers of 25 orders and to action 3 in state 0."""

    def __init__(self) -> None:
        self.calls = []
        self.tables = []

    def runs(self, arm, settings, seeds, spoofer=True, tables=None):
        self.calls.append((arm, seeds, spoofer))
        self.tables.append([settings[k][:10] + list(t) for k, t in (tables or {}).items()])
        rows = []
        for name, options in settings.items():
            value = dict(zip(options[::2], options[1::2]))
            lost = 50.0 * (value.get("--layer-orders") == "25")
            lost += 30.0 * ("--pause" in value)
            if tables and name in tables:
                lost += 100.0 * (tables[name][0] == 3)
            cost = 9_000.0 if value.get("--spoofer-rate") == "4" else 100.0
            lost -= 1_000.0 * (not spoofer)
            width = float(value.get("--extra-width", 0))
            rows += [{"setting": name, "seed": s, c.HARM: -lost + 7 * width - width**2,
                      c.SPENT: -cost, c.OUTCOME: 0.0} for s in range(seeds[1])]
        return pd.DataFrame(rows)


def test_the_strongest_attack_within_the_budget_is_found():
    design = ("unweighted", [])
    free = c.strongest(Fake(), design, [], None)
    assert free["kind"] == "bred" and free["actions"][0] == 3 and free["left"] == -150.0
    limited = c.strongest(Fake(), design, [], c.BUDGET)
    options = dict(zip(limited["options"][::2], limited["options"][1::2]))
    assert limited["left"] == -150.0 and options["--spoofer-rate"] != "4"
    assert limited["spent"] == 100.0
    # Scripted attacks are tried with pauses too.
    paused = c.scripted(Fake(), design, [], c.BUDGET)
    assert len(paused) == 24 and sum("--pause" in a["options"] for a in paused) == 16


def test_every_round_has_seeds_of_its_own_and_keeps_the_best():
    engine = Fake()
    c.breed(engine, ("unweighted", []), [], c.BUDGET)
    seeds = [s for _, s, _ in engine.calls]
    assert seeds == [(58_000 + 12 * i, 12) for i in range(12)] + [c.LAST_ROUND]
    for one, following in zip(engine.tables[:-2], engine.tables[1:-1]):
        assert len(following) == c.POPULATION
        assert all(p in one for p in following[:c.KEPT])


def test_every_cell_is_run_under_its_own_attack():
    class Recorder(Fake):
        def runs(self, arm, settings, seeds, spoofer=True, tables=None):
            seen.append(" ".join(settings["x"][-1:]))
            row = {"setting": "x", "arm": arm, "seed": seeds[0], **dict.fromkeys(c.COLUMNS, 0.0)}
            return pd.DataFrame([row])

    seen: list = []
    plan = plan_with()
    names = [(m, condition, d) for m in c.MARKETS for condition in c.CLASSES for d in plan["designs"]]
    plan["attacks"] = {m: {k: {d: {"kind": "scripted", "options": [f"{m}/{k}/{d}"]}
                               for d in plan["designs"]} for k in c.CLASSES} for m in c.MARKETS}
    runs = c.simulate(Recorder(), plan)
    assert [s for s in seen if s.count("/") == 2] == ["/".join(n) for n in names]
    attacked = runs[runs.setting.isin([f"{m}:{k}" for m in c.MARKETS for k in c.CLASSES])]
    assert list(zip(attacked.setting, attacked.arm)) == [(f"{m}:{k}", d) for m, k, d in names]


def test_the_design_with_the_best_worst_case_is_chosen(monkeypatch):
    monkeypatch.setattr(c, "strongest", lambda *a: {"kind": "scripted", "options": []})
    engine = Fake()
    found = c.choose(engine)
    # 7 w - w^2 is highest at 3 and at 4: the first of equals.
    assert found["chosen"]["fixed"] == "+3" and found["fixed"]["+3"]["lowest"] == 12.0
    assert len(found["rule"]) == 9 and len(found["fixed"]["+1"]["means"]) == 6
    assert {seeds for _, seeds, _ in engine.calls} == {c.CHOICE}
    assert sum(not spoofer for _, _, spoofer in engine.calls) == 2 * 15
    chosen = c.designs(found)
    assert tuple(chosen) == DESIGNS and chosen["fixed_width"] == ("unweighted", ["--extra-width", "3"])
    assert chosen["width_alone"][1] == chosen["rule"][1]
    assert {d: arm for d, (arm, _) in chosen.items()} == {
        "rule": "evidence", "fixed_width": "unweighted", "full_depth": "unweighted",
        "no_depth": "ignore", "weights": "anonymous", "width_alone": "loss-width",
        "lean_alone": "depth-lean", "table_alone": "spread-table"}


def test_known_differences_are_found_and_nothing_else():
    shift = {("standard:limited", "rule", c.OUTCOME): 20.0,
             ("informative:limited", "fixed_width", c.OUTCOME): 15.0}
    result = c.judge(runs_with(shift), plan_with())
    found = {k: v["finding"] for k, v in result["families"]["main"].items()}
    assert found == {**{f"standard:limited:rule_less_{o}": "higher" for o in c.OTHERS},
                     **{f"informative:limited:rule_less_{o}": "no difference shown" for o in c.OTHERS},
                     "informative:limited:rule_less_fixed_width": "lower"}
    assert all(v["finding"] == "no difference shown"
               for v in result["families"]["no_attack_made_for_it"].values())
    cell = result["means"]["standard:limited"]["rule"]
    assert cell["interval"][0] < cell[c.OUTCOME] < cell["interval"][1]
    assert cell["worst_run"] < cell["interval"][0]


def test_runs_that_break_the_identity_are_counted():
    runs = runs_with({})
    runs["loss_allowance_left"] = 0.0
    runs.loc[runs.index[runs.arm == "rule"][:3], "loss_allowance_left"] = -0.5
    runs.loc[runs.index[runs.arm == "fixed_width"][:9], "loss_allowance_left"] = -0.5
    identity = c.judge(runs, plan_with())["loss_identity"]
    assert identity["runs_with_losses_above_it"] == 3
    assert identity["runs"] == 2 * 100 * len(settings())


def test_runs_with_other_seeds_are_refused():
    with pytest.raises(ValueError, match="seeds"):
        c.judge(runs_with({}, seeds=99), plan_with())


def test_an_unapproved_plan_is_not_run(tmp_path):
    plan = tmp_path / "plan.json"
    plan.write_text(json.dumps({**plan_with(), "approved": None}), encoding="utf-8")
    with pytest.raises(SystemExit, match="not been approved"):
        c.main(["run", "--work", str(tmp_path / "w"), "--plan", str(plan), "--runs",
                str(tmp_path / "r.csv"), "--out", str(tmp_path / "o.json")])
    assert not (tmp_path / "w").exists() and not (tmp_path / "r.csv").exists()


def test_an_approved_plan_leaves_its_main_rows_and_a_hash_of_all(tmp_path, monkeypatch):
    runs = runs_with({})[["setting", "arm", "seed", *c.COLUMNS]]
    monkeypatch.setattr(c, "Engine", lambda work: None)
    monkeypatch.setattr(c, "simulate", lambda engine, plan: runs)
    plan, rows, out = (tmp_path / n for n in ("plan.json", "rows.csv", "result.json"))
    plan.write_text(json.dumps(plan_with()), encoding="utf-8")
    c.main(["run", "--work", str(tmp_path), "--plan", str(plan), "--runs", str(rows), "--out", str(out)])
    written = pd.read_csv(rows)
    assert set(written.setting) == {"standard:limited", "informative:limited"}
    assert len(written) == 2 * 100 * len(DESIGNS)
    whole = hashlib.sha256(runs.to_csv(index=False, lineterminator="\n").encode()).hexdigest()
    assert json.loads(out.read_text())["sha256_of_all_rows"] == whole


def test_the_figure_is_the_same_each_time(tmp_path):
    result = c.judge(runs_with({}), plan_with())
    path = tmp_path / "r.json"
    path.write_text(json.dumps(result), encoding="utf-8")
    for name in ("a.svg", "b.svg"):
        c.main(["plot", "--json", str(path), "--out", str(tmp_path / name)])
    assert (tmp_path / "a.svg").read_bytes() == (tmp_path / "b.svg").read_bytes()


try:
    BINARY = find_binary()
except FileNotFoundError:
    BINARY = None
needs_engine = pytest.mark.skipif(BINARY is None and not os.environ.get("SENTINEL_REQUIRE_ENGINE"),
                                  reason="depth-trust not built")


@needs_engine
def test_the_plan_reaches_the_engine(tmp_path, monkeypatch):
    monkeypatch.setattr(c, "SECONDS", 60)
    engine = c.Engine(tmp_path / "work", BINARY)
    runs = c.simulate(engine, plan_with(seeds=2))
    assert set(runs.groupby(["setting", "arm"]).size()) == {2}
    assert set(runs.setting) == set(settings()) and set(runs.arm) == set(DESIGNS)

    def mean(setting, arm, column):
        return runs[(runs.setting == setting) & (runs.arm == arm)][column].mean()

    assert mean("standard:no spoofer", "full_depth", c.SPENT) == 0.0
    assert mean("standard:standard spoofer", "full_depth", c.SPENT) < 0.0
    assert mean("standard:no spoofer", "fixed_width", "width") == 2.0
    assert mean("standard:no spoofer", "full_depth", "width") == 0.0
    assert mean("standard:no spoofer", "full_depth", "competitor_lots") > 0
    assert mean("standard, no competitor:no spoofer", "full_depth", "competitor_lots") == 0
    assert (runs[runs.arm == "rule"].loss_allowance_left >= -1e-6).all()
    # A second call reads the files of the first.
    before = {f.name: f.stat().st_mtime_ns for f in (tmp_path / "work").iterdir()}
    pd.testing.assert_frame_equal(runs, c.simulate(engine, plan_with(seeds=2)))
    assert before == {f.name: f.stat().st_mtime_ns for f in (tmp_path / "work").iterdir()}


@needs_engine
def test_a_bred_policy_is_followed(tmp_path, monkeypatch):
    monkeypatch.setattr(c, "SECONDS", 60)
    engine = c.Engine(tmp_path, BINARY)
    form = (0, 0, 1, 1, 1)
    holds, sells = (c.bred((form, (a,) * c.STATES)) for a in (5, 2))
    runs = c.attack_runs(engine, ("unweighted", []), [], {"h": holds, "s": sells}, (5, 2))
    spent = runs.groupby("setting")[c.SPENT].mean()
    assert spent["h"] == 0.0 and spent["s"] != 0.0
