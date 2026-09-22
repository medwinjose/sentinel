# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- **Core Engine**: Implemented high-performance Limit Order Book (LOB) matching engine in Rust.
- **Python Pipeline**: Built a data pipeline to fetch and process Binance L2 aggTrades.
- **Hawkes Calibration**: Added Maximum Likelihood Estimation (MLE) to fit Hawkes processes to empirical crypto order flow.
- **Agent Ecology**: Added `NoiseTrader`, `InformedTrader`, and `Spoofer` agents for LOB simulation.
- **Trust Scorer**: Added real-time toxicity and cancel-ratio evaluation metrics.
- **Market Maker**: Built a trust-aware Avellaneda-Stoikov market maker.
- **Monitoring**: Wired up Prometheus metrics export and a local Grafana dashboard.
- **Statistical Analysis**: Setup Rayon-based multi-seed ablation tests.

### Fixed
- Fixed AS variance estimator blowing up in thin-book conditions by adding tick-derived clamps.
