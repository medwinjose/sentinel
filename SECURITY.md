# Security Policy

## Scope

SENTINEL is an offline simulator and analysis pipeline. It does not trade, place orders on any
exchange or handle credentials. The only network activity is:

- `analysis/sentinel_analysis/data/fetch_binance_l2.py`, which reads Binance's public market-data
  REST endpoints;
- the optional Prometheus exporter (`metrics` feature), which serves plain HTTP on a local port
  once something starts it;
- the docker-compose monitoring stack, whose Grafana uses default credentials. Keep it on
  localhost.

None of these is designed to face untrusted network traffic.

## Reporting a vulnerability

Please open a GitHub issue describing the problem.
