# Contributing to SENTINEL

SENTINEL is a solo research project. Bug reports and small fixes are welcome as issues or pull
requests; large feature additions are unlikely to be merged while the research design is settling.

## Engineering rules

1. **No `unwrap()`, `expect()` or `panic!` in non-test code.** Return `Result` or handle the
   case. Clippy denies all three; tests are exempt (`engine/clippy.toml`).
2. **Deterministic simulation.** Every run is reproducible from its seed: no OS entropy
   (`thread_rng`), wall-clock time or thread scheduling in agent logic.
3. **Clean lints and formatting.**
4. **Documentation describes the code as it is.** A planned change is written as "planned", and
   every reported number names the command and the file it came from.
5. **Tests check mechanics, not results.** No test asserts that a result is significant, and tests
   write files only in temporary folders. A regression test is checked by putting the old behaviour back and seeing it
   fail. A change that alters simulated behaviour updates the fingerprint test in the same commit.

## Build and checks

From `engine/`:

```bash
cargo build --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace
cargo bench -p sentinel-core --bench lob_benchmark -- --test
```

The Kani proofs of the order book (Linux or macOS, with Kani installed) run with
`cargo kani -p sentinel-core`; CI runs them on every push.

From `analysis/`, in a virtual environment with the package installed
(`python -m pip install -e ".[dev,ml]"`; the extra `ml` installs scikit-learn, used by the
trees and the network of the prediction benchmark; the extra `deep` installs PyTorch, used by
the sequence network of the FI-2010 benchmark, whose tests are skipped without it):

```bash
python -m pytest
```

From the repository root:

```bash
bash scripts/check-docs.sh
```

To run the simulation, from `engine/`:

```bash
cargo run --release -p sentinel-agents --bin sentinel-sim -- run --seed 42
cargo run --release -p sentinel-agents --bin sentinel-sim -- sweep --out sweep.csv
```

CI runs these checks on every push and pull request to `master`. The latency and throughput
measurements, and the commands that repeat them, are in `docs/benchmarks.md`.

## Commit messages

```
type(scope): summary in imperative mood

- What changed and why, one fact per bullet (optional body).
```

- `type`: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `ci`, `build`, `chore` or `style`.
- `scope` (optional): the component changed, for example `book`, `matching`, `agents`, `spoofer`,
  `mm`, `trust`, `hawkes`, `data`, `analysis`, `bench`, `ci` or `docs`.
- Summary: imperative mood, first word in lower case unless it is a proper noun, no final full
  stop, at most 72 characters.
- Body: wrapped at about 72 columns, facts only.
- One logical change per commit, with its tests and documentation.
