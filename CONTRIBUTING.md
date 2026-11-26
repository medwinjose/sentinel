# Contributing to SENTINEL

SENTINEL is a solo research project. Bug reports and small fixes are welcome as issues or pull
requests; large feature additions are unlikely to be merged while the research design is settling.

## Engineering rules

1. **No `unwrap()` or `expect()` in non-test code.** Return `Result` or handle the case. Tests may
   unwrap. (Open exception: `agents/src/metrics.rs` and `core/src/bin/tail_latency_harness.rs`
   still use them.)
2. **Deterministic simulation.** Every run is reproducible from its seed: no OS entropy
   (`thread_rng`), wall-clock time or thread scheduling in agent logic.
3. **Clean lints and formatting.**
4. **Documentation describes the code as it is.** A planned change is written as "planned", and
   every reported number names the command and the file it came from.

## Checks

From `engine/`:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features sentinel-agents/metrics -- -D warnings
cargo test --workspace
```

From `analysis/`:

```bash
pytest
```

From the repository root:

```bash
python scripts/check_docs.py
```

CI runs the same checks on every push and pull request to `master`.
