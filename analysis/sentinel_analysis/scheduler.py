"""Runs Python functions as jobs of the experiment scheduler.

``Scheduler.map`` does what a process pool's ``map`` does, on a replicated
job table (``engine/crates/jobs``, docs/scheduler.md): a worker, the leading
node or this process may die and the campaign goes on; a share of the jobs can
be given to two workers that must agree. Every job is a process of its own,
so it suits jobs of seconds and more.

A job is a function named ``module:function`` with arguments that JSON can
hold. It must give the same result every time it runs. An array comes back as
an array, anything else as JSON gives it back. A long job keeps its state in
the folder ``checkpoint`` and goes on from what it finds there.

    python -m sentinel_analysis.scheduler compare --work DIR

measures the scheduler against a process pool and against the same processes
started by hand.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import importlib
import io
import json
import os
import platform
import statistics
import subprocess
import sys
import time
from concurrent.futures import ProcessPoolExecutor, ThreadPoolExecutor
from pathlib import Path

import numpy as np

EXE = ".exe" if os.name == "nt" else ""
NPY = b"\x93NUMPY"


def binary(name: str = "sentinel-jobs") -> Path:
    """The program in ``SENTINEL_JOBS_BIN`` (a folder) or in engine/target."""
    env = os.environ.get("SENTINEL_JOBS_BIN")
    target = Path(__file__).resolve().parents[2] / "engine" / "target"
    folders = [Path(env)] if env else [target / "release", target / "debug"]
    for folder in folders:
        if (folder / (name + EXE)).is_file():
            return folder / (name + EXE)
    raise FileNotFoundError(
        f"{name} not found; build it with `cargo build --release -p sentinel-jobs` in engine/"
    )


def encode(value) -> bytes:
    if isinstance(value, np.ndarray):
        out = io.BytesIO()
        np.save(out, value, allow_pickle=False)
        return out.getvalue()
    return json.dumps(value, sort_keys=True).encode()


def decode(data: bytes):
    if data.startswith(NPY):
        return np.load(io.BytesIO(data), allow_pickle=False)
    return json.loads(data)


def call(function: str, arguments: str) -> bytes:
    module, name = function.split(":")
    # The result alone goes to standard output.
    with contextlib.redirect_stdout(sys.stderr):
        value = getattr(importlib.import_module(module), name)(*json.loads(arguments))
    return encode(value)


def python_job(function: str, arguments) -> list[str]:
    """The command line of a job, after the program."""
    return ["-m", "sentinel_analysis.scheduler", "call", function, json.dumps(arguments)]


def _escape(text: str) -> str:
    return text.replace("\\", "\\\\").replace("\n", "\\n")


def describe(program: str, args: list[str], env: dict[str, str]) -> bytes:
    lines = [f"run {_escape(program)}", *(f"arg {_escape(a)}" for a in args)]
    lines += [f"env {_escape(k)}={_escape(v)}" for k, v in sorted(env.items())]
    return ("\n".join(lines) + "\n").encode()


class Scheduler:
    """Campaigns on a cluster of nodes and workers started for each of them.

    ``work`` keeps the nodes' logs, the job descriptions and the results. The
    same calls in the same order in the same folder go on where an earlier
    process stopped, and take finished jobs from the log."""

    def __init__(self, work: Path, workers: int, cpus: int = 1, gpus: int = 0,
                 memory_mb: int = 1_000, nodes: int = 3, policy: str = "always",
                 repeat: float = 0.0, seed: int = 1, tries: int = 5, lease_ms: int = 5_000,
                 programs: dict[str, Path] | None = None):
        self.work = Path(work).resolve()
        self.options = {
            "nodes": nodes, "workers": workers, "cpus": cpus, "gpus": gpus,
            "memory-mb": memory_mb, "policy": policy, "repeat": repeat, "seed": seed,
            "tries": tries, "lease-ms": lease_ms,
        }
        self.programs = {"python": Path(sys.executable)} if programs is None else programs
        self.campaign = 1_000
        self.said = ""

    def _file(self, digest: str) -> Path:
        return self.work / "store" / "files" / digest

    def _put(self, data: bytes) -> str:
        digest = hashlib.sha256(data).hexdigest()
        path = self._file(digest)
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.exists():
            tmp = path.with_name(f"tmp-{os.getpid()}-py")
            tmp.write_bytes(data)
            tmp.replace(path)
        return digest

    def get(self, digest: str) -> bytes:
        data = self._file(digest).read_bytes()
        if hashlib.sha256(data).hexdigest() != digest:
            raise OSError(f"{digest} does not hold what its name says")
        return data

    def command(self, specs: list[bytes], cpus: int, gpus: int, memory_mb: int) -> list[str]:
        """The command line of the next campaign."""
        self.campaign += 1
        jobs = self.work / f"jobs-{self.campaign}"
        lines = [f"{self._put(s)} {cpus} {gpus} {memory_mb}\n" for s in specs]
        jobs.write_text("".join(lines), encoding="utf-8")
        out = [str(binary()), "local", "--dir", str(self.work / "cluster"),
               "--store", str(self.work / "store"), "--campaign", str(self.campaign),
               "--jobs", str(jobs), "--out", str(self.work / f"out-{self.campaign}")]
        for k, v in self.options.items():
            out += [f"--{k}", str(v)]
        for name, path in self.programs.items():
            out += ["--allow", f"{name}={path}"]
        return out

    def results(self) -> list[bytes]:
        """What the jobs of the last campaign left."""
        lines = (self.work / f"out-{self.campaign}").read_text(encoding="utf-8").splitlines()
        bad = [ln for ln in lines if ln.split()[1] != "ok"]
        if bad:
            raise RuntimeError(f"{len(bad)} of {len(lines)} jobs failed: {bad[:3]}")
        return [self.get(ln.split()[2]) for ln in lines]

    def run(self, specs: list[bytes], cpus: int = 1, gpus: int = 0,
            memory_mb: int = 100) -> list[bytes]:
        cmd = self.command(specs, cpus, gpus, memory_mb)
        with open(self.work / f"log-{self.campaign}", "ab") as log:
            done = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=log, text=True)
        self.said = done.stdout.strip()
        if done.returncode not in (0, 2):
            raise RuntimeError(f"the scheduler ended with {done.returncode}; see {log.name}")
        return self.results()

    def map(self, function: str, arguments: list, cpus: int = 1, gpus: int = 0,
            memory_mb: int = 100, env: dict[str, str] | None = None) -> list:
        """``function(*a)`` for every ``a``, in order. The folder this process
        runs in does not matter to the jobs: give absolute paths."""
        specs = [describe("python", python_job(function, a), env or {}) for a in arguments]
        return [decode(r) for r in self.run(specs, cpus, gpus, memory_mb)]


# ---------------------------------------------------------------------------
# The scheduler against a process pool and against bare processes
# ---------------------------------------------------------------------------

SEEDS = tuple(range(7001, 7385))
CHUNK = 8


def _pool(jobs, workers):
    with ProcessPoolExecutor(max_workers=workers) as ex:
        return list(ex.map(call, *zip(*jobs)))


def _bare(commands, workers):
    def one(cmd):
        return subprocess.run(cmd, stdout=subprocess.PIPE, check=True).stdout

    with ThreadPoolExecutor(max_workers=workers) as ex:
        return list(ex.map(one, commands))


def _rotations(names: list[str], rounds: int) -> list[list[str]]:
    """The order of each round: every name comes first, second, ... about as
    often as the others."""
    out = []
    for r in range(rounds):
        order = names[r % len(names):] + names[: r % len(names)]
        out.append(order if r % 2 == 0 else order[::-1])
    return out


def compare(work: Path, rounds: int, workers: int, small: int) -> dict:
    from sentinel_analysis.empirical import simulated_moments as sm

    repo = Path(__file__).resolve().parents[2]
    values = sm.start_values(repo)
    chunks = [list(SEEDS[i:i + CHUNK]) for i in range(0, len(SEEDS), CHUNK)]
    function = "sentinel_analysis.empirical.simulated_moments:run_seeds"
    jobs = [(function, json.dumps([c, sm.STEPS, sm.PRESET, values])) for c in chunks]
    python = [describe("python", python_job(f, json.loads(a)), {}) for f, a in jobs]
    bare = [[sys.executable, *python_job(f, json.loads(a))] for f, a in jobs]
    example = str(binary("example_job"))
    tiny = [describe("example", [str(i), "1"], {}) for i in range(small)]
    programs = {"python": Path(sys.executable), "example": Path(example)}
    n = 0

    def scheduled(specs, policy):
        nonlocal n
        n += 1
        s = Scheduler(work / f"run{n}", workers, policy=policy, programs=programs)
        return s.run(specs)

    cases = {
        "moments": {
            "process pool": lambda: _pool(jobs, workers),
            "bare processes": lambda: _bare(bare, workers),
            "scheduler, every record": lambda: scheduled(python, "always"),
            "scheduler, every 16": lambda: scheduled(python, "every16"),
        },
        "small": {
            "bare processes": lambda: _bare([[example, str(i), "1"] for i in range(small)],
                                            workers),
            "scheduler, every record": lambda: scheduled(tiny, "always"),
            "scheduler, every 16": lambda: scheduled(tiny, "every16"),
        },
    }
    report = {"host": platform.platform(), "workers": workers, "rounds": rounds, "cases": {}}
    for case, ways in cases.items():
        seconds = {w: [] for w in ways}
        hashes = set()
        for order in _rotations(list(ways), rounds):
            for w in order:
                t = time.perf_counter()
                results = ways[w]()
                seconds[w].append(round(time.perf_counter() - t, 3))
                hashes.add(hashlib.sha256(b"".join(results)).hexdigest())
                print(case, w, seconds[w][-1], flush=True)
        report["cases"][case] = {
            "jobs": len(jobs) if case == "moments" else small,
            "results_equal": len(hashes) == 1,
            "seconds": seconds,
            "median": {w: statistics.median(s) for w, s in seconds.items()},
        }
    return report


def main(argv=None) -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("call", help="run one job (used by the scheduler)")
    c.add_argument("function")
    c.add_argument("arguments")
    m = sub.add_parser("compare", help="wall time against a process pool")
    m.add_argument("--work", type=Path, required=True)
    m.add_argument("--rounds", type=int, default=5)
    m.add_argument("--workers", type=int, default=8)
    m.add_argument("--small", type=int, default=400, help="jobs that do nothing")
    m.add_argument("--out", type=Path)
    args = ap.parse_args(argv)
    if args.cmd == "call":
        sys.stdout.buffer.write(call(args.function, args.arguments))
        return
    text = json.dumps(compare(args.work, args.rounds, args.workers, args.small), indent=2) + "\n"
    if args.out:
        args.out.write_text(text, encoding="utf-8")
    print(text)


if __name__ == "__main__":
    main()
