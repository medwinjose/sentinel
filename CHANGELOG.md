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
- CI running rustfmt, clippy and the Rust tests.

### Fixed
- Clamped the market maker's variance estimate and spread, which grew without bound in thin books.
- Ecology tests updated to the spoofer's config-struct constructor; they did not compile.
- The quantity-conservation property test now asserts conservation instead of discarding the sum.
- Two Python tests wrote their outputs into the local `data/` directory, overwriting the data
  manifest; they now use a temporary directory.

### Changed
- README rewritten to describe the code as it is; earlier result and latency figures withdrawn
  pending fixes to the simulation and its metric.
- README describes the adversary model as implemented, including that no agent can see book
  depth, so spoofing cannot yet mislead the market maker.

### Removed
- Session working notes, root scratch files, the superseded N = 30 ablation CSV and two empty
  placeholder crates.
- The placeholder `sentinel-agents` binary, which only printed a greeting.
- A hand-written order-book timing example superseded by the Criterion benchmark of the same name.
- The Pareto and phase-boundary figures, which plotted the withdrawn metric; plots are now
  local outputs.
