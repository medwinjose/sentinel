#!/usr/bin/env python3
"""Run the TLC checks of the specifications in this folder, and export behaviours of
OrderBook.tla for the Rust replay test.

Usage: check.py --tla2tools PATH [--out DIR] [NAME ...]
       check.py --tla2tools PATH --export-traces JSONL

Each check runs TLC on a configuration and compares the outcome with the expected one:
"pass", or the name of the invariant or property that TLC must report as violated (a
planted bug, set by the constant Bug, or a stated limit of the design). Checks of
OrderBook.tla have plain names ("standard", "lifo", ...), those of Sequencer.tla start with
"seq-", those of Divergence.tla with "div-" and those of Byzantine.tla with "bft-"; with no
NAME every check runs. Checks named
"...-sim" run TLC's random simulation instead of a full check: they explore part of a
larger model and pass if no violation is found. Requires Java 11 or later and the TLA+
tools (tla2tools.jar), whose path is given with --tla2tools or the TLA2TOOLS environment
variable.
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

SEQ_STANDARD = {
    "Servers": "{s1, s2, s3}",
    "Requests": "{r1}",
    "Noop": "Noop",
    "Nil": "Nil",
    "MaxTerm": "3",
    "MaxLog": "3",
    "MaxCrashes": "1",
    "MaxDrops": "1",
    "MaxDups": "1",
    "MaxMsgs": "2",
    "Cut": "TRUE",
    "Policy": '"always"',
    "Bug": '"none"',
}
SEQ_INVARIANTS = [
    "TypeOK", "ElectionSafety", "LogMatching", "CommittedAgree", "LeaderCompleteness",
    "CommittedOnDurableMajority", "OutputsCommitted", "NoDuplicateRequest", "CommitWithinLog",
    "CommittedPrefixMatches",
]
# The larger models: a message holds none of the records left to send, or all of them.
BATCHED = {"Policy": '"batched"', "Cut": "FALSE"}
# Liveness: a crash and a lost message, no duplicate.
SEQ_LIVE = {"MaxTerm": "2", "MaxLog": "2", "MaxDups": "0", "Cut": "FALSE"}

DIV_STANDARD = {
    "Replicas": "{a, b, c}",
    "LogLen": "6",
    "K": "2",
    "MaxFaulty": "1",
    "FaultKinds": "{f1}",
    "None": "None",
    "Bug": '"none"',
}
DIV_FIVE = {"Replicas": "{a, b, c, d, e}", "MaxFaulty": "2", "FaultKinds": "{f1, f2}"}
DIV_INVARIANTS = ["NoFalseFlag", "Detection", "NoMajorityNoFlag", "RebuiltFromAgreed",
                  "AgreedCorrect"]

# Four replicas; the liar leads view 0, view 1 or none of the views. One restart.
BFT_STANDARD = {
    "Replicas": "{r0, r1, r2, r3}",
    "Liar": "r0",
    "Lead0": "r0",
    "Lead1": "r1",
    "Lead2": "r2",
    "F": "1",
    "Batches": "{a, b}",
    "Empty": "Empty",
    "Forged": "Forged",
    "None": "None",
    "MaxView": "1",
    "MaxSeq": "1",
    "Every": "0",
    "Pipeline": "1",
    "MaxRestarts": "1",
    "Bug": '"none"',
}
BFT_INVARIANTS = ["TypeOK", "Agreement", "OnlySigned", "OneVote", "CommitsTold",
                  "NoProofAgainstCorrect", "StableIsExecuted"]

# Every specification: module, standard constants, invariants, temporal properties, and
# whether server symmetry and the network bound are used.
SPECS = {
    "OrderBook": {"standard": STANDARD, "invariants": INVARIANTS, "properties": PROPERTIES},
    "Sequencer": {"standard": SEQ_STANDARD, "invariants": SEQ_INVARIANTS, "properties": [],
                  "symmetry": True, "constraint": "NetworkBound"},
    "Divergence": {"standard": DIV_STANDARD, "invariants": DIV_INVARIANTS, "properties": []},
    "Byzantine": {"standard": BFT_STANDARD, "invariants": BFT_INVARIANTS, "properties": [],
                  "symmetry": True},
}

# name: (module, constants that differ from the module's standard, expected outcome, mode)
# Modes: "check" (every reachable state), "live" (LiveSpec, the liveness properties, no
# symmetry), "sim" (random behaviours of a larger model; see SIM_TRACES).
SEQ_CHECKS = {
    "seq-standard": ({}, "pass"),
    "seq-batched": (BATCHED, "pass"),
    "seq-vote-twice": ({"Bug": '"voteTwice"'}, "ElectionSafety"),
    "seq-stale-vote": ({"Bug": '"staleVote"'}, "LeaderCompleteness"),
    "seq-no-majority": ({"Bug": '"noMajority"'}, "CommittedOnDurableMajority"),
    "seq-any-term": ({"Bug": '"anyTerm"', "MaxTerm": "4"}, "LeaderCompleteness"),
    "seq-truncate-late": ({"Bug": '"truncateLate"'}, "CommittedOnDurableMajority"),
    "seq-older-term": ({"Bug": '"olderTerm"'}, "any"),
    "seq-output-early": ({"Bug": '"outputEarly"'}, "OutputsCommitted"),
    "seq-no-rollback": ({"Bug": '"noRollback"'}, "OutputsCommitted"),
    "seq-ack-not-durable": ({"Bug": '"ackNotDurable"', **BATCHED}, "CommittedOnDurableMajority"),
    "seq-vote-lost": ({"Bug": '"voteLost"'}, "ElectionSafety"),
    "seq-commit-beyond": ({"Bug": '"commitBeyond"'}, "CommittedAgree"),
    "seq-commit-beyond-whole": ({"Bug": '"commitBeyond"', "Cut": "FALSE"}, "CommittedAgree"),
    "seq-no-dedup": ({"Bug": '"noDedup"'}, "NoDuplicateRequest"),
    # The batched policy with two of the three kinds of fault at a time.
    "seq-batched-crash-loss": ({**BATCHED, "MaxDups": "0"}, "pass"),
    "seq-batched-crash-duplicate": ({**BATCHED, "MaxDrops": "0"}, "pass"),
    "seq-batched-loss-duplicate": ({**BATCHED, "MaxCrashes": "0"}, "pass"),
    # All three kinds of fault with at most one change of leader.
    "seq-batched-two-terms": ({**BATCHED, "MaxTerm": "2"}, "pass"),
    "seq-live": (SEQ_LIVE, "pass"),
    "seq-live-batched": ({**SEQ_LIVE, **BATCHED}, "pass"),
    "seq-live-no-retry": ({**SEQ_LIVE, "Bug": '"noRetry"'}, "temporal"),
    "seq-sim": ({"Servers": "{s1, s2, s3, s4, s5}", "Requests": "{r1, r2}", "MaxTerm": "5",
                 "MaxLog": "5", "MaxCrashes": "2", "MaxDrops": "2", "MaxDups": "2",
                 "MaxMsgs": "8"}, "pass"),
    "seq-sim-batched": ({"Servers": "{s1, s2, s3, s4, s5}", "Requests": "{r1, r2}",
                         "MaxTerm": "5", "MaxLog": "5", "MaxCrashes": "2", "MaxDrops": "2",
                         "MaxDups": "2", "MaxMsgs": "8", **BATCHED, "Cut": "TRUE"}, "pass"),
}
DIV_CHECKS = {
    "div-standard": ({}, "pass"),
    "div-five": (DIV_FIVE, "pass"),
    "div-outvoted": ({"MaxFaulty": "2"}, "NoFalseFlag"),
    "div-plurality": ({**DIV_FIVE, "MaxFaulty": "3", "FaultKinds": "{f1, f2, f3}",
                       "Bug": '"plurality"'}, "NoFalseFlag"),
    "div-no-flag": ({"Bug": '"noFlag"'}, "Detection"),
    # With three replicas every replica that is not flagged agreed, so a rebuild from any
    # replica is a rebuild from one that agreed; five replicas have rebuilt non-voters.
    "div-any-source": ({**DIV_FIVE, "Bug": '"anySource"'}, "RebuiltFromAgreed"),
}
# The liar leads view 0 (r0), view 1 (r1) or none of the views (r3).
SECOND = {"Liar": "r1"}
BACKUP = {"Liar": "r3"}
# Two batches, a checkpoint after each.
BFT_LONG = {"MaxSeq": "2", "Every": "1"}
VIEWS = {"MaxView": "2"}
RESTARTS = {"MaxRestarts": "3"}
STEADY = {"MaxRestarts": "0"}
BFT_CHECKS = {
    "bft-first": ({}, "pass"),
    "bft-second": (SECOND, "pass"),
    "bft-backup": (BACKUP, "pass"),
    "bft-first-restarts": (RESTARTS, "pass"),
    "bft-second-restarts": ({**SECOND, **RESTARTS}, "pass"),
    "bft-backup-restarts": ({**BACKUP, **RESTARTS}, "pass"),
    "bft-first-views": (VIEWS, "pass"),
    "bft-second-views": ({**SECOND, **VIEWS}, "pass"),
    "bft-backup-views": ({**BACKUP, **VIEWS}, "pass"),
    "bft-first-long": ({**BFT_LONG, **STEADY}, "pass"),
    "bft-second-long": ({**SECOND, **BFT_LONG, **STEADY}, "pass"),
    "bft-backup-long": ({**BACKUP, **BFT_LONG, **STEADY}, "pass"),
    "bft-backup-long-restart": ({**BACKUP, **BFT_LONG}, "pass"),
    "bft-few-prepares": ({"Bug": '"fewPrepares"'}, "Agreement"),
    "bft-few-commits": ({"Bug": '"fewCommits"'}, "Agreement"),
    "bft-few-checkpoints": ({"Bug": '"fewCheckpoints"', **BFT_LONG}, "Agreement"),
    "bft-accept-forged": ({"Bug": '"acceptForged"'}, "OnlySigned"),
    "bft-small-new-view": ({"Bug": '"smallNewView"', **SECOND}, "Agreement"),
    "bft-unchecked-new-view": ({"Bug": '"uncheckedNewView"', **SECOND}, "Agreement"),
    "bft-unchecked-certificates": ({"Bug": '"uncheckedCertificates"'}, "Agreement"),
    "bft-drop-prepared": ({"Bug": '"dropPrepared"', **BACKUP}, "Agreement"),
    "bft-oldest-view": ({"Bug": '"oldestView"', "MaxView": "2"}, "Agreement"),
    "bft-oldest-checkpoint": ({"Bug": '"oldestCheckpoint"', **BFT_LONG, **BACKUP}, "Agreement"),
    "bft-vote-after-leaving": ({"Bug": '"voteAfterLeaving"', **BACKUP}, "CommitsTold"),
    "bft-forget-accepted": ({"Bug": '"forgetAccepted"'}, "OneVote"),
    "bft-forget-prepared": ({"Bug": '"forgetPrepared"', **BACKUP}, "CommitsTold"),
    "bft-forget-leaving": ({"Bug": '"forgetLeaving"', **BACKUP}, "CommitsTold"),
    "bft-forget-new-view": ({"Bug": '"forgetNewView"', **BACKUP}, "NoProofAgainstCorrect"),
    "bft-keep-part": ({"Bug": '"keepPart"', **BFT_LONG, **BACKUP}, "NoProofAgainstCorrect"),
    "bft-second-new-view": ({"Bug": '"secondNewView"', **BACKUP}, "NoProofAgainstCorrect"),
    # Situations the models must reach: each is stated as never happening, and refuted.
    "bft-reach-carried-over": (SECOND, "NeverCarriedOver"),
    "bft-reach-divided": ({}, "NeverDivided"),
    "bft-reach-after-restart": ({}, "NeverAfterRestart"),
    "bft-reach-behind": (BFT_LONG, "NeverBehind"),
}
for _name, (_over, _expected) in list(CHECKS.items()):
    CHECKS[_name] = ("OrderBook", _over, _expected)
for _name, (_over, _expected) in SEQ_CHECKS.items():
    CHECKS[_name] = ("Sequencer", _over, _expected)
for _name, (_over, _expected) in DIV_CHECKS.items():
    CHECKS[_name] = ("Divergence", _over, _expected)

for _name, (_over, _expected) in BFT_CHECKS.items():
    CHECKS[_name] = ("Byzantine", _over, _expected)

# Random simulation: behaviours of at most SIM_DEPTH steps, for SIM_SECONDS.
SIM_DEPTH = 60
SIM_SECONDS = 1800

# Behaviours exported for the replay test: (seed, number of traces), each of TRACE_STEPS
# steps, with a fourth id, quantity 3 (fills against several orders) and cancels weighted.
TRACE_SETS = [(1, 100), (2, 100), (3, 100), (4, 100)]
TRACE_STEPS = 12
TRACE_CONSTANTS = {"Ids": "{1, 2, 3, 4}", "Quantities": "{0, 1, 2, 3}",
                   "MaxSteps": str(TRACE_STEPS), "CancelWeight": "60"}


def write_config(path, constants, module="OrderBook", live=False, only=None):
    spec = SPECS[module]
    lines = ["SPECIFICATION " + ("LiveSpec" if live else "Spec"), "CONSTANTS"]
    lines += [f"  {k} = {v}" for k, v in constants.items()]
    if spec.get("symmetry") and not live:
        lines.append("SYMMETRY Symmetry")
    if spec.get("constraint"):
        lines.append(f"CONSTRAINT {spec['constraint']}")
    lines += [f"INVARIANT {i}" for i in ([only] if only else spec["invariants"])]
    properties = ["LeaderProgress", "OutputsReleased"] if live else spec["properties"]
    lines += [f"PROPERTY {p}" for p in properties]
    lines += ["CHECK_DEADLOCK FALSE", ""]
    path.write_text("\n".join(lines), encoding="ascii")


# Java's heap for the liveness checks, which keep the graph of all behaviours; the default, a
# quarter of the machine's memory, is enough for the others.
LIVE_HEAP = "-Xmx8g"


def tlc(jar, work, args, module="OrderBook", timeout=None, java=()):
    return subprocess.run(
        ["java", "-XX:+UseParallelGC", *java, "-cp", str(jar), "tlc2.TLC", *args,
         "-config", "check.cfg", f"{module}.tla"],
        cwd=work, capture_output=True, text=True, timeout=timeout,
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


def run(jar, name, out_dir, limit=None):
    module, overrides, expected = CHECKS[name]
    live = name.startswith("seq-live")
    simulate = name.endswith("-sim") or "-sim-" in name
    # Several properties of Byzantine.tla can report one bug; each check names the one meant to.
    only = expected if module == "Byzantine" and expected not in ("pass", "any") else None
    work = Path(tempfile.mkdtemp(prefix=f"tlc-{name}-"))
    try:
        shutil.copy(HERE / f"{module}.tla", work)
        write_config(work / "check.cfg", {**SPECS[module]["standard"], **overrides},
                     module, live, only)
        args = ["-workers", "auto"]
        if simulate:
            args = ["-simulate", "-depth", str(SIM_DEPTH), "-seed", "1", "-workers", "auto"]
        start = time.time()
        try:
            result = tlc(jar, work, args, module, timeout=SIM_SECONDS if simulate else limit,
                         java=(LIVE_HEAP,) if live else ())
            text = result.stdout + result.stderr
            stopped = False
        except subprocess.TimeoutExpired as e:
            text = "".join(x.decode() if isinstance(x, bytes) else x
                           for x in (e.stdout or "", e.stderr or ""))
            stopped = True
        seconds = time.time() - start
        (out_dir / f"{name}.txt").write_text(text, encoding="utf-8")
        got = outcome(text)
        if simulate and stopped and "Error:" not in text:
            got = "pass"
        stats = re.search(r"(\d+) states generated, (\d+) distinct states found", text)
        depth = re.search(r"depth of the complete state graph search is (\d+)", text)
        checked = re.findall(r"Progress: ([\d,]+) states checked", text)
        detail = (f"{stats.group(1)} generated, {stats.group(2)} distinct" if stats else "")
        if depth:
            detail += f", depth {depth.group(1)}"
        if simulate and checked:
            detail += f"{', ' if detail else ''}{checked[-1]} states in random behaviours"
        ok = got == expected or (expected == "any" and got not in ("pass", "error"))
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


# Checks that did not finish on the development laptop (the first five within limits of 90 minutes
# to 4 hours, the last two within ten and three hours); they run only when named.
UNFINISHED = {"seq-batched", "seq-batched-crash-loss", "seq-batched-crash-duplicate",
              "seq-batched-loss-duplicate", "seq-live-batched",
              "bft-first-long", "bft-backup-long-restart"}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--tla2tools", default=os.environ.get("TLA2TOOLS"),
                        help="path of tla2tools.jar (default: $TLA2TOOLS)")
    parser.add_argument("--out", default=None, help="folder for the raw TLC output")
    parser.add_argument("--export-traces", default=None, metavar="JSONL",
                        help="write simulated behaviours to JSONL and stop")
    parser.add_argument("names", nargs="*", help="checks to run (default: all but %s)" % ", ".join(sorted(UNFINISHED)))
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
    names = args.names or [n for n in CHECKS if n not in UNFINISHED]
    results = [run(jar, n, out_dir) for n in names]
    print(f"{sum(results)} of {len(results)} checks as expected; raw output in {out_dir}")
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
