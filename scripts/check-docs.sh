#!/usr/bin/env bash
# Documentation guard entry point; the checks live in check_docs.py. Run from the repository root.
set -euo pipefail
cd "$(dirname "$0")/.."
if command -v python3 >/dev/null 2>&1; then exec python3 scripts/check_docs.py; fi
exec python scripts/check_docs.py
