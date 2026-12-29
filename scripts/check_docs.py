"""Documentation guard.

Fails if a tracked text file contains a performance or result claim that no recorded
run supports, or the label of an acceptance criterion (such as M1 or V2) in a comment,
test name or key. Before scanning, it checks its own
rules against sample lines and fails if a rule misses a planted label or flags a
legitimate token. It also fails if a link between the Markdown files names a file or a
heading that does not exist. Run from the repository root:

    bash scripts/check-docs.sh
"""

from __future__ import annotations

import posixpath
import re
import subprocess
import sys
from collections.abc import Callable
from pathlib import Path

TEXT_SUFFIXES = {".md", ".rs", ".py", ".toml", ".yml", ".yaml", ".json", ".txt", ".cfg"}
SKIP_FILES = {"scripts/check_docs.py", "LICENSE"}

# (pattern, reason). Patterns are case-insensitive.
RULES: list[tuple[str, str]] = [
    (r"zero[- ]allocation", "unmeasured performance claim"),
    (r"sub[- ]microsecond", "unmeasured performance claim"),
    (r"\bLMAX\b|\bdisruptor\b", "inaccurate queue description"),
    (r"known issues:\s*none", "false status claim"),
    (r"statistically significant", "unsupported result claim"),
    (r"calibrated (?:from|on) empirical", "unsupported calibration claim"),
    (r"multidimensional hawkes", "unsupported calibration claim"),
]

# Case-sensitive rules for criterion labels: one capital letter and a number
# (M1, V2, S4). L2 and L3 name order-book data levels and are allowed.
LABEL = r"(?![LR][23](?![0-9]))[A-Z][0-9]+"
CASE_RULES: list[tuple[str, str]] = [
    # a test or function named after a label: def test_s1_..., fn d1_...
    (r"\b(?:def|fn) (?:test_)?(?!l[23]_)[a-z][0-9]+_", "criterion label in a name"),
    # a quoted key that starts with a label: "V1_snapshot_agreement"
    (r"[\"']" + LABEL + r"_[A-Za-z]", "criterion label in a key"),
    # a comment that starts with a label: "# M1: ...", "// S2"
    (r"(?:#|//)\s*" + LABEL + r"(?::|\s*$)", "criterion label in a comment"),
    # prose that names criteria by label: "criteria D1 and S1-S4"
    (r"\bcriteri(?:on|a) " + LABEL + r"\b", "criterion label in prose"),
]

# Lines each criterion rule must flag, and lines no rule may flag.
SELF_TEST_FLAGGED = [
    "def test_d1_ofi_increments_follow_the_formula():",
    "fn s1_spoofer_harms_the_market_maker() {",
    '            "V1_snapshot_agreement": not failures,',
    "    # M1: P(stay) = 0.5",
    "    # M2",
    "    // S4: the layer doubles the harm",
    "known answers (criteria D1 and S1-S4, written first).",
]
SELF_TEST_CLEAN = [
    "def l2_name(day: str) -> str:",
    "def fetch_l2_data(",
    '        ("incremental_book_L2", l2, "incremental_book_L2"),',
    "the mid changes (R1, over K) and the states reached by a mid change (R2),",
    "    assert abs(mp.g1[0] - 0.2) < 1e-12",
    '    """G1, B and G* from transitions (state, next state, mid change)."""',
    "    # L2 rows are replayed in receive order.",
    "    # L2: depth updates and trades",
    '    "L3_orders": orders,',
    "OFI R^2 0.20 on the test days; the criterion was written first.",
    "def test_ofi_regression_recovers_the_slope():",
]


def compile_rules() -> list[tuple[re.Pattern[str], str]]:
    return [(re.compile(p, re.IGNORECASE), why) for p, why in RULES] + [
        (re.compile(p), why) for p, why in CASE_RULES
    ]


def violations(line: str, compiled: list[tuple[re.Pattern[str], str]]) -> list[str]:
    return [why for rx, why in compiled if rx.search(line)]


def self_test(compiled: list[tuple[re.Pattern[str], str]]) -> list[str]:
    errors = []
    for line in SELF_TEST_FLAGGED:
        if not any(w.startswith("criterion label") for w in violations(line, compiled)):
            errors.append(f"self-test: a planted label is not caught: {line.strip()}")
    for line in SELF_TEST_CLEAN:
        found = violations(line, compiled)
        if found:
            errors.append(f"self-test: a legitimate line is flagged ({found[0]}): {line.strip()}")
    return errors


def anchors(text: str) -> set[str]:
    """The anchors GitHub gives the headings of a Markdown text."""
    found: dict[str, int] = {}
    out = set()
    for line in re.sub(r"^```.*?^```", "", text, flags=re.M | re.S).splitlines():
        m = re.match(r"#{1,6}\s+(.*?)\s*#*$", line)
        if not m:
            continue
        title = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", m.group(1)).lower()
        name = re.sub(r"[^\w\- ]", "", title).replace(" ", "-")
        n = found.get(name, 0)
        found[name] = n + 1
        out.add(name if n == 0 else f"{name}-{n}")
    return out


def links(text: str) -> list[tuple[int, str]]:
    """Line and target of every link to a file of the repository."""
    text = re.sub(r"^```.*?^```", lambda m: "\n" * m.group(0).count("\n"), text, flags=re.M | re.S)
    text = re.sub(r"`[^`\n]*`", "", text)
    out = []
    for m in re.finditer(r"\]\(\s*([^)\s]+)\s*\)", text):
        if not re.match(r"[a-z]+:", m.group(1)):
            out.append((text.count("\n", 0, m.start()) + 1, m.group(1)))
    return out


def broken_links(texts: dict[str, str], exists: Callable[[str], bool]) -> list[str]:
    """Links in the Markdown files `texts` (path to text) that lead nowhere."""
    errors = []
    for name, text in texts.items():
        for lineno, target in links(text):
            path, _, anchor = target.partition("#")
            to = posixpath.normpath(posixpath.join(posixpath.dirname(name), path)) if path else name
            if not exists(to):
                errors.append(f"{name}:{lineno}: no such file: {target}")
            elif anchor and to in texts and anchor not in anchors(texts[to]):
                errors.append(f"{name}:{lineno}: no such heading: {target}")
    return errors


def link_self_test() -> list[str]:
    texts = {
        "a.md": "# One\n[x](docs/b.md#two--three) [y](#one) [z](https://e.org/q)\n",
        "docs/b.md": "## Two & three\n```\n# not a heading\n```\n[up](../a.md)\n",
        "bad.md": "[1](gone.md)\n[2](docs/b.md#not-a-heading) [3](#one)\n",
    }
    found = broken_links(texts, lambda f: f in texts)
    want = ["bad.md:1: no such file", "bad.md:2: no such heading", "bad.md:2: no such heading"]
    if len(found) == len(want) and all(f.startswith(w) for f, w in zip(found, want)):
        return []
    return [f"self-test: the link check found {found}"]


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "ls-files"], check=True, capture_output=True, text=True
    ).stdout
    return [line for line in out.splitlines() if line]


def main() -> int:
    compiled = compile_rules()
    failures: list[str] = self_test(compiled) + link_self_test()
    markdown: dict[str, str] = {}
    for name in tracked_files():
        if name in SKIP_FILES or Path(name).suffix.lower() not in TEXT_SUFFIXES:
            continue
        try:
            text = Path(name).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as err:
            failures.append(f"{name}: unreadable as UTF-8 ({err})")
            continue
        if name.endswith(".md"):
            markdown[name] = text
        for lineno, line in enumerate(text.splitlines(), start=1):
            for why in violations(line, compiled):
                failures.append(f"{name}:{lineno}: {why}: {line.strip()[:100]}")
    failures += broken_links(markdown, lambda f: Path(f).exists())
    if failures:
        print("Documentation guard failed:")
        for item in failures:
            print(f"  {item}")
        return 1
    print("Documentation guard passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
