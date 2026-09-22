# Contributing to SENTINEL

Thanks for checking out SENTINEL. Since this is currently a solo research project and portfolio piece, I am not actively looking for large feature additions. However, if you spot a bug or want to tweak the LOB engine, feel free to open an issue or pull request.

## Engineering Principles

I maintain a few personal engineering principles for this project to preserve the engine's integrity and deterministic guarantees. If you open a PR, please keep these in mind:

1. **Zero `unwrap()` in Production**
   - The LOB and agent logic must gracefully handle all error states. Return `Result` or use safe fallbacks. `unwrap()` is fine in `#[cfg(test)]` modules.
   
2. **Deterministic Execution**
   - The simulation must be 100% reproducible given the same random seed.
   - Do not rely on OS entropy (`thread_rng`), global system time, or multithreading race conditions for agent logic.

3. **Pass Lints & Formatter**
   - Ensure `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt` pass cleanly.

## Running the Test Suite

To run the validation suite locally:
   ```bash
   cd engine
   cargo fmt --check
   cargo clippy --workspace --all-targets -- -D warnings
   cargo clippy --workspace --all-targets --features sentinel-agents/metrics -- -D warnings
   cargo test --workspace
   cargo test --workspace --features sentinel-agents/metrics
   ```
4. Submit a Pull Request. CI will run the validation suite automatically.

## Python Data Pipeline

If you are contributing to the `sentinel_analysis` Python package:
- Ensure the code is formatted with `black`.
- Run linting with `ruff check .`.
- Ensure the test suite passes via `pytest`.
