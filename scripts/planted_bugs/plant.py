"""Puts many planted bugs into one copy of the engine, each switched on by its number.

    python scripts/planted_bugs/plant.py COPY [--per-part 20] [--seed 1] [--drop 17,42]

COPY is a copy of `engine/`; it is changed in place. A bug is off unless the
environment variable PLANTED holds its number, so one build serves every bug.
Two sets are planted:

- mechanical: a script draws them at random, the same number for each part of
  the engine, from every place where one of a fixed list of operators applies;
- specified: the bugs that the TLA+ specifications plant in themselves,
  written by hand at the matching place of the code (`specified.py`).

The list of bugs is written to COPY/planted.json.
"""

import argparse
import json
import random
import re
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from specified import SPECIFIED  # noqa: E402

PARTS = {
    "matching core": ["core/src/book.rs"],
    "sessions and exchange": [
        "gateway/src/gateway.rs", "gateway/src/exchange.rs",
        "gateway/src/risk.rs", "gateway/src/protocol.rs",
    ],
    "log and snapshots": ["gateway/src/wal.rs", "gateway/src/snapshot.rs"],
    "replica comparison": ["gateway/src/replication.rs"],
    "crash-tolerant sequencer": ["gateway/src/consensus.rs"],
    "lie-tolerant ordering": [
        "bft/src/replica.rs", "bft/src/proof.rs", "bft/src/store.rs", "bft/src/exec.rs",
    ],
}

SWITCH = '''
/// Planted bugs: number `n` is on if the environment variable PLANTED says so.
pub mod planted {
    pub fn on(n: u32) -> bool {
        static ACTIVE: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
            std::env::var("PLANTED").ok().and_then(|v| v.parse().ok()).unwrap_or(0)
        });
        *ACTIVE == n
    }
}
'''


def mask(src: str) -> str:
    """The source with comments, strings and characters blanked, same length."""
    out = list(src)
    pattern = re.compile(
        r'//[^\n]*|/\*.*?\*/|b?r#"(?:.|\n)*?"#|b?"(?:\\(?:.|\n)|[^"\\])*"|b?\'(?:\\.[^\']*|[^\'\\])\'',
        re.S,
    )
    for m in pattern.finditer(src):
        for i in range(m.start(), m.end()):
            if out[i] != "\n":
                out[i] = " "
    return "".join(out)


def scan(masked: str, at: int, stops: tuple[str, ...]) -> int | None:
    """The first of `stops` from `at` on, outside every bracket."""
    depth = 0
    i = at
    while i < len(masked):
        if depth == 0:
            for s in stops:
                if masked.startswith(s, i):
                    return i
        c = masked[i]
        if c in "([{":
            depth += 1
        elif c in ")]}":
            depth -= 1
            if depth < 0:
                return None
        i += 1
    return None


def functions(masked: str) -> list[tuple[int, int, str]]:
    """Body spans of the functions outside test and proof modules."""
    end = len(masked)
    for marker in ("#[cfg(test)]", "#[cfg(kani)]"):
        at = masked.find(marker)
        end = min(end, at if at >= 0 else end)
    spans = []
    for m in re.finditer(r"(?<!const )\bfn (\w+)", masked[:end]):
        open_ = scan(masked, m.end(), ("{", ";"))
        if open_ is None or masked[open_] != "{":
            continue
        depth, i = 0, open_
        while True:
            depth += {"{": 1, "}": -1}.get(masked[i], 0)
            i += 1
            if depth == 0:
                break
        spans.append((open_ + 1, i - 1, m.group(1)))
    return spans


SWAP = {" < ": " <= ", " <= ": " < ", " > ": " >= ", " >= ": " > ", " == ": " != ",
        " != ": " == ", " && ": " || ", " || ": " && ", " + ": " - ", " - ": " + "}
KIND = {" < ": "boundary", " <= ": "boundary", " > ": "boundary", " >= ": "boundary",
        " == ": "equality", " != ": "equality", " && ": "and/or", " || ": "and/or",
        " + ": "arithmetic", " - ": "arithmetic"}


def expression_bugs(text: str, masked: str) -> list[tuple[str, str]]:
    """(operator, changed text) for each operator found in an expression."""
    found = []
    for old, new in SWAP.items():
        at = masked.find(old)
        while at >= 0:
            found.append((KIND[old], text[:at] + new + text[at + len(old):]))
            at = masked.find(old, at + 1)
    for m in re.finditer(r" [+-] 1\b(?!\.)", masked):
        found.append(("off by one", text[:m.start()] + text[m.end():]))
    return found


def sites(src: str) -> list[dict]:
    """Every place where an operator applies: span, operator, new text."""
    masked, found = mask(src), []

    def add(start, end, op, body, name):
        found.append({"start": start, "end": end, "op": op, "body": body, "fn": name})

    for lo, hi, name in functions(masked):
        if "fault" in name.lower():
            continue
        for m in re.finditer(r"\b(?:if|while) (?!let\b)", masked[lo:hi]):
            a = lo + m.end()
            b = scan(masked, a, (" {", " =>"))
            if b is None or b > hi or " let " in masked[a:b] or "ault" in masked[a:b]:
                continue
            text = src[a:b]
            changes = expression_bugs(text, masked[a:b])
            changes += [("condition reversed", f"!({text})"), ("condition ignored", f"({text}) || true"),
                        ("condition never met", f"({text}) && false")]
            for op, new in changes:
                add(a, b, op, f"(if crate::planted::on(@) {{ {new} }} else {{ {text} }})", name)
        for m in re.finditer(r"(?<=[;{}\n])[ \t]*\n?[ \t]*(?=[a-z*])", masked[lo:hi]):
            a = lo + m.end()
            before = masked[:a].rstrip()
            if not before or before[-1] not in ";{}":
                continue
            b = scan(masked, a, (";",))
            if b is None or b >= hi:
                continue
            text, blank = src[a:b + 1], masked[a:b + 1]
            if "ault" in text or "stats" in text or len(text) > 600:
                continue
            if re.match(r"(return|break|continue|use|const|static|if|for|while|loop|match|else|unsafe|fn|pub)\b", blank):
                continue
            let = re.match(r"let (?:mut )?\w+(?:: [^=]+)? = ", blank)
            assign = re.match(r"[\w.*\[\]]+ (?:[+-]|\|)?= ", blank)
            if let or assign:
                h = (let or assign).end()
                rhs, rhs_blank = text[h:-1], blank[h:-1]
                if "{" not in rhs_blank and "|" not in rhs_blank.replace("||", ""):
                    for op, new in expression_bugs(rhs, rhs_blank):
                        add(a + h, b, op, f"if crate::planted::on(@) {{ {new} }} else {{ {rhs} }}", name)
            if not let and (assign or re.match(r"[\w.]+(?:\[[^\]]*\])?[\w.]*\(", blank)):
                add(a, b + 1, "statement left out", f"if !crate::planted::on(@) {{ {text} }}", name)
    return found


def line(src: str, at: int) -> int:
    return src.count("\n", 0, at) + 1


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("copy", type=Path)
    p.add_argument("--per-part", type=int, default=20)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--drop", default="", help="places that did not compile, as file:line:operator;...")
    a = p.parse_args()
    crates = a.copy / "crates"
    dropped = set(filter(None, a.drop.split(";")))
    source = {f: (crates / f).read_text(encoding="utf-8").replace("\r\n", "\n")
              for files in PARTS.values() for f in files}
    bugs, edits, counts, n = [], {f: [] for f in source}, {}, 0

    # The specified bugs first: their places are taken.
    for part, name, places in SPECIFIED:
        n += 1
        for f, old, new in places:
            assert source[f].count(old) == 1, (name, f, source[f].count(old), old)
            at = source[f].index(old)
            edits[f].append((at, at + len(old), new.replace("@", str(n))))
        f0 = places[0][0]
        bugs.append({"id": n, "set": "specified", "part": part, "name": name, "file": f0,
                     "line": line(source[f0], source[f0].index(places[0][1]))})

    rng = random.Random(a.seed)
    for part, files in PARTS.items():
        candidates = [dict(s, file=f) for f in files for s in sites(source[f])]
        counts[part] = len(candidates)
        rng.shuffle(candidates)
        taken = 0
        for c in candidates:
            if taken == a.per_part:
                break
            f, s, e = c["file"], c["start"], c["end"]
            key = f"{f}:{line(source[f], s)}:{c['op']}"
            if key in dropped or any(s < y and x < e for x, y, _ in edits[f]):
                continue
            n, taken = n + 1, taken + 1
            edits[f].append((s, e, c["body"].replace("@", str(n))))
            bugs.append({"id": n, "set": "mechanical", "part": part, "name": c["op"], "file": f,
                         "line": line(source[f], s), "fn": c["fn"], "key": key,
                         "old": source[f][s:e], "new": c["body"]})
    for f, list_ in edits.items():
        text = source[f]
        for s, e, new in sorted(list_, reverse=True):
            text = text[:s] + new + text[e:]
        (crates / f).write_text(text, encoding="utf-8", newline="\n")
    for crate, add in (("core", SWITCH), ("gateway", "\npub use sentinel_core::planted;\n"),
                       ("bft", "\npub use sentinel_gateway::planted;\n")):
        lib = crates / crate / "src/lib.rs"
        lib.write_text(lib.read_text(encoding="utf-8") + add, encoding="utf-8", newline="\n")
    out = {"seed": a.seed, "per_part": a.per_part, "places": counts, "did_not_compile": sorted(dropped), "bugs": bugs}
    (a.copy / "planted.json").write_text(json.dumps(out, indent=1), encoding="utf-8")
    print(f"{n} bugs; places where an operator applies: {counts}")


if __name__ == "__main__":
    main()
