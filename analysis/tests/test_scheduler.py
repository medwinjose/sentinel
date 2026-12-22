"""Python functions as jobs of the experiment scheduler."""

import json
import os
from pathlib import Path

import numpy as np
import pytest

from sentinel_analysis import scheduler
from sentinel_analysis.empirical import simulated_moments as sm

REPO = Path(__file__).resolve().parents[2]
SM = "sentinel_analysis.empirical.simulated_moments:run_seeds"


def _missing() -> bool:
    try:
        scheduler.binary()
    except FileNotFoundError:
        return True
    return False


# CI sets SENTINEL_REQUIRE_ENGINE=1, so there a missing program is an error.
needs_binary = pytest.mark.skipif(
    _missing() and os.environ.get("SENTINEL_REQUIRE_ENGINE") != "1",
    reason="build engine/crates/jobs first",
)


def test_results_survive_their_encoding():
    a = np.array([[0.1, float("nan")], [-0.0, 1e300]])
    assert scheduler.decode(scheduler.encode(a)).tobytes() == a.tobytes()
    v = {"b": [1, 0.1, None, "x\n"], "a": True}
    assert scheduler.decode(scheduler.encode(v)) == v
    assert scheduler.encode({"b": 1, "a": 2}) == scheduler.encode({"a": 2, "b": 1})


def test_a_description_is_one_item_a_line():
    d = scheduler.describe("python", ["a b", "x\ny\\n"], {"B": "2", "A": "1"})
    assert d == b"run python\narg a b\narg x\\ny\\\\n\nenv A=1\nenv B=2\n"


def test_every_way_comes_first_and_last_in_turn():
    orders = scheduler._rotations(["a", "b", "c", "d"], 4)
    assert all(sorted(o) == ["a", "b", "c", "d"] for o in orders)
    assert len({o[0] for o in orders}) >= 2 and len({o[-1] for o in orders}) >= 2


@needs_binary
def test_map_gives_what_the_functions_give(tmp_path):
    s = scheduler.Scheduler(tmp_path, workers=2, cpus=2, repeat=0.5)
    assert s.map("math:hypot", [[3, 4], [5, 12]]) == [5.0, 13.0]
    got = s.map("numpy:arange", [[n] for n in range(5)])
    assert [g.tolist() for g in got] == [list(range(n)) for n in range(5)]
    with pytest.raises(RuntimeError, match="1 of 2 jobs failed"):
        s.map("math:sqrt", [[4], [-1]])
    # The same calls again: every job is taken from the log.
    started = (tmp_path / "log-1002").read_text().count("started")
    assert started >= 5
    again = scheduler.Scheduler(tmp_path, workers=2, cpus=2, repeat=0.5)
    assert again.map("math:hypot", [[3, 4], [5, 12]]) == [5.0, 13.0]
    assert [g.tolist() for g in again.map("numpy:arange", [[n] for n in range(5)])] == [
        g.tolist() for g in got
    ]
    assert (tmp_path / "log-1002").read_text().count("started") == started


@needs_binary
def test_a_damaged_result_is_noticed(tmp_path):
    s = scheduler.Scheduler(tmp_path, workers=1)
    s.map("math:hypot", [[3, 4]])
    digest = (tmp_path / "out-1001").read_text().split()[2]
    (tmp_path / "store" / "files" / digest).write_bytes(b"6.0")
    with pytest.raises(OSError, match="does not hold"):
        s.results()


@needs_binary
def test_simulation_runs_equal_those_of_this_process(tmp_path):
    pytest.importorskip("scipy")
    values = sm.start_values(REPO)
    jobs = [[[1, 2], 3_000, sm.PRESET, values], [[3], 3_000, sm.PRESET, values]]
    try:
        here = [sm.run_seeds(*j) for j in jobs]
    except OSError:
        pytest.skip("build the engine library first")
    there = scheduler.Scheduler(tmp_path, workers=2).map(SM, json.loads(json.dumps(jobs)))
    for a, b in zip(here, there):
        assert a.dtype == b.dtype and a.tobytes() == b.tobytes()
