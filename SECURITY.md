# Security Policy

## Supported versions

No version has been released. Only the current `master` branch is maintained.

## Scope

SENTINEL is an offline simulator and analysis pipeline. It does not trade, place orders on any
exchange or handle credentials. Its network activity is:

- `analysis/sentinel_analysis/data/fetch_binance_l2.py`, which reads Binance's public market-data
  REST endpoints (one Python test calls it);
- the optional Prometheus exporter (`metrics` feature), which no program starts today. Once
  started it serves plain HTTP without authentication on all network interfaces;
- the docker-compose monitoring stack, which publishes Prometheus (port 9090) and Grafana (port
  3000) on all interfaces, with Grafana's default password. Run it only on a trusted machine and
  network.

None of these is designed to face untrusted network traffic.

## Reporting a vulnerability

Please open a GitHub issue describing the problem.
