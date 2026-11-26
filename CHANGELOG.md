# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). No version has been released yet.

## [Unreleased]

### Added
- Price-time priority limit order book in Rust (`sentinel-core`) with an inbound SPSC ring buffer.
- Hawkes-driven agents: noise trader, directional trader, spoofer, and a tabular Q-learning
  spoofer (`sentinel-agents`).
- Per-agent trust scorer (markout, cancel ratio, order lifetime, aggressiveness).
- Avellaneda-Stoikov market maker whose risk aversion scales with the agents' mean trust score.
- Multi-seed regime sweep and a 30-cell phase-boundary sweep, both run as Rust tests.
- Property-based tests of order book invariants (`proptest`).
- Python pipeline for Binance BTCUSDT depth and trades, Hawkes MLE calibration and
  goodness-of-fit checks.
- Prometheus exporter module and a docker-compose Prometheus/Grafana stack (not yet connected).
- CI running rustfmt, clippy, the Rust tests, the Python tests and a documentation check.

### Fixed
- Clamped the market maker's variance estimate and spread, which grew without bound in thin books.
- Ecology tests updated to the spoofer's config-struct constructor; they did not compile.
- The quantity-conservation property test now asserts conservation instead of discarding the sum.
- Two Python tests wrote their outputs into the local `data/` directory, overwriting the data
  manifest; they now use a temporary directory.

### Changed
- The conservation property test compares with the book's own resting quantities, read
  through the new `OrderBook::order` and `OrderBook::resting_quantity` queries.
- README restructured around the problem, approach, architecture, results, engineering, quick
  start, roadmap and limitations, and checked against the code. It describes the adversary model
  as implemented, including that no agent can see book depth.
- CONTRIBUTING states the build steps and the commit message standard.
- SECURITY states the supported version and which network interfaces the monitoring tools use.

### Removed
- Result figures previously in the README: an ablation at 500 seeds per regime and a 30-cell
  phase-boundary map, both measured with a quantity that reflects spread capture rather than
  adverse selection, and latency figures recorded at the 100 ns resolution of the Windows timer.
- Working notes, root scratch files, the superseded N = 30 ablation CSV and two empty
  placeholder crates.
- The placeholder `sentinel-agents` binary, which only printed a greeting.
- A hand-written order-book timing example superseded by the Criterion benchmark of the same name.
- The Pareto and phase-boundary figures, which plotted the withdrawn metric; plots are now
  local outputs.
