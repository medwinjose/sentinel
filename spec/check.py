#!/usr/bin/env python3
"""Run the TLC checks of OrderBook.tla and export behaviours for the Rust replay test.

Usage: check.py --tla2tools PATH [--out DIR] [NAME ...]
       check.py --tla2tools PATH --export-traces JSONL

Each check runs TLC on a configuration and compares the outcome with the expected one:
"pass", or the name of the invariant or property that TLC must report as violated. The
checks other than "standard" plant a known bug (the constant Bug) and show that the
property meant to catch it does. Requires Java 11 or later and the TLA+ tools
(tla2tools.jar), whose path is given with --tla2tools or the TLA2TOOLS environment variable.
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent

STANDARD = {
    "Ids": "{1, 2, 3}",
    "Owners": "{1, 2}",
    "Prices": "{0, 1, 2, 3}",
    "Quantities": "{0, 1, 2}",
    "MaxSteps": "4",
    "Bug": '"none"',
    "CancelWeight": "1",
}
INVARIANTS = ["TypeOK", "RestingValid", "UniqueIds", "NoCrossedBook"]
PROPERTIES = [
    "AlwaysConservation", "AlwaysPriorityRespected", "AlwaysTradeAtMakerPrice",
    "AlwaysTradeWithinLimit", "AlwaysOwnersAttributed", "AlwaysTimePriorityKept",
    "AlwaysCancelExact", "AlwaysRejectsChangeNothing",
]

# name: (constants that differ from STANDARD, expected outcome)
CHECKS = {
    "standard": ({}, "pass"),
    "lifo": ({"Bug": '"lifo"'}, "AlwaysPriorityRespected"),
    "taker-price": ({"Bug": '"takerPrice"'}, "AlwaysTradeAtMakerPrice"),
    "no-reduce": ({"Bug": '"noReduce"'}, "AlwaysConservation"),
    "keep-filled": ({"Bug": '"keepFilled"'}, "RestingValid"),
    "strict-cross": ({"Bug": '"strictCross"'}, "NoCrossedBook"),
    "swap-owners": ({"Bug": '"swapOwners"'}, "AlwaysOwnersAttributed"),
    "requeue-partial": ({"Bug": '"requeuePartial"'}, "AlwaysTimePriorityKept"),
    "cancel-level": ({"Bug": '"cancelLevel"'}, "AlwaysCancelExact"),
}

# Behaviours exported for the replay test: (seed, number of traces), each of TRACE_STEPS
# steps, with a fourth id, quantity 3 (fills against several orders) and cancels weighted.
TRACE_SETS = [(1, 100), (2, 100), (3, 100), (4, 100)]
TRACE_STEPS = 12
TRACE_CONSTANTS = {"Ids": "{1, 2, 3, 4}", "Quantities": "{0, 1, 2, 3}",
                   "MaxSteps": str(TRACE_STEPS), "CancelWeight": "60"}


def write_config(path, constants):
    lines = ["SPECIFICATION Spec", "CONSTANTS"]
    lines += [f"  {k} = {v}" for k, v in constants.items()]
    lines += [f"INVARIANT {i}" for i in INVARIANTS]
    lines += [f"PROPERTY {p}" for p in PROPERTIES]
    lines += ["CHECK_DEADLOCK FALSE", ""]
    path.write_text("\n".join(lines), encoding="ascii")


def tlc(jar, work, args):
    return subprocess.run(
        ["java", "-XX:+UseParallelGC", "-cp", str(jar), "tlc2.TLC", *args,
         "-config", "check.cfg", "OrderBook.tla"],
        cwd=work, capture_output=True, text=True,
    )


def outcome(output):
    if "Model checking completed. No error has been found." in output:
        return "pass"
    m = re.search(r"Error: Invariant (\w+) is violated", output)
    if m:
        return m.group(1)
    m = re.search(r"Error: Action property (\w+) is violated", output)
    if m:
        return m.group(1)
    m = re.search(r"Error: Temporal properties were violated", output)
    if m:
        return "temporal"
    return "error"


def run(jar, name, out_dir):
    overrides, expected = CHECKS[name]
    work = Path(tempfile.mkdtemp(prefix=f"tlc-{name}-"))
    try:
        shutil.copy(HERE / "OrderBook.tla", work)
        write_config(work / "check.cfg", {**STANDARD, **overrides})
        start = time.time()
        result = tlc(jar, work, ["-workers", "auto"])
        seconds = time.time() - start
        text = result.stdout + result.stderr
        (out_dir / f"{name}.txt").write_text(text, encoding="utf-8")
        got = outcome(text)
        stats = re.search(r"(\d+) states generated, (\d+) distinct states found", text)
        depth = re.search(r"depth of the complete state graph search is (\d+)", text)
        detail = (f"{stats.group(1)} generated, {stats.group(2)} distinct" if stats else "")
        if depth:
            detail += f", depth {depth.group(1)}"
        ok = got == expected
        print(f"{name}: {got} (expected {expected}) {'OK' if ok else 'MISMATCH'}"
              f" {detail} {seconds:.0f} s", flush=True)
        return ok
    finally:
        shutil.rmtree(work, ignore_errors=True)


# --- Parsing TLC's trace files (TLA+ values) -------------------------------------------------

TOKEN = re.compile(r'\s*(<<|>>|\|->|"[^"]*"|-?\d+|[A-Za-z_]\w*|[\[\]{},=]|/\\)')


def tokens(text):
    pos, out = 0, []
    while pos < len(text):
        m = TOKEN.match(text, pos)
        if not m:
            if text[pos:].strip() == "":
                break
            raise ValueError(f"cannot read trace at: {text[pos:pos + 40]!r}")
        out.append(m.group(1))
        pos = m.end()
    return out


def value(toks, i):
    t = toks[i]
    if t == "<<":
        items, i = [], i + 1
        while toks[i] != ">>":
            v, i = value(toks, i)
            items.append(v)
            if toks[i] == ",":
                i += 1
        return items, i + 1
    if t == "[":
        rec, i = {}, i + 1
        while toks[i] != "]":
            key = toks[i]
            v, i = value(toks, i + 2)
            rec[key] = v
            if toks[i] == ",":
                i += 1
        return rec, i + 1
    if t.startswith('"'):
        return t[1:-1], i + 1
    if re.fullmatch(r"-?\d+", t):
        return int(t), i + 1
    if t in ("TRUE", "FALSE"):
        return t == "TRUE", i + 1
    raise ValueError(f"unexpected token {t!r}")


def parse_states(text):
    """The states of one simulation trace file, as dicts of variable values."""
    states = []
    for block in re.findall(r"/\\ book = .*?(?=\n\n|\n\(\*|\n====|\Z)", text, re.S):
        toks = tokens(block)
        state, i = {}, 0
        while i < len(toks):
            if toks[i] == "/\\":
                name = toks[i + 1]
                v, i = value(toks, i + 3)
                state[name] = v
            else:
                i += 1
        states.append(state)
    return states


def export_traces(jar, path):
    with open(path, "w", encoding="ascii", newline="\n") as sink:
        for seed, count in TRACE_SETS:
            work = Path(tempfile.mkdtemp(prefix=f"tlc-sim-{seed}-"))
            try:
                shutil.copy(HERE / "OrderBook.tla", work)
                write_config(work / "check.cfg", {**STANDARD, **TRACE_CONSTANTS})
                result = tlc(jar, work, ["-simulate", f"file=tr,num={count}",
                                         "-depth", str(TRACE_STEPS + 1), "-seed", str(seed),
                                         "-workers", "1"])
                if outcome(result.stdout + result.stderr) not in ("pass", "error") or \
                        "Error:" in result.stdout:
                    sys.exit(f"simulation with seed {seed} failed:\n{result.stdout[-2000:]}")
                files = sorted(work.glob("tr_*"),
                               key=lambda f: [int(x) for x in re.findall(r"\d+", f.name)])
                for n, f in enumerate(files):
                    states = parse_states(f.read_text(encoding="utf-8"))
                    steps = [{"call": s["last"], "book": s["book"]} for s in states[1:]]
                    line = {"seed": seed, "trace": n, "steps": steps}
                    # Sorted keys: TLC's order of record fields can change with the spec.
                    sink.write(json.dumps(line, separators=(",", ":"), sort_keys=True) + "\n")
                print(f"seed {seed}: {len(files)} traces", flush=True)
            finally:
                shutil.rmtree(work, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tla2tools", default=os.environ.get("TLA2TOOLS"),
                        help="path of tla2tools.jar (default: $TLA2TOOLS)")
    parser.add_argument("--out", default=None, help="folder for the raw TLC output")
    parser.add_argument("--export-traces", default=None, metavar="JSONL",
                        help="write simulated behaviours to JSONL and stop")
    parser.add_argument("names", nargs="*", help="checks to run (default: all)")
    args = parser.parse_args()
    if not args.tla2tools or not Path(args.tla2tools).is_file():
        sys.exit("give the path of tla2tools.jar with --tla2tools or TLA2TOOLS")
    jar = Path(args.tla2tools).resolve()
    if args.export_traces:
        export_traces(jar, args.export_traces)
        return
    unknown = [n for n in args.names if n not in CHECKS]
    if unknown:
        sys.exit(f"unknown checks: {unknown}")
    out_dir = Path(args.out) if args.out else Path(tempfile.mkdtemp(prefix="tlc-out-"))
    out_dir.mkdir(parents=True, exist_ok=True)
    names = args.names or list(CHECKS)
    results = [run(jar, n, out_dir) for n in names]
    print(f"{sum(results)} of {len(results)} checks as expected; raw output in {out_dir}")
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
