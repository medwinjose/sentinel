"""Tests of the robustness analysis on numbers whose answer is known, and of the engine it drives."""

from __future__ import annotations

import functools
import itertools
import json
import os

import numpy as np
import pandas as pd
import pytest

from sentinel_analysis import robustness as r
from sentinel_analysis.depth_trust import find_binary

COLUMNS = list(r.KEPT)


@pytest.fixture(autouse=True)
def fewer_draws(monkeypatch):
    """The intervals here need no more than 1,000 resamples; the experiment takes 10,000."""
    monkeypatch.setattr(r, "resampled", functools.partial(r.resampled, draws=1_000))


def plan_with(policy: int = 7, form: int = 3, seeds: int = 200) -> dict:
    return {"first_seed": 5, "seeds": seeds, "seconds": 300, "approved": "a date",
            "attacks": {m: {a: {aim: {"policy": r.POLICIES[policy]} for aim in (*r.AIMS, r.BOUNDED)}
                            for a in r.ARMS} for m in r.MARKETS},
            "learners": {m: {**{w: {a: {"form": r.FORMS[form]} for a in r.ARMS} for w in r.REWARDS},
                             "harm": {a: {"form": r.FORMS[form], "reward": "profit"}
                                      for a in r.ARMS}} for m in r.MARKETS},
            "strongest": {m: {a: "learner" for a in r.ARMS} for m in r.MARKETS}}


def cells() -> set[tuple[str, str]]:
    """Every setting and arm of the held-out runs."""
    out = set()
    for m in r.MARKETS:
        out |= {(f"{m}:{s}", a) for s in r.settings_of(m) for a in r.THREE}
        for a in r.ARMS:
            out |= {(f"{m}:no_spoofer", a), (r.attack_name(m, "harm", "anonymous"), a)}
            out |= {(r.attack_name(m, aim, a), a) for aim in (*r.AIMS, r.BOUNDED)}
            out |= {(r.learner_name(m, w, a), a) for w in (*r.REWARDS, "harm")}
            out.add((r.strongest_name(m, a), a))
    return out


def runs_with(shift: dict, seeds: int = 200) -> pd.DataFrame:
    """Runs of every cell around 100; `shift` adds to the mean of (setting, arm, column)."""
    rng = np.random.default_rng(1)
    level = rng.standard_normal((seeds, len(COLUMNS))) * 30
    parts = []
    for setting, arm in sorted(cells()):
        x = 100 + level + 5 * rng.standard_normal((seeds, len(COLUMNS)))
        x += [shift.get((setting, arm, c), 0.0) for c in COLUMNS]
        parts.append(pd.DataFrame(x, columns=COLUMNS).assign(
            setting=setting, arm=arm, seed=np.arange(seeds) + 5))
    return pd.concat(parts, ignore_index=True)


def test_the_plan_is_the_one_written_down():
    assert len(r.POLICIES) == 384 and len(r.FORMS) == 16
    assert len({json.dumps(p) for p in r.POLICIES}) == 384
    assert (len(r.settings_of("standard")), len(r.settings_of("informative"))) == (27, 29)
    assert {k: len(v) for k, v in r.comparisons().items()} == {
        "main": 4, "strongest": 4, "standard_effort": 4, "second": 8, "learner_less_search": 20, "settings": 112}
    small = [p for p in r.POLICIES if r.of_standard_effort(p)]
    assert len(small) == 192
    assert {p["--layer-size"] for p in small} == {"0.25", "0.5", "1"}
    assert {p["--spoofer-rate"] for p in small} == {"0.25", "1"}
    # As many short-lived informed orders at rest as in the market itself: rate times life.
    for options in r.SHORT_LIVED.values():
        assert float(options[1]) * float(options[3]) == pytest.approx(3.59 * 5)
    # No seed of the search is judged again, and none of an earlier experiment is used.
    ranges = [range(a, a + n) for a, n in (r.FIRST, r.SECOND, r.TRAINING, r.CHOICE, r.HELD_OUT)]
    seeds = [s for x in ranges for s in x]
    assert len(seeds) == len(set(seeds)) and min(seeds) >= 40_000


def test_every_comparison_reads_cells_that_are_run():
    known = cells()
    for family in r.comparisons().values():
        for one, other in family.values():
            assert one[:2] in known and other[:2] in known and one[2] == other[2]
    main = r.comparisons()["main"]["standard:own_attack:weights_less_no_depth"]
    # Each way of reading depth faces the attack made for it.
    assert main == (("standard:attack:harm:anonymous", "anonymous", "adverse_selection"),
                    ("standard:attack:harm:ignore", "ignore", "adverse_selection"))
    same = r.comparisons()["second"]["informative:attack_on_weights:weights_less_full_depth"]
    small = r.comparisons()["standard_effort"]["standard:own_attack:weights_less_full_depth"]
    assert [c[0] for c in small] == ["standard:attack:harm_at_standard_effort:anonymous",
                                     "standard:attack:harm_at_standard_effort:unweighted"]
    top = r.comparisons()["strongest"]["informative:strongest_attack:weights_less_no_depth"]
    assert top == (("informative:strongest:anonymous", "anonymous", "adverse_selection"),
                   ("informative:strongest:ignore", "ignore", "adverse_selection"))
    assert same == (("informative:attack:harm:anonymous", "anonymous", "adverse_selection"),
                    ("informative:attack:harm:anonymous", "unweighted", "adverse_selection"))


def test_best_takes_the_highest_mean_and_the_first_of_a_tie():
    runs = pd.DataFrame({"setting": ["b", "a", "c", "b", "a", "c"], "x": [1, 3, 9, 5, 3, -9.0]})
    assert r.best(runs, "x", 2) == ["b", "a"]  # both 3, b listed first; c is 0
    assert r.best(runs, "x", 5) == ["b", "a", "c"]


def test_judge_finds_what_was_put_in():
    harm, moved = "adverse_selection", "quote_displacement"
    shift = {("standard:attack:harm:ignore", "ignore", harm): 10.0,
             ("standard:attack:harm:unweighted", "unweighted", harm): -10.0,
             ("informative:learner:displacement:owner", "owner", moved): -10.0,
             ("informative:orders_live_1_s", "anonymous", harm): 10.0,
             ("standard:attack:profit:ignore", "ignore", "spoofer_pnl"): -500.0,
             ("standard:learner:profit:ignore", "ignore", "spoofer_pnl_at_value"): -700.0}
    runs = runs_with(shift)
    # The order of the rows does not matter.
    out = r.judge(runs.sample(frac=1, random_state=3), plan_with())
    main = out["families"]["main"]
    assert main["standard:own_attack:weights_less_no_depth"]["finding"] == "lower"
    assert main["standard:own_attack:weights_less_full_depth"]["finding"] == "higher"
    assert main["informative:own_attack:weights_less_no_depth"]["finding"] == "no difference shown"
    learners = out["families"]["learner_less_search"]
    assert [n for n, x in learners.items() if x["finding"] == "lower"] == [
        "informative:displacement:owner"]
    assert learners["standard:profit:ignore"]["finding"] == "higher"  # than an attack that pays less
    assert out["settings_found"]["informative:weights_less_no_depth"] == {
        "lower": 0, "higher": 1, "no difference shown": 28}
    at_mid = out["spoofer_profit"]["standard:attack:ignore"]["at_the_mid"]
    assert at_mid["mean"] == pytest.approx(-400, abs=8) and at_mid["share_of_runs_above_0"] == 0.0
    learner = out["spoofer_profit"]["standard:learner:ignore"]
    assert learner["at_the_mid"]["mean"] == pytest.approx(100, abs=8)
    assert learner["at_the_value"]["mean"] == pytest.approx(-600, abs=8)
    d = r.cell(runs, ("standard:attack:harm:anonymous", "anonymous", harm)) - r.cell(
        runs, ("standard:attack:harm:ignore", "ignore", harm))
    got = main["standard:own_attack:weights_less_no_depth"]
    assert got["mean"] == pytest.approx(d.mean()) and got["seeds_lower"] == (d < 0).sum()
    assert got["interval"][0] < got["mean"] < got["interval"][1]


def test_a_family_is_corrected_as_a_whole():
    """A difference with p near 0.02 is found alone and not among 112."""
    n = 400
    rng = np.random.default_rng(4)
    x = rng.standard_normal(n)
    x = (x - x.mean()) / x.std(ddof=1) + 2.35 / np.sqrt(n)
    runs = pd.concat([pd.DataFrame({"setting": s, "arm": "a", "seed": np.arange(n), "v": v})
                      for s, v in (("one", x), ("two", np.zeros(n)),
                                   ("three", rng.standard_normal(n)))])
    pair = (("one", "a", "v"), ("two", "a", "v"))
    alone = r.judge_family(runs, {"it": pair}, np.random.default_rng(1))
    assert alone["it"]["p"] == pytest.approx(0.019, abs=0.002)
    assert alone["it"]["finding"] == "higher"
    many = {"it": pair, **{f"n{i}": (("three", "a", "v"), ("two", "a", "v")) for i in range(5)}}
    assert r.judge_family(runs, many, np.random.default_rng(1))["it"][
        "finding"] == "no difference shown"
    # The same the other way round.
    back = r.judge_family(runs, {"it": pair[::-1]}, np.random.default_rng(1))
    assert back["it"]["finding"] == "lower"
    assert r.judge_family(runs, {**many, "it": pair[::-1]}, np.random.default_rng(1))["it"][
        "finding"] == "no difference shown"
    # A difference that is always 0 is none, and does not break the test.
    same = r.judge_family(runs, {"same": (pair[1], pair[1])}, np.random.default_rng(1))["same"]
    assert (same["mean"], same["finding"]) == (0.0, "no difference shown")


def test_missing_or_double_seeds_are_refused():
    runs = runs_with({}, seeds=20)
    plan = plan_with(seeds=20)
    r.judge(runs, plan)
    first = (runs.setting == "standard:attack:harm:ignore") & (runs.seed == 7)
    with pytest.raises(ValueError, match="not the same seeds"):
        r.judge(runs[~first], plan)
    with pytest.raises(ValueError, match="each seed once"):
        r.judge(pd.concat([runs, runs[first]]), plan)
    with pytest.raises(ValueError, match="plan's seeds"):
        r.judge(runs, {**plan, "first_seed": 6})


def test_the_rows_kept_are_those_the_main_comparisons_read():
    runs = runs_with({}, seeds=3)
    kept = r.in_families(runs, ("main", "strongest", "standard_effort", "second"))
    # Per market: three own harm attacks, three strongest and three of standard effort, the one on the weights on two
    # others, three to displace.
    assert len(kept) == 2 * 14 * 3
    again = pd.read_csv(pd.io.common.StringIO(r.rows_text(kept)))
    assert list(again.columns) == ["setting", "seed", "arm", *COLUMNS]


def test_an_unapproved_plan_does_not_run(tmp_path):
    plan = tmp_path / "plan.json"
    plan.write_text(json.dumps({**plan_with(), "approved": None}))
    with pytest.raises(SystemExit, match="not been approved"):
        r.main(["run", "--work", str(tmp_path / "w"), "--plan", str(plan), "--tables", "t",
                "--runs", "r", "--out", "o"])


def test_the_figure_is_the_same_each_time(tmp_path):
    result = r.judge(runs_with({}), plan_with())
    for name in ("a.svg", "b.svg"):
        r.plot(result, tmp_path / name)
    assert (tmp_path / "a.svg").read_bytes() == (tmp_path / "b.svg").read_bytes()


# --- with the engine ----------------------------------------------------------------------

def binary():
    try:
        return find_binary()
    except FileNotFoundError:
        if os.environ.get("SENTINEL_REQUIRE_ENGINE"):
            raise
        pytest.skip("depth-trust is not built")


def test_a_piece_is_kept_only_for_the_same_call(tmp_path):
    engine = r.Engine(tmp_path, binary())
    calls = []
    real = r.subprocess.run

    def counted(*a, **k):
        calls.append(a)
        return real(*a, **k)

    r.subprocess.run = counted
    try:
        one = engine.runs("x", {"a": ["--psi", "1"]}, ["ignore"], (900, 2))
        again = engine.runs("x", {"a": ["--psi", "1"]}, ["ignore"], (900, 2))
        assert len(calls) == 1
        pd.testing.assert_frame_equal(one, again)
        other = engine.runs("x", {"a": ["--psi", "1"]}, ["ignore"], (901, 2))
        assert len(calls) == 2 and set(other.seed) == {901, 902}
    finally:
        r.subprocess.run = real


def test_search_and_run_from_end_to_end(tmp_path, monkeypatch):
    """Everything but the numbers of seeds, policies and forms is as in the experiment."""
    binary()
    monkeypatch.setattr(r, "SECONDS", 40)
    monkeypatch.setattr(r, "POLICIES", r.POLICIES[::97])
    monkeypatch.setattr(r, "FORMS", r.FORMS[3::8])
    monkeypatch.setattr(r, "KEPT_PER_AIM", 2)
    for name, seeds in (("FIRST", (900, 2)), ("SECOND", (910, 2)), ("TRAINING", (920, 2)),
                        ("CHOICE", (930, 2)), ("HELD_OUT", (950, 3))):
        monkeypatch.setattr(r, name, seeds)
    plan, tables = tmp_path / "plan.json", tmp_path / "tables.csv"
    work = ["--work", str(tmp_path / "w"), "--plan", str(plan), "--tables", str(tables)]
    r.main(["search", *work])
    p = json.loads(plan.read_text())
    assert p["approved"] is None
    learned = pd.read_csv(tables)
    assert learned.setting.nunique() == 40
    one = p["attacks"]["informative"]["owner"]["harm"]
    for m in r.MARKETS:
        for arm in r.ARMS:
            assert r.of_standard_effort(p["attacks"][m][arm][r.BOUNDED]["policy"])
    # The table kept for each learner is that of its chosen form.
    chosen = set()
    for m, reward, arm in itertools.product(r.MARKETS, r.REWARDS, r.ARMS):
        of_form = pd.read_csv(tmp_path / "w" / f"tables-{m}-{reward}.csv")
        form = f"f{r.FORMS.index(p['learners'][m][reward][arm]['form'])}"
        chosen.add(form)
        want = of_form[(of_form.setting == form) & (of_form.arm == arm)]
        got = learned[learned.setting == r.learner_name(m, reward, arm)]
        assert (got.drop(columns="setting").to_numpy() == want.drop(
            columns="setting").to_numpy()).all()
    assert len(chosen) > 1
    # The most harmful learner is the worst of both rewards, the strongest attack the worst of all,
    # and what is run for it is that attack.
    for m, arm in itertools.product(r.MARKETS, r.ARMS):
        harm = {}
        for reward in r.REWARDS:
            [name] = (tmp_path / "w").glob(f"choice-{m}-{reward}-*.csv")
            runs = pd.read_csv(name)
            for form, g in runs[runs.arm == arm].groupby("setting"):
                harm[reward, form] = g.adverse_selection.mean()
        found = p["learners"][m]["harm"][arm]
        key = found["reward"], f"f{r.FORMS.index(found['form'])}"
        assert harm[key] == max(harm.values()) == pytest.approx(found["mean"], rel=1e-4)
        scripted = p["attacks"][m][arm]["harm"]["mean"]
        assert p["strongest"][m][arm] == ("learner" if found["mean"] > scripted else "attack")
    assert {w for m in p["strongest"].values() for w in m.values()} == {"learner", "attack"}
    # The mean on record is that of the policy itself in its market.
    check = r.Engine(tmp_path / "c").runs(
        "c", {"a": [*r.MARKETS["informative"], *r.words(one["policy"])]}, ["owner"], (910, 2))
    assert check.adverse_selection.mean() == pytest.approx(one["mean"], rel=1e-5)
    p["approved"] = "in a test"
    plan.write_text(json.dumps(p))
    runs, out = tmp_path / "runs.csv", tmp_path / "out.json"
    r.main(["run", *work, "--runs", str(runs), "--out", str(out)])
    result = json.loads(out.read_text())
    assert [len(f) for f in result["families"].values()] == [4, 4, 4, 8, 20, 112]
    assert set(result["means"]) == {s for s, _ in cells()}
    for m, arm in itertools.product(r.MARKETS, r.ARMS):
        name = (r.learner_name if p["strongest"][m][arm] == "learner" else r.attack_name)(
            m, "harm", arm)
        assert result["means"][r.strongest_name(m, arm)][arm] == result["means"][name][arm]
    # The learner plays the table of its chosen form: with that table called directly it does the
    # same, untrained it does something else. The result file is rounded, hence the tolerance.
    m, arm = "standard", "anonymous"
    learner = p["learners"][m]["profit"][arm]
    bare = r.Engine(tmp_path / "c").runs(
        "bare", {"a": ["--adaptive", "profit", *r.words(learner["form"]), *r.FROZEN]}, [arm],
        (950, 3))
    got = result["means"][r.learner_name(m, "profit", arm)][arm]["spoofer_pnl"]
    assert bare.spoofer_pnl.mean() != pytest.approx(got, rel=1e-3)
    trained = pd.read_csv(tmp_path / "w" / "tables-standard-profit.csv", dtype=str)
    form = f"f{r.FORMS.index(learner['form'])}"
    own = trained[(trained.setting == form) & (trained.arm == arm)].assign(setting="own")
    own.to_csv(tmp_path / "own.csv", index=False, lineterminator="\n")
    played = r.Engine(tmp_path / "c").runs(
        "own", {"own": ["--adaptive", "profit", *r.words(learner["form"]), *r.FROZEN]}, [arm],
        (950, 3), ["--only-spoofer", "--tables", str(tmp_path / "own.csv")])
    assert played.spoofer_pnl.mean() == pytest.approx(got, rel=1e-3)
    # The plan names its tables: with others it does not run.
    tables.write_text(tables.read_text().replace(",anonymous,", ",owner,"))
    with pytest.raises(SystemExit, match="not the tables"):
        r.main(["run", *work, "--runs", str(runs), "--out", str(out)])


def test_a_finding_needs_the_interval_too(monkeypatch):
    runs = pd.concat([pd.DataFrame({"setting": s, "arm": "a", "seed": np.arange(50), "v": v})
                      for s, v in (("one", np.arange(50.0) - 100), ("two", np.zeros(50)))])
    family = {"it": (("one", "a", "v"), ("two", "a", "v"))}
    rng = np.random.default_rng(1)
    assert r.judge_family(runs, family, rng)["it"]["finding"] == "lower"
    monkeypatch.setattr(r, "resampled", lambda d, f, g: [-90.0, 1.0])
    assert r.judge_family(runs, family, rng)["it"]["finding"] == "no difference shown"
