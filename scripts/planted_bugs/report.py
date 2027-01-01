"""Turns the runs of `run.py` into the tables of docs/planted-bugs.md.

    python scripts/planted_bugs/report.py planted.json results.jsonl [--out docs/evidence/planted-bugs.json]
    python scripts/planted_bugs/report.py --table docs/evidence/planted-bugs.json

The first form writes one record per bug (what it changes, what each check
did) and prints the tables; the second prints them from the committed file.
"""

import argparse
import json
import re
from math import sqrt
from pathlib import Path

CHECKS = ["examples", "generated input", "replay of the model", "simulated clusters in the tests", "network",
          "fault simulation", "fault simulation with the history check", "simulation with a lying replica",
          "stop at every write", "fuzzing"]
SUITE = CHECKS[:5]
# Written because one of the specified bugs passed every test there was.
LATER = """a_leader_does_not_commit_a_record_of_an_earlier_term_by_counting_copies
a_follower_commits_only_records_it_has_matched_with_the_leader a_rebuild_takes_the_state_of_a_replica_that_agreed
a_view_change_holds_only_certificates_that_prove_what_they_say
a_new_view_starts_above_the_newest_checkpoint_its_view_changes_show
a_new_view_takes_the_batch_prepared_in_the_latest_view a_primary_signs_one_new_view_for_a_view_also_after_a_restart
a_new_view_is_kept_whole_even_below_the_primarys_checkpoint""".split()


def wilson(k: int, n: int) -> tuple[float, float]:
    """95 % interval for a share."""
    if n == 0:
        return 0.0, 1.0
    z, p = 1.959964, k / n
    mid, half = (p + z * z / (2 * n)), z * sqrt(p * (1 - p) / n + z * z / (4 * n * n))
    return max(0.0, (mid - half) / (1 + z * z / n)), min(1.0, (mid + half) / (1 + z * z / n))


def merge(planted: dict, lines: list[str]) -> dict:
    """One record per bug; the last run of a bug counts."""
    local = re.compile(r"/\S*?/(?=crates/)")  # where the build was
    runs = {}
    for text in lines:
        r = json.loads(text)
        runs[r["id"]] = r["checks"]
    bugs = []
    for b in planted["bugs"]:
        c = runs[b["id"]]
        keep = {k: b[k] for k in ("id", "set", "part", "name", "file", "line", "fn", "old", "new") if k in b}
        keep["caught"] = {k: {"by": [local.sub("", x) for x in c[k]["by"][:6]], "failures": len(c[k]["by"]), "after": c[k]["after"]}
                          for k in CHECKS if c[k]["caught"]}
        bugs.append(keep)
    return {"seed": planted["seed"], "per_part": planted["per_part"], "places": planted["places"],
            "did_not_compile": len(planted["did_not_compile"]), "bugs": bugs}


def count(bugs: list[dict]) -> dict:
    """Per check: caught, found by no other check, and the median time to the first failure."""
    out = {}
    for k in CHECKS:
        hit = [b for b in bugs if k in b["caught"]]
        times = sorted(b["caught"][k]["after"] for b in hit if b["caught"][k]["after"] is not None)
        out[k] = {"caught": len(hit), "only": sum(len(b["caught"]) == 1 for b in hit),
                  "median_s": times[len(times) // 2] if times else None}
    return out


def without_later(b: dict) -> bool:
    """Whether the bug is still caught when the tests written because of such bugs are left out."""
    for k, v in b["caught"].items():
        if k not in SUITE or v["failures"] > len(v["by"]) or any(not any(t in x for t in LATER) for x in v["by"]):
            return True
    return False


def tables(d: dict) -> None:
    for name in ("mechanical", "specified"):
        bugs = [b for b in d["bugs"] if b["set"] == name]
        n, any_ = len(bugs), sum(bool(b["caught"]) for b in bugs)
        lo, hi = wilson(any_, n)
        print(f"\n## {name}: {n} bugs, {any_} caught ({any_ / n:.1%} [{lo:.1%}, {hi:.1%}])\n")
        print("| Check | Caught | Share | Only this check | Median time |\n|---|---|---|---|---|")
        for k, v in count(bugs).items():
            lo, hi = wilson(v["caught"], n)
            print(f"| {k} | {v['caught']} | {v['caught'] / n:.0%} [{lo:.0%}, {hi:.0%}] | {v['only']} | "
                  f"{'' if v['median_s'] is None else str(v['median_s']) + ' s'} |")
        suite = sum(any(k in SUITE for k in b["caught"]) for b in bugs)
        rest = sum(any(k not in SUITE for k in b["caught"]) for b in bugs)
        print(f"\nThe test suite as a whole: {suite}; the campaigns and fuzzing as a whole: {rest}")
        parts = list(dict.fromkeys(b["part"] for b in bugs))
        print("\n| Part | Bugs | Caught | " + " | ".join(CHECKS) + " |\n|" + "---|" * (len(CHECKS) + 3))
        for p in parts:
            of = [b for b in bugs if b["part"] == p]
            print(f"| {p} | {len(of)} | {sum(bool(b['caught']) for b in of)} | "
                  + " | ".join(str(sum(k in b["caught"] for b in of)) for k in CHECKS) + " |")
    spec = [b for b in d["bugs"] if b["set"] == "specified"]
    print(f"\nSpecified bugs caught without the {len(LATER)} tests written because of them: "
          f"{sum(map(without_later, spec))} of {len(spec)}")
    print("\n## Only one check\n")
    for b in d["bugs"]:
        if len(b["caught"]) == 1:
            k, v = next(iter(b["caught"].items()))
            print(f"- {b['id']} {b['part']} {b['file']}:{b['line']} {b['name']} -> {k}: {v['by'][0][:150]}")
    print("\n## Not caught\n")
    for b in d["bugs"]:
        if not b["caught"]:
            print(f"- {b['id']} {b['part']} {b['file']}:{b['line']} ({b.get('fn', '')}) {b['name']}: "
                  f"{' '.join(b.get('old', '').split())[:120]} {b.get('verdict', '')}")


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("files", nargs="*", type=Path)
    p.add_argument("--table", type=Path)
    p.add_argument("--out", type=Path)
    a = p.parse_args()
    if a.table:
        data = json.loads(a.table.read_text(encoding="utf-8"))
    else:
        planted, results = a.files
        data = merge(json.loads(planted.read_text(encoding="utf-8")), results.read_text(encoding="utf-8").splitlines())
        if a.out:
            a.out.write_text(json.dumps(data, indent=1, ensure_ascii=False) + "\n", encoding="utf-8", newline="\n")
    tables(data)


if __name__ == "__main__":
    main()
