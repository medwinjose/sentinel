"""Documentation guard.

Fails if a tracked text file contains wording that this repository has retired:
session labels, tool attribution, audience labels, performance and result claims
that no recorded run supports, or labels of internal acceptance criteria (such as
M1 or V2) in comments, test names and keys. Before scanning, it checks its own
rules against sample lines and fails if a rule misses a planted label or flags a
legitimate token. Run from the repository root:

    bash scripts/check-docs.sh
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

TEXT_SUFFIXES = {".md", ".rs", ".py", ".toml", ".yml", ".yaml", ".json", ".txt", ".cfg"}
SKIP_FILES = {"scripts/check_docs.py", "LICENSE"}

# (pattern, reason). Patterns are case-insensitive.
RULES: list[tuple[str, str]] = [
    (r"\bsession[- ]\d+", "session label"),
    (r"\b(?:feat|fix|docs|chore)\(s\d+\)", "session label"),
    (r"\btask \d+\b", "task number"),
    (r"\brecruiter", "audience label"),
    (r"\binterview\b", "audience label"),
    (r"portfolio piece", "audience label"),
    (r"co-authored-by", "attribution trailer"),
    (r"generated with", "attribution footer"),
    (r"\b(?:claude|anthropic|gemini|antigravity|chatgpt|openai|copilot)\b", "tool name"),
    (r"\b(?:AGENTS|TASKS|EVIDENCE|CLAUDE)\.md\b", "private working file"),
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


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "ls-files"], check=True, capture_output=True, text=True
    ).stdout
    return [line for line in out.splitlines() if line]


def main() -> int:
    compiled = compile_rules()
    failures: list[str] = self_test(compiled)
    for name in tracked_files():
        if name in SKIP_FILES or Path(name).suffix.lower() not in TEXT_SUFFIXES:
            continue
        try:
            text = Path(name).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as err:
            failures.append(f"{name}: unreadable as UTF-8 ({err})")
            continue
        for lineno, line in enumerate(text.splitlines(), start=1):
            for why in violations(line, compiled):
                failures.append(f"{name}:{lineno}: {why}: {line.strip()[:100]}")
    if failures:
        print("Documentation guard failed:")
        for item in failures:
            print(f"  {item}")
        return 1
    print("Documentation guard passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
