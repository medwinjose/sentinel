# SENTINEL

> Trust-aware adversarial market microstructure simulator & high-performance limit order book engine.

[![CI](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml/badge.svg)](https://github.com/medwinjose/sentinel/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![Rust](https://img.shields.io/badge/Rust-1.80+-orange.svg)](https://www.rust-lang.org/)
[![Python](https://img.shields.io/badge/Python-3.14+-blue.svg)](https://www.python.org/)

## Overview

SENTINEL is a personal research environment I built to study adversarial market microstructures and develop robust liquidity provision strategies. 

In modern electronic limit order books (LOBs), automated market makers (MMs) provide critical liquidity. However, this liquidity provision is constantly under attack by adversarial actors — informed traders picking off stale quotes and spoofers injecting toxic, deceptive order flow to manipulate the spread. 

I built SENTINEL to model these dynamics. It combines a custom high-performance Limit Order Book (LOB) written in Rust with a Python data pipeline that calibrates self-exciting Hawkes processes from Binance data.

### Features
- **High-Performance LOB Core**: A strict, zero-allocation (steady state), deterministic matching engine written in Rust, achieving sub-microsecond latency.
- **Hawkes-Calibrated Noise Flow**: A Python data pipeline that calibrates multidimensional Hawkes processes from empirical Binance L2 data, projecting realistic self-exciting arrival rates into the simulator.
- **Three-Agent Ecology**: Rust agents simulating distinct market participants:
  - `NoiseTrader`: Provides the baseline background liquidity and volume.
  - `InformedTrader`: Exploits directional signals to pick off the MM.
  - `Spoofer`: Generates high-volume fleeting orders to distort the book shape.
- **Trust & Toxicity Scoring**: A real-time engine that dynamically evaluates agent behaviour (cancel ratios, quote lifetimes) to produce a `[0, 1]` trust score.
- **Trust-Aware Avellaneda-Stoikov MM**: An adaptive baseline MM that scales its risk aversion ($\gamma$) against the measured toxicity of the book, dynamically widening its spread to defend against spoofing and adverse selection.

## Architecture

```mermaid
graph TD
    subgraph Python Pipeline
        A[Binance L2 Data] -->|AggTrades| B[Data Preprocessor]
        B --> C[Hawkes MLE Calibration]
        C -->|Kernel Parameters| D(Rust Simulator config)
    end

    subgraph Rust Simulation Engine
        D --> E{Agent Ecology}
        E -->|Noise Flow| F[Noise Trader]
        E -->|Directional Flow| G[Informed Trader]
        E -->|Toxic Flow| H[Spoofer]
        
        F --> I[Order Book Core]
        G --> I
        H --> I
        
        I -->|LOB State & Trades| J[Trust Scorer]
        J -->|Toxicity Metric| K[Avellaneda-Stoikov MM]
        K -->|Liquidity| I
    end
    
    subgraph Monitoring
        I -.->|Telemetry| L(Prometheus / Grafana)
    end
```

## Performance Benchmarks

The core order book matching engine is highly optimized, exhibiting sub-microsecond latency for standard operations on a pre-populated book (N=20,000 orders).

| Operation | Mean | p50 (Median) | p99 | p99.9 |
| :--- | :--- | :--- | :--- | :--- |
| **Insert (Resting)** | 233 ns | 233 ns | 556 ns | 556 ns |
| **Cancel (Resting)** | 1.10 µs | 1.06 µs | 2.46 µs | 2.46 µs |
| **Cross (Partial Fill)**| 510 ns | 470 ns | 1.44 µs | 1.44 µs |
| **Cross (Full Fill)** | 8.44 µs | 8.01 µs | 20.75 µs | 20.75 µs |

## Key Results

Multi-regime ablation study (N=500 seeds per regime, Rayon-parallelised) comparing the unmodified Avellaneda-Stoikov baseline against the trust-aware modifier across three market conditions:

| Regime | Mean AS Cost Δ | Welch's t | 95% CI | p < 0.01? |
| :--- | :--- | :--- | :--- | :--- |
| **Extreme Toxicity** | +10,844 ticks | 3.50 | [7,070 – 14,618] | ✓ |
| Low Volatility | -8,211 ticks | -0.55 | [-22,183 – 5,762] | ✗ |
| Medium Volatility | -421 ticks | -0.03 | [-16,745 – 15,902] | ✗ |

The trust-aware modifier significantly reduces adverse selection cost when toxic flow is high (Extreme Toxicity regime: spoofer λ₀=10, informed λ₀=5). In calmer regimes the modifier's spread-widening costs offset its protective benefit — this is the expected trade-off.

*(Data sourced from [engine/benches/results/sweep_results.csv](engine/benches/results/sweep_results.csv))*

### Phase-Boundary Analysis (N=1000 per cell)

To map the exact profitability boundary, a 2D parameter sweep was conducted over Spoofer Activity (λ₀ = 0 to 10) and Noise Flow (λ₀ = 0.2 to 1.8). At N=1000 seeds per cell (30,000 paired simulations total):
- The trust-aware modifier achieves statistically significant outperformance (p < 0.01) against the baseline strictly in the **high-toxicity, low-to-medium noise** phase space (Spoofer λ₀ ≥ 8, Noise λ₀ ≤ 1.0).
- As noise flow increases, the signal-to-noise ratio degrades, causing the Trust Scorer to generate false positives. This shifts the phase boundary, requiring proportionally extreme toxicity to justify the modifier's spread-widening cost.

*(See full grid in [engine/benches/results/phase_boundary_results.csv](engine/benches/results/phase_boundary_results.csv) and heatmap in [engine/benches/results/phase_boundary.png](engine/benches/results/phase_boundary.png))*

## Testing & Quality Assurance

SENTINEL enforces strict market mechanics through **Property-Based Testing** (`proptest`). The matching engine is fuzz-tested against thousands of randomized order interleavings to guarantee:
- **Share Conservation**: Total shares bought across all fills must exactly equal total shares sold, with zero truncation.
- **Ledger Invariants**: Traders cannot spend un-reserved capital or sell short without assets.
- **Price-Time Priority**: Resting orders are always hit in strict price-time precedence, across arbitrarily deep books and partial fills.

## Quick Start

### 1. Clone & Build
```bash
git clone https://github.com/medwinjose/sentinel.git
cd sentinel/engine
cargo build --release
```

### 2. Run Tests & Validation
```bash
cargo test --workspace
```

### 3. Run with Monitoring
To run the simulation with Prometheus metrics export enabled:
```bash
cargo run --features metrics
```
This exposes a `/metrics` endpoint on port `9100`. To view the live dashboards, bring up the monitoring stack:
```bash
cd ../monitoring
docker-compose up -d
```
Access Grafana at [http://localhost:3000](http://localhost:3000) (default login: `admin`/`admin`).
