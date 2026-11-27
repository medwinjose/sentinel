# Security Policy

## Supported versions

No version has been released. Only the current `master` branch is maintained.

## Scope

SENTINEL is an offline simulator and analysis pipeline. It does not trade, place orders on any
exchange or handle credentials. The Rust code opens no network connection and no listening port.
The only network activity is `analysis/sentinel_analysis/data/fetch_binance_l2.py`, which reads
Binance's public market-data REST endpoints (one Python test calls it).

## Reporting a vulnerability

Please open a GitHub issue describing the problem.
