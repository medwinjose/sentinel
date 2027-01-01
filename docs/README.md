# Documentation

One page per topic. New here: [architecture](architecture.md) for how the parts fit together,
[quant](quant.md) for every finding on markets, [testing](testing.md) for how the claims are checked,
[limitations](limitations.md) for what the project does not show.

## The exchange

| Page | What it covers |
|---|---|
| [architecture](architecture.md) | Every component, what it does and how the parts fit together |
| [operations](operations.md) | Starting, stopping and watching the programs; ports and files; what to do when a start fails |
| [protocol](protocol.md) | Order entry over TCP: messages, sessions, resending; the market-data feed |
| [risk](risk.md) | Checks before an order reaches the book, and the kill switch |
| [durability](durability.md) | Write-ahead log, snapshots, recovery after a crash |
| [replication](replication.md) | Replicas that apply the same log, and how a wrong one is found and rebuilt |
| [consensus](consensus.md) | The sequencer on 3 or 5 nodes: leader failover, no acknowledged request lost |
| [bft](bft.md) | Ordering with replicas that may lie, and the evidence that excludes them |
| [cluster](cluster.md) | The whole exchange as processes with one command, with failures on the way |
| [scheduler](scheduler.md) | Experiments that survive lost workers and wrong results |
| [observability](observability.md) | Metrics, traces and the latency objectives |

## How it is checked

| Page | What it covers |
|---|---|
| [testing](testing.md) | What each part is checked with, and the bugs planted to test the checks |
| [planted-bugs](planted-bugs.md) | One set of 214 bugs run against every check of the exchange: which check finds which |
| [formal-verification](formal-verification.md) | TLA+ specifications, their bounds, and the Kani proofs |
| [fuzzing](fuzzing.md) | Parsers fed with hostile input, and clients that flood or do not read |
| [benchmarks](benchmarks.md) | Latency and throughput of the order book |
| [limitations](limitations.md) | What is not done, not shown, or failed its own criteria |

## Real market data

| Page | What it covers |
|---|---|
| [quant](quant.md) | **Every finding on one page,** with data, method, interval and command |
| [data-pipeline](data-pipeline.md) | Which files, how the book is rebuilt, and where the data has holes |
| [empirical-microstructure](empirical-microstructure.md) | Order flow, impact, micro-price, volatility, clustering of orders |
| [price-discovery](price-discovery.md) | Which of three exchanges moves first |
| [signal-research](signal-research.md) | Signals tested with control of the whole search |
| [fi2010-benchmark](fi2010-benchmark.md) | A public prediction benchmark, and what its labels measure |
| [order-level](order-level.md) | The trust weights on every order of a real exchange |
| [backtester](backtester.md) | Replay of level-2 data with a queue-position fill model |
| [quoting-strategies](quoting-strategies.md) | Four market-making rules compared |
| [execution-schedules](execution-schedules.md) | How to spread a large order over 30 minutes |
| [exchange-latency](exchange-latency.md) | What latency costs a market maker |

## The simulated market and the defence against spoofing

| Page | What it covers |
|---|---|
| [threat-model](threat-model.md) | What the adversaries do and what the defender can see |
| [market-maker](market-maker.md) | The Avellaneda–Stoikov market maker and its parameters |
| [execution-metrics](execution-metrics.md) | Markouts, adverse selection and exact P&L attribution |
| [stylised-facts](stylised-facts.md) | How the simulated book compares with real ones, and why it is not called calibrated |
| [depth-trust](depth-trust.md) | The trust weights, and how well they tell a spoofer's orders |
| [preregistration](preregistration.md) | The plan of the main experiment, fixed before its runs |
| [confirmatory](confirmatory.md) | **The main experiment:** the weights against reading and ignoring depth |
| [informative-depth](informative-depth.md) | The same where honest depth foretells the price |
| [robustness](robustness.md) | Other settings, and a spoofer that adapts |
| [learning-from-trades](learning-from-trades.md) | A market maker that learns from what its trades cost it |
| [network-clients](network-clients.md) | The agents as clients of the exchange, each with its own latency |
| [python-interface](python-interface.md) | The engine from Python |

Result files are in [evidence](evidence), figures in [figures](figures); each page names the command that
makes them.
