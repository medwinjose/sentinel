# Scripts

Run everything from the repository root.

| Script | What it does |
|---|---|
| [`check-docs.sh`](check-docs.sh) | Checks every tracked page: links, headings and file names that do not exist, wording that claims more than was measured, and internal labels. CI runs it. It starts [`check_docs.py`](check_docs.py). |
| [`planted_bugs/plant.py`](planted_bugs/plant.py) | Puts a fixed set of bugs into a copy of the engine, each switched on by its number, so that one build serves every bug. |
| [`planted_bugs/specified.py`](planted_bugs/specified.py) | The bugs that the TLA+ specifications plant in themselves, at the matching place of the code. |
| [`planted_bugs/run.py`](planted_bugs/run.py) | Runs every check against every bug, one bug at a time, on Linux. |
| [`planted_bugs/report.py`](planted_bugs/report.py) | Turns the runs into tables. |

Checks that belong to one part are kept beside it: [`spec/check.py`](../spec/check.py) runs the model
checker, and the programs of the fault simulations are listed in
[docs/operations.md](../docs/operations.md).
