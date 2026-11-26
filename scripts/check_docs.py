"""Documentation guard.

Fails if a tracked text file contains wording that this repository has retired:
session labels, tool attribution, audience labels, or performance and result claims
that no recorded run supports. Run from the repository root:

    python scripts/check_docs.py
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


def tracked_files() -> list[str]:
    out = subprocess.run(
        ["git", "ls-files"], check=True, capture_output=True, text=True
    ).stdout
    return [line for line in out.splitlines() if line]


def main() -> int:
    compiled = [(re.compile(p, re.IGNORECASE), why) for p, why in RULES]
    failures: list[str] = []
    for name in tracked_files():
        if name in SKIP_FILES or Path(name).suffix.lower() not in TEXT_SUFFIXES:
            continue
        try:
            text = Path(name).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError) as err:
            failures.append(f"{name}: unreadable as UTF-8 ({err})")
            continue
        for lineno, line in enumerate(text.splitlines(), start=1):
            for rx, why in compiled:
                if rx.search(line):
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
