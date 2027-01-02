# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/). No version has been released yet.

## [Unreleased]

### Added
- One set of 214 planted bugs run against ten checks of the exchange: which check finds which bug
  (`docs/planted-bugs.md`, `docs/evidence/planted-bugs.json`, `scripts/planted_bugs/`).
- 21 tests of the exchange, and five existing ones extended, for rules that no test covered. Among them: a
  node of the replicated exchange starts with its risk limits, a rebuild asks another replica when its source
  goes down, votes of an excluded replica are not counted, and damaged or foreign log files are refused.
  The code was correct.
- A TLA+ specification of the ordering that tolerates lying replicas (`spec/Byzantine.tla`): agreement,
  votes that are never contradicted, also after a restart, and no proof against a correct replica,
  checked on small models with one liar; 17 planted bugs are reported. Two of the larger models did not
  finish (`docs/formal-verification.md`).
- Five tests of the Byzantine-fault-tolerant ordering for rules that no test covered: a view change
  holds only valid certificates, a new view starts above the newest checkpoint shown and takes the
  batch prepared in the latest view, a primary signs one new view for a view, and it keeps the whole
  of it, also below its own checkpoint. The code was correct.
- How to start, stop, restart and watch the programs, with their ports and files, and what to do when
  one does not start (`docs/operations.md`).
- The documentation check fails on a link to a file or heading that does not exist.
- `sentinel-gateway` names the snapshots it skipped at start, with the reason.
- The backtester's quoter can set its distances by its own fills and by the trades it sees
  (`--width-step`, `--width-fade`, `--width-open`, `--width-limit`, `--table-memory`);
  on recorded prices it loses less only by trading less (`docs/quoting-strategies.md`,
  `docs/evidence/learning-quotes.json`, `sentinel_analysis.learning_quotes`).
- Forecasts of the next day's variance on four months of trades: too few days are left for a finding
  (`docs/empirical-microstructure.md`, `docs/evidence/volatility-daily.json`,
  `sentinel_analysis.empirical.volatility_daily`).
- Depth weights learned from what the depth at each distance foretold, on real orders
  (`docs/order-level.md`, `docs/evidence/learned-depth.json`,
  `sentinel_analysis.empirical.learned_depth`, `order-log --distances-out`).
- A market maker that learns from trades (`sentinel_agents::costly_evidence`): it widens each side by
  its own losses, leans on depth as far as depth foretold the price, and takes the half-spread that
  would have earned most; with a second market maker beside it, a scripted spoofer that pauses, and a
  learning spoofer rewarded for the market maker's loss. Off by default (options of `depth-trust`).
- Its comparison with a market maker that always quotes wider, which it does not beat, and with the
  earlier ones, which it does, each facing the strongest attack found against it
  (`docs/learning-from-trades.md`, `docs/evidence/costly-evidence.json`,
  `sentinel_analysis.costly_evidence`).
- Fuzz target `ordering`: the wire decoder, a replica that has already executed requests, and its
  files (`docs/fuzzing.md`).
- Every finding on markets on one page, with method, interval and command (`docs/quant.md`); a test
  compares its figures with the result files (`analysis/tests/test_findings.py`).
- The depth weights applied to every order of a real exchange on 30 days: they foretell cancels and
  make depth less informative (`docs/order-level.md`, `docs/evidence/order-level.json`,
  `docs/figures/order-level.svg`, `sentinel_agents::order_log`, the program `order-log` and
  `sentinel_analysis.empirical.order_level`).
- The Byzantine-fault-tolerant ordering as processes over loopback TCP (`sentinel_bft::net`): a wire
  decoder with one encoding for each message, connections that prove their key, keys from the
  operating system, and clients that accept f + 1 matching signed answers. `bft_bench network` compares
  it with the crash-tolerant cluster (`docs/bft.md`).
- Its replicas keep votes, certificates, checkpoints and state on disk and write each before they
  say it, so that one that restarts cannot contradict itself. `bft_restarts` stops them at every
  single write of a simulated run.
- `sentinel-cluster byzantine`: four replicas as processes, one of which lies, a correct one killed
  and restarted, and the evidence against the liar checked from the public keys alone
  (`docs/cluster.md`, a CI step).
- `long_run`: one gateway over millions of requests, with the largest heap, snapshot and files on
  disk in each tenth of the run (`docs/durability.md`).
- A client confirms the reports it has stored, and the server forgets them (request `Confirm`,
  report `Confirmed`); the clients of this repository do it by themselves every 1,000 reports.
- `consensus_bench flood`: clients that send without waiting for answers, with the elections, the
  longest step of each node's protocol thread and the slowest answer to a client beside them.
- Which of three venues moves first: lead and lag, component and information shares of bitcoin
  perpetuals on Binance, Bybit and OKX, checked on simulated prices and feeds first
  (`docs/price-discovery.md`, `sentinel_analysis.empirical.price_discovery`,
  `docs/evidence/price-discovery.json`, `docs/evidence/price-discovery-quotes.json`,
  `docs/evidence/price-discovery-recovery.json`, `docs/figures/price-discovery.svg`).
- `sentinel_analysis.data.venue_quotes`: loader for the quote and trade files of several venues.
- The depth weights against a spoofer that adapts and in 56 settings, carried out once as planned on
  1,000 seeds: an attacker that knows the weights beats them in both markets, and against the
  standard spoofer the earlier findings hold in 110 of 112 comparisons (`docs/robustness.md`,
  `docs/evidence/robustness.json`, `docs/evidence/robustness-runs.csv`,
  `docs/figures/robustness.svg`).
- The plan of the test of the depth weights in 56 settings and against a spoofer that adapts, fixed
  before its seeds are run: scripted attacks found by a search and learning spoofers trained against
  each way of reading depth (`docs/robustness.md`, `docs/evidence/robustness-plan.json`,
  `docs/evidence/robustness-tables.csv`, `sentinel_analysis.robustness`).
- `depth-trust --settings`, `--train` and `--tables`: many settings in one call, and the adaptive
  spoofer trained against each way of reading depth; runs of a fixed time (`SimConfig::lasting`,
  `--seconds`) and options for the traders' rates, lifetimes and distances.
- The adaptive spoofer can split its layers, be rewarded for moving the market maker's quotes
  (`Reward::Displacement`) and, against weighted depth, be told the weight of its own orders. Off by
  default. Runs also report how far the market maker quotes from the value and every agent's P&L.
- The comparisons of the depth weights in the market whose honest depth is informative, carried out
  once as planned on 1,000 seeds: the weights lower the market maker's adverse selection against
  reading depth in full and against ignoring it (`docs/informative-depth.md`,
  `docs/evidence/confirmatory-informative.json`, `docs/evidence/confirmatory-informative-runs.csv`,
  `docs/figures/confirmatory-informative.svg`).
- The plan of the comparisons of the depth weights in the market whose honest depth is informative,
  fixed before its seeds are run (`docs/informative-depth.md`,
  `docs/evidence/preregistration-informative.json`, `confirmatory pilot --market informative`).
- A simulated market whose honest depth is as informative as in the exchange data: resting orders of
  people who observe the value with an error (`NoiseSetup::informed_quote_rate`, off by default),
  their rate set by a rule fixed beforehand, and the measure it rests on, how well the order
  imbalance foretells the next move of the mid (`depth_signal`, `depth-trust --signal`,
  `sentinel_analysis.informative_depth`, `docs/informative-depth.md`).
- The confirmatory experiment on the depth weights, carried out once as planned on 1,000 seeds: the
  weights lower the market maker's adverse selection against reading depth in full and lose to
  ignoring depth (`docs/confirmatory.md`, `docs/evidence/confirmatory.json`,
  `docs/evidence/confirmatory-runs.csv`, `docs/figures/confirmatory.svg`).
- The plan of the confirmatory experiment on the depth weights, fixed before its seeds are run
  (`docs/preregistration.md`, `docs/evidence/preregistration.json`), and the program that carries it
  out and judges it (`sentinel_analysis.confirmatory`).
- `depth-trust --theta` and `--psi`: how strongly the noise trader and the market maker react to
  the order imbalance.
- One command that starts the whole exchange as processes on one machine and checks it
  (`engine/crates/cluster`, `docs/cluster.md`, a CI job): three sequencer nodes, three replicas,
  the feed and the simulation's agents, with two nodes killed and one replica wrong on the way.
- A port on which a node serves its committed log to followers (`tail`), a feed server for a
  program that follows a log (`feed_server`), and agents that trade on a real exchange
  (`netsim::Wire`).
- The trust weights judged as a detector of spoofing orders (`sentinel_analysis.depth_detector`):
  error rates at a threshold set on other seeds, ROC and precision-recall curves, detection delay,
  and how each changes with the layer's size, distance, rate and number of orders (new options of
  `depth-trust`); results in `docs/evidence/depth-detector.json` and `docs/depth-trust.md`.
- A fault-tolerant scheduler for experiments (`engine/crates/jobs`, binary `sentinel-jobs`,
  `sentinel_analysis.scheduler`): a replicated job table with leases, retries, checkpoints handed
  on to the next worker, and repeated jobs that find out a worker returning wrong results; a
  seeded fault simulation with an independent auditor (`jobs_campaign`); `docs/scheduler.md`.
- Trust weights for displayed depth (`depth_trust`): each resting order counted by how likely
  orders like it are to stay, from an anonymous order feed; a score without order sizes and one
  from owner ids beside it; a spoofer that splits its layer (`layer_orders`); the `depth-trust`
  binary and `sentinel_analysis.depth_trust`. Off by default. Results on pilot seeds in
  `docs/evidence/depth-trust.json` and `docs/depth-trust.md`.
- Fuzz targets for everything in the gateway crate that reads bytes from a client, a peer or a
  file (`engine/fuzz`, `docs/fuzzing.md`), built on CI.
- A study of what the exchange's answer delay and a trader's latency cost a market maker:
  `consensus_bench latency` saves the measured delays (`--quantiles`, `--series`), the networked
  venue can hold the exchange's outputs for such delays (`NetConfig::exchange_delay`),
  `latency_study` runs the simulation, and `sentinel_analysis.latency` the replay and the
  statistics; results in `docs/evidence/exchange-latency.json` and `docs/exchange-latency.md`.
- The market maker's markout split by counterparty (`MmSummary::markout_by_counterparty`).
- Execution of parent orders on the backtester (`exec`, commands `execute` and `probe`): a
  quantity per slot worked by posting at the touch, by crossing, or by crossing when the
  displayed sizes lean against the order; an exact split of the cost against the mid at the
  start; the cost of crossing a given size at fixed times.
- A comparison of execution schedules (`sentinel_analysis.execution`): equal slots, the usual
  volume profile, the front-loaded schedule of Almgren and Chriss, and a rule that crosses when
  the book leans, with parameters from the training days; results in
  `docs/evidence/execution.json` and `docs/execution-schedules.md`.
- A metrics endpoint for the gateway (`--metrics`) and for the nodes of the replicated sequencer:
  counts and latency histograms in the Prometheus text format, on a loopback address only, off
  by default; traces of a record's stages on every node (`telemetry`, `instruments`,
  `consensus_net::start_observed`, `docs/observability.md`).
- `consensus_bench latency` measures the time from the moment a request was due to its answer at
  a fixed request rate; `feed_recovery` measures how feed subscribers recover under load.
- `NodeConfig::deferred_sync`: a node hands the syncs of its log and its snapshot files to the
  caller (`Action::Sync`, `Action::Snapshot`), with a slow simulated disk in the cluster
  simulation (`consensus_campaign --deferred-sync`).
- A prediction benchmark on the public FI-2010 dataset (Ntakaris et al., CC BY 4.0):
  `empirical/fi2010.py` converts the published files and recovers each sample's day and stock
  from them; `empirical/fi2010_benchmark.py` runs ridge regression (the dataset paper's),
  logistic regression, boosted trees and a one-hidden-layer network on the paper's nine anchored
  folds with settings chosen on a validation day, a shuffled-label control, a check of the label
  direction, and Holm's correction over the comparisons; `empirical/fi2010_deep.py` trains a
  convolutional and recurrent network on the last 100 samples on a GPU, deterministic, with a
  checkpoint after every epoch and resume. Optional extra `deep` (PyTorch). Results in
  `docs/evidence/fi2010*.json` and `docs/fi2010-benchmark.md`; the dataset is not redistributed.
- FI-2010 targets that start after everything a sample's features show
  (`empirical/fi2010_forward.py`), built from the dataset's prices: the same models against two
  trivial forecasts, with ranking scores, a shuffled control, a check that the time-derivative
  features contain the move into the next sample, and the size of the leak without a gap.
- A quoter linear in inventory for the backtester (`run --strategy quote`, with
  `--half-spread-ticks`, `--skew-ticks`, `--beta`, `--max-lots`), post-only, kept at or behind
  the touch, with an inventory limit that counts orders still live.
- `sentinel-sim run --gamma X --no-spoofer` sets the market maker's risk aversion and removes
  the spoofer; defaults unchanged.
- A comparison of quoting strategies on the backtester (`sentinel_analysis.market_making`):
  join the touch, Avellaneda-Stoikov, the Guéant-Lehalle-Fernandez-Tapia approximation and the
  latter with a weighted-mid fair value, chosen on the training days; results in
  `docs/evidence/market-making*.json` and `docs/quoting-strategies.md`.
- Signal research with control of the whole search (`empirical/signals.py`): purged and
  embargoed folds, a registry of every trial, Holm and Benjamini–Hochberg over the predictive
  tests, the deflated Sharpe ratio and the probability of backtest overfitting (CSCV) for the
  selected strategy, a spread cost model with turnover and capacity, and checks on simulated
  data (`--checks`). Results in `docs/evidence/signals.json` and `docs/signal-research.md`.
- A feed publisher with subscribers and divergence-checking replicas that follow the committed
  log in the cluster simulation (`consensus_observers`, `SimConfig::observers`, off by default;
  `consensus_campaign --subscribers F --replicas R --hash-every K`). Each run then also checks
  that every subscriber's book, every replica's state and the publisher's state equal the
  committed state's and that no replica was flagged.
- The agents as network clients (crate `sentinel-netsim`): the runner reaches any exchange
  through one interface (`sentinel_agents::venue::Venue`, `sim::run_on`); `NetVenue` puts one
  gateway and a feed publisher behind it, with every agent and the seed book a logged-on client
  that sends protocol bytes, decodes its reports, rebuilds the book from its own feed and
  decides on a book built from what it received, and a stated one-way latency per agent on a
  simulated clock. With every latency 0 a run equals the in-process run. `netsim_latency`
  measures the market maker's outcomes at three latency settings
  (`docs/evidence/netsim-latency.json`). Described in `docs/network-clients.md`.
- A crate of execution metrics, `sentinel-metrics`, used by the simulator and the backtester:
  markout curves at several horizons split by maker and taker fills, effective and realised
  spread, adverse selection, a quantity-weighted price markout, time-weighted inventory, and a
  P&L attribution (spread capture, adverse selection, inventory revaluation after the horizon,
  fees) that sums to the total exactly, in integer arithmetic, for linear and inverse
  contracts. `sentinel-backtest run` prints the attribution and the markout curve
  (`--horizons-us`, `--attribution-horizon-us`), `sentinel-sim run` prints the market maker's
  attribution, and `python -m sentinel_analysis.backtest` records them. Described in
  `docs/execution-metrics.md`.
- Pre-trade risk checks in the gateway's matching core (`risk` module, `GatewayConfig::risk`, off
  by default): order quantity and notional limits, a price collar around the last trade or
  midpoint, net-position and open-notional limits, and an order rate counted in exchange requests.
  A kill switch (`Kill` and `Resume` requests, a `KillState` report) cancels a client's resting
  orders and refuses its new ones. Protocol version 3 with reject reasons 6 to 13; snapshots use
  magic `SNTLSNP2` (older snapshots are not read; the log is unchanged); the gateway binary takes the limits as options. `risk_bench` measures their
  cost. Described in `docs/risk.md`.
- The `following` configuration (`SimConfig::following`): a noise trader whose resting orders
  move towards the fundamental value (`NoiseTrader::with_following`) and whose crossing orders
  come in runs on one side, and a market maker that quotes around the other agents' micro-price.
  Off in every other configuration, whose runs are unchanged. The C and Python interfaces
  (interface version 3) set its rate, fraction, placement exponent and run exponent.
- The fit by simulated moments now covers that model's eight parameters with 384 simulated runs,
  and gives each simulated data set of the recovery check runs of its own; `--validate` also
  judges six unseen days with the test days' tolerances (`--unseen`, `--unseen-raw`). The new
  fit fails its validation and replaces the results in `docs/evidence/simulated-moments*.json`.
- A check of the second touch model on six days that no model or choice had used
  (`touch_transitions --unseen`), which both of its versions fail. Results in
  `docs/evidence/touch-transitions-unseen.json`, described in `docs/empirical-microstructure.md`.
- Out-of-sample forecasts of the next half hour's realised variance
  (`sentinel_analysis.empirical.volatility_forecast`): intraday HAR regressions with optional
  jumps, semivariances and a daily pattern, a GARCH(1,1), a test whose unit is the day, a
  Diebold-Mariano test and a model confidence set; `--recovery` checks them on simulated data.
  Results in `docs/evidence/volatility-forecast*.json`, described in
  `docs/empirical-microstructure.md`.
- A second model of the best quotes (`sentinel_analysis.empirical.touch_transitions`): changes of
  both quotes as one event, rates that depend on both touch sizes, the spread and the last mid
  move, outcomes drawn from the observed changes, a recovery check (`--recovery`) and the same
  held-out criteria as the first model, which it fails. Results in
  `docs/evidence/touch-transitions*.json`, described in `docs/empirical-microstructure.md`.
- A fit of the agent model by the method of simulated moments
  (`sentinel_analysis.empirical.simulated_moments`): ten statistics of the book, the mid and the
  order flow per 30-minute piece of data or simulated run, a block-bootstrap weighting matrix,
  common random numbers, a Levenberg–Marquardt minimiser, standard errors and the
  over-identification test; `--recovery` checks it on simulated data and `--validate` against
  held-out days. Results in `docs/evidence/simulated-moments*.json`, described in
  `docs/stylised-facts.md`. `agent_calibration.validation_data` returns the data side of the
  eight validation checks.
- `sentinel-backtest depth --series-out` also writes each sample's quantity at the best prices,
  quantity within 20 ticks, spread and distance to the next level on each side.
- Agent parameters through the C and Python interfaces (interface version 2): `sn_sim_run_with`
  and `run_simulation(params=...)` override the noise trader's touch-join probability, order
  lifetime, arrival baseline and crossing probability, the informed trader's arrival baseline
  and the fundamental's variance of a preset, with range checks; the series of aggressor signs
  (`SN_SERIES_AGGRESSOR_SIGNS`, `SimulationResult.aggressor_signs`).
- A touch-join probability for the noise trader's passive orders
  (`NoiseTrader::with_touch_join`, `NoiseSetup::touch_join`, 0 by default and then no draw is
  taken, so existing runs are unchanged), and the side of every incoming order that traded
  (`BookShape::aggressor_signs`).
- A linearizability check of client histories (`sentinel_gateway::linearizability`): a
  sequential model of the exchange written separately from the order book, and a search for an
  order of the clients' requests that respects real time and reproduces every report they
  received. The cluster simulation (`consensus_sim`) records each run's history and checks it,
  can skew each node's clock (`SimConfig::clock_skew`) and can make clients resend requests the
  leader already holds (`SimConfig::resend_all`); `consensus_campaign` gains `--skew`,
  `--resend-all` and `--no-history-check`, and reports the history check's work.
- `sentinel-backtest depth`: a full-depth replay that reports mean depth by distance from the
  best prices, the distance to the next level, the spread, quantity increases and decreases by
  distance with their sizes, and aggressive orders with the order imbalance before each, from
  samples every 0.1 s (`--series-out` writes the mid and imbalance series).
- An estimated configuration of the simulator (`SimConfig::estimated`, preset `estimated` in the
  C and Python interfaces): the noise trader's arrival process, crossing share, order sizes
  (quantile tables, `NoiseSetup::passive_size_table` and `crossing_size_table`,
  `InformedSetup::size_table`), placement exponent, lifetimes and imbalance reaction, and the
  market maker's ψ, σ² and κ, from six days of Deribit data
  (`sentinel_analysis.empirical.agent_calibration`, `docs/evidence/agent-calibration.json`), with
  its validation against six held-out days (`docs/evidence/agent-calibration-validation.json`),
  described in `docs/stylised-facts.md`. The C interface returns a run's next-level counts
  (`SN_SERIES_GAP_COUNTS`, `SimulationResult.gap_counts`).
- A queue-reactive model of the touch (`sentinel_analysis.empirical.queue_reactive`): classifies
  each change of the Deribit best bid and ask as an insertion, cancellation, market order,
  depletion or inside insertion, estimates state-dependent rates with Poisson intervals in units
  of the average event size, simulates the model over the data's segments, and compares data and
  model on the touch-size distribution, spread, order-flow imbalance R², mid variance, response
  and sign autocorrelation with block-bootstrap intervals (`--recovery` checks the estimator on
  simulated data). Results in `docs/evidence/queue-reactive.json` and
  `docs/evidence/queue-reactive-recovery.json`, figure `docs/figures/queue-reactive.svg` by
  `plot_queue_reactive`, described in `docs/empirical-microstructure.md`.
- The engine's C interface returns a run's spread counts (`SN_SERIES_SPREAD_COUNTS`), and
  `sentinel_analysis.engine.SimulationResult` has `spread_counts`.
- Byzantine-fault-tolerant ordering (`engine/crates/bft`, crate `sentinel-bft`): a PBFT-style
  protocol among 3f + 1 replicas of the gateway state with Ed25519 signatures on every message,
  client request and reply (`ed25519-dalek` 2.2, strict verification) and SHA-256 checkpoints of
  the whole state (`sha2` 0.10); view change with prepared certificates and recomputed new views;
  proofs of a replica's fault that any party can check (`verify_proof`), on which a replica
  excludes the one named and passes the proof on; clients that accept a result from f + 1
  matching signed replies. A seeded simulation with faulty replicas (silent, equivocating,
  forging requests or signatures, corrupting state, sending a bad new view, reordering, signing
  conflicting checkpoints) and a lossy network checks agreement, the state against a reference,
  client results and exclusions (`sentinel_bft::sim`); `bft_campaign` runs it for a range of
  seeds and `bft_bench` measures its cost. Described in `docs/bft.md`.
- The replicated sequencer's simulation counts messages and bytes between nodes and records each
  request's time to answer (`SimReport::peer_messages`, `peer_bytes`, `latency_ms`).
- An event-driven backtester (`engine/crates/backtest`, standard library only): replays a day of
  Tardis.dev `incremental_book_L2` and `trades` files at full depth with the Python pipeline's
  rules, merged in receive order; a strategy interface (book, trades, reports of own orders;
  limit, post-only and immediate-or-cancel orders, cancels) with latency; a queue-position fill
  model (join at the back, trades at and through the price, crossing depth, decreases matched
  with trades within a window, three cancel models, cancellation of own orders at a feed gap)
  and maker and taker fees for linear and inverse contracts. `sentinel-backtest` has `replay`,
  `run` and `matching` commands; `sentinel_analysis.data.replay_check` compares the replay with
  the pipeline and `sentinel_analysis.backtest` runs the example strategy over every day.
  Described in `docs/backtester.md`; results in `docs/evidence/backtest-replay.json` and
  `docs/evidence/backtest-join-touch.json`.
- TLA+ specifications of the replicated sequencer (`spec/Sequencer.tla`: elections, log
  consistency, commit by a durable majority in the leader's term, held outputs, crashes, message
  loss and duplication, two sync policies) and of the replicas' divergence check
  (`spec/Divergence.tla`), with safety invariants, two liveness properties under weak fairness,
  and planted protocol bugs; `spec/check.py` runs their checks (names `seq-` and `div-`) with the
  order book's. Described in `docs/formal-verification.md`.
- Tests that a leader does not commit a record of an earlier term by counting the nodes that hold
  it, that a follower commits only records it has matched with the leader, and that a flagged
  replica is rebuilt only from a replica that agreed.
- A replicated sequencer (`consensus`): 3 or 5 gateways, each with its own write-ahead log, kept
  in agreement by a protocol in the style of Raft (terms, elections, a log-consistency check,
  commit by a majority in the leader's term); the leader holds every client output until it is
  committed and rolls back when it loses leadership; followers that ask are redirected to the
  leader; snapshots, compaction and snapshot transfer to a follower that is far behind. A seeded
  simulation of a cluster with crashes, partitions, message loss, duplication and reordering
  (`consensus_sim`) checks agreement, one leader per term, outputs only after commit and the final
  state; `consensus_campaign` runs it for a range of seeds.
- Nodes of the replicated sequencer on loopback TCP (`consensus_net`) and `consensus_bench`, which
  measures failover time and throughput.
- The write-ahead log can remove every record after a given one (`Wal::truncate_after`), remove
  segments a snapshot covers (`Wal::remove_through`), restart at a given number (`Wal::reset`) and
  read a log that starts after record 1 (`wal::scan_any`); `Wal::append_record` appends a record
  as given.
- Gradient-boosted trees and a one-hidden-layer network in the mid-price prediction benchmark
  (`sentinel_analysis.empirical.prediction_ml`, optional extra `ml` with scikit-learn): settings
  chosen on the validation days from fixed grids, Holm's correction over their own twelve
  comparisons, checks on simulated data (option `--recovery`); results in
  `docs/evidence/prediction-nonlinear.json` and `docs/evidence/prediction-nonlinear-recovery.json`,
  drawn in `docs/figures/prediction-skill.svg` (`plot_prediction --nonlinear`). CI installs the
  extra and requires its tests (`SENTINEL_REQUIRE_ML=1`).
- An out-of-sample benchmark of mid-price predictors on the Deribit data
  (`sentinel_analysis.empirical.prediction`): features computed only from quotes received
  before each start time, sets ordered in time (fit, validation, test), the mid, the weighted
  mid, the micro-price with and without its one-tick rule, an order-flow forecast, a ridge
  regression and a penalised logistic regression, block-bootstrap intervals and Holm's
  correction, with checks on simulated data (option `--recovery`); results in
  `docs/evidence/prediction.json` and `docs/evidence/prediction-recovery.json`, a figure
  (`plot_prediction`, `docs/figures/prediction-skill.svg`) and a section of
  `docs/empirical-microstructure.md`.
- Trade impact on the Deribit data (`sentinel_analysis.empirical.impact`): the autocorrelation
  of order signs, the response of the mid by lag and by order size, and a propagator model fitted
  on binned lags and compared out of sample with a model without decay, with checks on simulated
  data (option `--recovery`); results in `docs/evidence/impact.json` and
  `docs/evidence/impact-recovery.json`, a figure (`plot_impact`,
  `docs/figures/impact-response.svg`) and a section of `docs/empirical-microstructure.md`.
- Replication of the gateway state (`sentinel_gateway::replication`, `replica_net`): records
  committed to the write-ahead log are sent in checksummed frames to replicas that apply them in
  order, on the caller's thread, on their own threads or behind a loopback TCP port; replicas
  report state hashes every K records, a monitor flags a replica that disagrees with a strict
  majority and rebuilds it from a healthy replica's state and the log after it, damaged or
  missing frames are asked for again, and a restarted replica rejoins by state transfer or by
  replay. `wal::decode_record`, `snapshot::decode_snapshot_bytes` and `state_bytes_hash` added;
  `Durable::log_applied` returns the records it logged. A measurement tool,
  `replication_bench` (throughput and recovery time).
- A multivariate Hawkes model of aggressive orders (`sentinel_analysis.hawkes.multivariate`):
  sum-of-exponential kernels on fixed time scales, piecewise-constant baselines by day and hour,
  maximum likelihood with the analytic gradient over pieces of the rebuilt book, block-bootstrap
  intervals, time-rescaling residuals and an exact simulator. Its application to the Deribit
  data (`sentinel_analysis.empirical.order_flow_hawkes`): buy and sell orders on three baselines,
  out-of-sample comparison with Poisson and self-excitation-only models, fits by day, an
  exploratory model with limit additions and cancellations at the touch, and checks on
  simulated data (option `--recovery`); results in `docs/evidence/hawkes.json` and
  `docs/evidence/hawkes-recovery.json`, a figure (`plot_hawkes`,
  `docs/figures/hawkes-branching.svg`) and a section of `docs/empirical-microstructure.md`.
- A write-ahead log for the gateway (`sentinel_gateway::wal`, `snapshot`, `storage`; options
  `--wal`, `--fsync`, `--snapshot-every`): every applied request is appended to segmented,
  checksummed log files and synced as the chosen policy says before any output of it is sent;
  snapshots of the gateway's state; recovery from the newest valid snapshot and the log, which
  cuts a torn tail and refuses anything else that does not check out; a storage interface with
  an in-memory implementation that simulates crashes; a client can log on to a restarted server
  (`Client::reconnect_to`); the throughput tool `wal_throughput`. Described in
  `docs/durability.md`; SECURITY.md updated.
- Volatility estimates of the Deribit mid (`sentinel_analysis.empirical.volatility`): realised
  variance at sampling intervals from 1 s to 600 s (signature plot), the two-scales estimator,
  a realised kernel, pre-averaging and the first-order autocovariance of tick returns, each
  checked on simulated prices with a known integrated variance, with block-bootstrap intervals;
  results in `docs/evidence/volatility.json` and the simulation check in
  `docs/evidence/volatility-recovery.json` (option `--recovery`), a figure drawn from them
  (`plot_volatility`, `docs/figures/volatility-signature.svg`) and a section of
  `docs/empirical-microstructure.md`.
- A market-data feed in the gateway (`sentinel_gateway::feed`, option `--feed`): sequenced
  trade and price-level messages, heartbeats, retransmission and snapshots, gap detection and
  book rebuild in the subscriber (`client::FeedSubscriber`), and one bounded queue per
  subscriber; described in `docs/protocol.md`. The order book reports the total quantity at one
  price (`OrderBook::level_quantity`).
- The micro-price of the Deribit touch (`sentinel_analysis.empirical.microprice`), estimated by
  Stoikov's Markov-chain method, and an out-of-sample comparison of the mid, the weighted mid,
  the micro-price and an order-flow forecast of the mid change at 1, 10 and 60 s with
  block-bootstrap intervals; results in `docs/evidence/microprice.json`, a figure drawn from
  them (`plot_microprice`, `docs/figures/microprice.svg`) and a section of
  `docs/empirical-microstructure.md`.
- An order-entry gateway (`engine/crates/gateway`, crate `sentinel-gateway`, binary
  `sentinel-gateway`): a versioned binary protocol over TCP, sessions with sequence numbers,
  heartbeats, replay and resend after a reconnect, a client library, and an end-to-end test of
  concurrent clients against the order book; it binds loopback addresses only. Described in
  `docs/protocol.md`; SECURITY.md updated.
- Microstructure estimates on the rebuilt Deribit data
  (`sentinel_analysis.empirical.microstructure`): order-flow imbalance against mid changes,
  book imbalance against the next mid move, fill intensity against distance, the intraday
  pattern and a test of constant-rate arrivals, with a time-ordered train/test split and
  block-bootstrap intervals; results in `docs/evidence/microstructure.json` and
  `docs/empirical-microstructure.md`.
- A C interface to the order book and the simulation runner (`engine/crates/ffi`, crate
  `sentinel-ffi`, built as a shared library) and a Python module that loads it with `ctypes`
  (`sentinel_analysis.engine`); runs from Python reproduce the fixed-seed fingerprints; described
  in `docs/python-interface.md`. CI builds the library and runs the Python tests against it.
- A market-data pipeline (`sentinel_analysis.data.l2_pipeline`) that replays Deribit level-2
  incremental data into the best bid and ask, groups trades into aggressive-order events, checks
  the replay against the exchange's snapshots, for crossed books and for gaps, and writes Parquet
  files, one manifest per dataset and a quality report per day; an independent pandas check of
  the snapshot comparison (`crosscheck.py`); described in `docs/data-pipeline.md`.
- Kani proof harnesses for the order book's queues and for matching within a price level
  (`engine/crates/core/src/book/proofs.rs`), run in CI by a new job; matching within a level now
  reports filled order ids through a closure, so it can be proved without the id index.
- A TLA+ specification of the order book (`spec/OrderBook.tla`) with invariants and step
  properties, a checker that runs TLC on a bounded model and on eight planted bugs
  (`spec/check.py`), 400 behaviours exported from it (`spec/traces.jsonl`), and a Rust test that
  replays them through the book (`spec_conformance`); described in `docs/formal-verification.md`.
- `alloc_count`, a binary that counts heap allocations and bytes per order book operation on a
  warm book with a counting global allocator; listed with its results in `docs/benchmarks.md`.
- Book shape in the run result (`SimResult::book_shape`), sampled every 0.1 s: depth by distance
  from each best price, the gap to the next price level, the spread, the mid-price and the
  order-flow imbalance at the best quotes. `sentinel_agents::stylised` computes mid changes,
  pooled autocorrelations, excess kurtosis and least squares on the imbalance;
  `sentinel-sim book-shape` prints them pooled over seeds, and `sentinel-sim run` prints a
  summary. `docs/stylised-facts.md` compares the standard configuration with published
  regularities.
- Price-time priority limit order book in Rust (`sentinel-core`).
- Hawkes-driven agents: noise trader, directional trader, spoofer, and a tabular Q-learning
  spoofer (`sentinel-agents`).
- Per-agent trust scorer (markout, cancel ratio, order lifetime, aggressiveness).
- Avellaneda-Stoikov market maker whose risk aversion scales with the agents' mean trust score.
- Multi-seed regime sweep and a 30-cell phase-boundary sweep, run by `sentinel-sim sweep` and
  `sentinel-sim phase-boundary`.
- One simulation runner (`sentinel_agents::sim`) used by every test, and the `sentinel-sim`
  binary with `run`, `sweep` and `phase-boundary` commands.
- Owner ids on orders and trades, and the incoming order's side on trades.
- Fingerprint tests of two fixed-seed runs.
- Property-based tests of order book invariants (`proptest`).
- Python pipeline for Binance BTCUSDT depth and trades, Hawkes MLE calibration and
  goodness-of-fit checks.
- CI running rustfmt, clippy, the Rust tests, the Python tests and a documentation check.
- Clippy lints that deny `unwrap`, `expect` and `panic!` outside tests.
- Execution metrics of the market maker (`sentinel_agents::mm_metrics`): effective spread,
  realised spread and adverse selection of each fill at a 5 s horizon, in ticks × lots, with
  censored fills counted, and time-weighted inventory mean, variance and maximum.
- `OrderBook::best_bid_excluding` and `best_ask_excluding`: the best prices among all agents'
  orders but one.
- An inventory limit for the market maker (50 lots in the standard configuration) and post-only
  quotes.
- A test that the market maker's quotes stay within 50 ticks of the mid-price and the price stays
  within 2,000 ticks of its start in eight fixed runs, with the criteria written before the run.
- A latent fundamental value (`sentinel_agents::fundamental`): an integer random walk on a 0.1 s
  grid with a set variance per second, drawn from its own generator.
- The horizon markout of every agent's fills, the gap between the mid-price and the fundamental
  value, and the realised variance of the mid-price, in the run summary and `sentinel-sim run`.
- `OrderBook::depth_within` and `OrderBook::imbalance`: resting quantity within a number of ticks
  of each best price, optionally without one agent's orders, and the order imbalance from it.
- The market maker's fair value is shifted by ψ times the order imbalance (ψ = 2 ticks in the
  standard configuration), and the noise trader's crossing orders lean with the imbalance.
- Tests that the spoofer raises the market maker's adverse selection, that the harm is larger
  with the layer than without it and than when the market maker ignores depth.
- `SimConfig::adaptive`: the standard market with the adaptive spoofer in place of the spoofer.
- `simulate_exponential_hawkes`, a simulator of the exponential Hawkes process whose cost is
  linear in the number of events, and tests that the calibration recovers known parameters.
- Each processed dataset has its own manifest, `<name>.manifest.json`, with the SHA-256 of the
  raw files it was built from.
- A differential test of the order book (`engine/crates/core/tests/differential.rs`): a
  reference implementation that finds each match by a linear scan runs beside the book on random
  sequences of orders and cancels, and after every action the two must return the same trades or
  the same error and agree on every query, level by level.
- `OrderBook::levels`: the resting orders of one side, level by level from the best price, each
  level in time priority.
- A throughput benchmark of the order book (`LOB throughput/mixed_100k_ops`): a seeded mix of
  100,000 resting orders, cancels of resting orders and orders that trade through several levels,
  replayed on a book of 10,000 orders. The benchmark prints the mix and checks the trade count.
- The latency harness prints the size of the book at the end of its run to standard error.
- `docs/benchmarks.md`: latency and throughput of the order book on one laptop, under Windows and
  Linux (WSL2), with the host, timer resolution, build profile and commands.
- `FairValue`, the source of the market maker's fair value: the last trade between two other
  agents (the default), the last trade between any two agents, the micro-price of the other
  agents' best prices, or an average of the other agents' trade prices.
- The mean distance of the fundamental value from its starting value, in the run summary and
  `sentinel-sim run`.
- The adversary model states the spoofer's objective: to move the market maker's quotes and the
  price; its own profit is outside the threat model.

### Fixed
- The Byzantine-tolerant ordering accepted a state whose table of replies was out of order or held an entry
  twice, so one state had several encodings. No replica could be misled by it, because a state is
  installed only under a digest that 2f + 1 replicas signed. Found by fuzzing.
- A lying replica of the Byzantine-tolerant ordering could fill the memory of the others with messages
  it signed correctly: headers and votes of any view or sequence number, view changes for any view, and
  requests far ahead. Each is limited now. Agreement was not affected.
- The benchmark of single book operations let the number of books in memory depend on how fast a design
  builds one, which made an insert on Windows look 2.5 times slower than before the book's redesign. It
  times one book at a time now; no difference is shown (`docs/benchmarks.md`).
- On a machine so busy that a greeting between two replicas took two seconds, the Byzantine-tolerant
  ordering gave up its connections and began them again without end, and answered nobody. The limit
  is ten seconds now.
- `docs/evidence/market-making.json` listed the chosen settings of the quoting rules with each option
  paired with the wrong value (`selected_options`); no result was affected.
- A replica of the Byzantine-tolerant ordering that was more than four checkpoint windows behind
  never caught up, because it dropped the checkpoints that could have told it so. The others now
  send it the signed checkpoints that prove the present one.
- On Windows, a virus scanner that had one of its files open for a moment could stop a gateway or a
  node ("access is denied"); such a file is now waited for, up to two seconds.
- A leader removed a full log segment even while a follower that was a moment behind still needed
  it, and the follower then had to take over the whole state on its protocol thread, 109 ms in one
  of 20 runs under a flood. The log now waits for a live follower, within a limit.
- A replica of the Byzantine-tolerant ordering kept every trade and price change it had ever
  applied, for a feed that nobody read.
- A client that sent orders without pause made a cluster elect new leaders with no fault, in every
  run on one laptop. A snapshot is now built from a second copy of the state instead of being
  encoded on the protocol thread, the log is written by the thread that syncs it, and a client's
  input keeps its place in the queue until it is committed. A leader under a steady stream of
  requests now takes snapshots and shortens its log, which it did not before.
- The level-2 reconstruction left out negative sizes inside a snapshot without counting them in its
  quality report. The book itself was right.
- A client that never read its reports stopped the leader of a cluster for good, and a gateway for
  up to a second at a time. A thread per client now writes to it, and one that reads too slowly is
  disconnected.
- A node of a cluster kept a socket handle for every connection it had ever accepted; it now
  forgets closed ones and serves at most 64 clients at once.
- Two resting orders at very high prices overflowed the midpoint of the pre-trade risk check at
  the next order, on any gateway: a debug build stopped, and a release build applied the price
  collar around a wrong price.
- Sequence numbers at the end of their range overflowed in the feed client, in log recovery and
  in a replica that installs a state.
- The state decoder accepted states that no gateway writes: resting orders out of priority order,
  counters near their limit, and orders newer than the counters.
- A feed client took a snapshot as complete although a level's index lay beyond its count.
- `Client::recv` with a timeout of zero returned without reading the socket.
- A leader of the replicated sequencer that a partition had cut off refused a client's logon as
  invalid from its outdated state. Such a refusal now waits until a majority confirms the leader.
- The simulator's markouts resolved a fill before an event that happened exactly at the
  fill's horizon, against their stated rule, because the due time was a sum of floating-point
  seconds (5.999999 + 5.0 < 10.999999). Times are now whole microseconds; one seed of the
  500-seed sweep changes its realised spread and adverse selection by 2 ticks × lots, and the
  inventory variance changes in the last digits (relative 3 × 10⁻¹⁴).
- `docs/evidence/touch-transitions-unseen.json` no longer gives intervals for single days; they
  were drawn from two bootstrap resamples and meant nothing. No text quoted them.
- The fundamental value's variance per second now equals σ² at any size. It moved at most one tick
  per 0.1 s, so any σ² above 10 ticks² per second was silently cut to 10, also in the estimated
  configuration (σ² = 204); its validation was run again with the same parameters, seeds, days
  and tolerances and replaces the earlier one. Runs with σ² up to 10, the standard configuration
  among them, are unchanged.
- `agent_calibration --validate` finds its parameter file from any working directory.
- The gateway's client waited for data with a socket read timeout; on Windows a read that
  times out leaves the socket in an undefined state, and reads failed with OS error 997 in 3 of
  20 parallel test runs. The client now polls a non-blocking socket.
- The market maker's fair value was the last trade between any two agents, its own trades
  included. With the adaptive spoofer as its only counterparty, its own fills moved its price, and
  the mid-price was on average 316 to 469 ticks from the fundamental value in four runs. Its fair
  value is now the last trade in which it is neither side; in the same runs the mid-price was 5 to
  11 ticks from the fundamental value.
- The order book accepted any order quantity, so a few very large orders on one side overflowed
  the side's total in `resting_quantity` and `depth_within`: a panic in a debug build, a wrong
  total and imbalance in a release build. Orders above 2^32 − 1 lots (`MAX_ORDER_QUANTITY`) are
  now rejected as an invalid quantity.
- The market maker's inputs mixed units: its variance was per event in ticks² while the time
  left in the session was in seconds, so its inventory term was at least 50 ticks per lot, its
  quotes reached thousands of ticks and it moved the mid-price from 100,000 to about 153,700 ticks
  in 2,000 events. σ² is now in ticks² per second and the horizon in seconds.
- The quantity reported as adverse-selection cost compared each fill with the mid-price at the
  moment of the fill, so it measured spread capture and a wider spread lowered it by
  construction. It is replaced by the effective spread, the realised spread and adverse selection
  at a 5 s horizon.
- With one side of the book empty, the noise trader, informed trader, spoofer and adaptive
  spoofer priced from fixed levels near 100,000 ticks, so a joining order could cross the whole
  opposite side once the price had moved. They now price from the side that is present.
- The market maker's fill side came from comparing the trade price with the best bid; it is now
  the opposite of the incoming order's side.
- The sweep setting for γ was passed to the market maker as κ; regimes now set γ and κ separately.
- Fills of resting orders were not passed to the trust scorer.
- Order ids came from per-agent ranges 10,000 apart and could collide; ids now carry the owner's
  id, and rejected orders are counted.
- The market maker released its cancel-and-replace over two event times, so each new bid was
  cancelled the moment it was placed and its resting bid never filled.
- The market maker could quote at a price of zero or below, which the book rejected, and kept the
  rejected order's id; the spoofer could do the same behind a best bid near zero.
- The adaptive spoofer stamped orders in whole seconds; all agents now use microseconds.
- The adaptive spoofer's test never gave the market maker a price, so it never quoted.
- The informed trader kept drawing arrivals after its signal ran out.
- The Hawkes calibration stayed at a starting point: it optimised the excitation and decay rates
  directly, from starting values up to 6 × 10⁶, where the numerical gradient is zero. It now fits
  the logarithms of the baseline rate and decay rate and the logit of the branching ratio, with
  the analytic gradient.
- `calibrate_hawkes` failed whenever a starting guess was given.
- A fit whose line search stopped at the optimum was reported as not converged; convergence is
  now also accepted when the gradient is below 10⁻³.
- Timestamps sharing a millisecond were separated by up to 1 µs, which a very fast kernel then
  fitted; they are now spread over the millisecond, or kept once.
- The data manifest was one file per directory, replaced on each run, and named the individual
  trades endpoint for aggregate trades.
- The informed trader's signal was a random walk unrelated to the price, and it took the best
  price whatever it was, in long one-sided runs that drove the market maker to its inventory limit.
  It now observes the fundamental value with noise, trades only when the best price is at least
  2 ticks from its observation, and never passes its limit price.
- The trust scorer recorded an order's lifetime at its first partial fill; it now records it when
  the order is complete.
- The market maker counted one lot per fill whatever the fill quantity.
- Clamped the market maker's spread, which grew without bound in thin books.
- Ecology tests updated to the spoofer's config-struct constructor; they did not compile.
- The quantity-conservation property test now asserts conservation instead of discarding the sum.
- The latency harness stopped with a panic after measuring when run from a directory without
  `benches/results/`; it now prints its percentiles to standard output, writes no file, and stops
  with an error if an operation is rejected or does not fill as expected.
- The grid plot marked cells from 30 uncorrected paired t-tests and titled the difference an
  advantage of the trust-aware market maker. It now computes no test, names the plotted quantity
  and its unit, and centres its colour scale on zero.
- The order book benchmarks check that each measured operation rests, cancels or fills as its
  name says.
- Two Python tests wrote their outputs into the local `data/` directory, overwriting the data
  manifest; they now use a temporary directory.

### Changed
- The architecture page shows how the crates depend on each other and an order's way through the
  replicated exchange, and takes the gateway apart by module. Statements that were out of date are
  corrected in the pages on the protocol, replication, benchmarks, the Python interface, the backtester
  and the Byzantine-fault-tolerant ordering.
- The specification of the replicated sequencer (`spec/Sequencer.tla`) elects a leader in one step and
  can limit appends to all records or none (`Cut`). Two checks that had not finished now do, on small
  models: safety with batched syncs for at most one change of leader, and liveness with a crash and a
  lost message. The larger ones that still do not finish are listed in `docs/formal-verification.md`.
- The Byzantine-tolerant ordering is faster over a network, 2.1 times on Windows and 1.7 times on
  Linux: replicas that run as processes have one batch of up to 256 requests on its way at a time
  (`ReplicaConfig::for_processes`), check no signature twice that held (`Verifier::remembering`), check
  what arrives on the threads that read it, and sign replies while the disk writes. A client asks again
  as soon as a connection opens. No message, proof or file changes.
- `sentinel-cluster byzantine` starts its clients once the replicas are connected, so that a first
  primary that lies gets to do so.
- What the exchange keeps is bounded. A client with 100,000 unconfirmed reports can only confirm
  them (`GatewayConfig::max_unconfirmed`, logout reason 9); a logon that asks for forgotten reports
  is told the oldest one kept (reason 10); the used order ids are kept for the largest 1,024 of each
  client, and lower ones are refused (reject reason 14).
- A gateway that runs alone removes the log segments its older snapshot covers.
- Protocol version 4, log magic `SNTLWAL3` and snapshot magic `SNTLSNP3`; earlier frames and files
  are not read.
- The prediction result file no longer holds the coefficients of its two fitted regressions; its
  statistics are unchanged.
- No Python test requests data from Binance any more; the fetch program is tested against answers
  made up in the test.
- The replicated sequencer, its log, snapshots, sessions and client run any deterministic state
  machine (`sentinel_gateway::machine`); the exchange is the default under the old names, and its
  protocol, files and behaviour are unchanged.
- Each connection may have at most 64 pieces of input waiting for the core, and a feed client
  holds at most 10,000 messages and 8 unfinished snapshots. All were unlimited.
- On TCP, the nodes of the replicated sequencer sync their logs and write their snapshots on
  threads of their own (`consensus_bench --sync-thread off` gives the old behaviour).
- Answers to a market-data subscriber's requests are no longer dropped when its queue is full:
  they wait in a queue of their own that is written first; a subscriber that leaves 64 unread is
  disconnected.
- The README leads with what the project is, its results and the models that failed. The full
  description of the checks is in `docs/testing.md` and the full list of limitations in
  `docs/limitations.md`, both moved from the README; the simulation's diagram is in
  `docs/architecture.md`.
- Protocol version 2: the server's logout carries a leader port after its reason, and reason 8
  (not the leader) tells a client which node of a replicated cluster to log on to;
  `ServerMsg::Logout` gains `leader_port`. Version 1 frames are rejected; the market-data feed
  carries the same version number.
- The write-ahead log's format is version 2 (`SNTLWAL2`): each record carries the term in which
  it was created (0 for a single gateway), and a record with client id 0 and no request is a
  no-op; `wal::Record` gains `term` and its `request` is optional. Version 1 logs are not read.
- The documentation check (`scripts/check-docs.sh`) also rejects labels of internal acceptance
  criteria (such as M1 or V2) in comments, test names, keys and prose, and checks its own rules
  against sample lines on every run. Test names, report keys and comments in the analysis
  package no longer carry such labels.
- The order book stores each resting order once, in a slab with a linked queue per price level,
  and maps order ids to slots: a cancel no longer scans the orders at its price, a partial fill
  updates the one copy, and a new price level no longer allocates. Matching results are
  unchanged (the differential test and the fingerprint tests pass unmodified).
- The noise trader places each passive order d ticks behind the best price on its side, d = 0 to
  20 with probability proportional to (d + 1)^−1.6, from a generator of its own drawn after the
  order lifetimes'; it joined the best price before. Passive orders can be given a size range of
  their own (`NoiseSetup::passive_min_qty`, `passive_max_qty`); in the standard configuration it
  is the crossing orders' range.
- The noise trader, which never cancelled, cancels each resting order after a lifetime drawn
  from an exponential distribution (mean 5 s in the standard configuration) from a generator of
  its own, so honest orders also cancel. The run summary keeps the lifetime of every cancelled
  order of each agent but the market maker, and `sentinel-sim run` prints their median and
  maximum.
- README shortened to its essentials in the same section order. The adversary model, the market
  maker's quoting model and execution metrics, and the component table moved unchanged to
  `docs/threat-model.md`, `docs/market-maker.md` and `docs/architecture.md`.
- The spoofer places a large order 2 ticks behind the best price, then cancels it and trades on
  the other side, at most the quantity at the best price; a control setting omits the layer. It
  no longer sends orders that cross the spread by accident.
- The adaptive spoofer's reward is the change in its mark-to-market P&L, and its actions are to
  place layers, trade at the best price, cancel its layers or wait; it runs in the standard
  market rather than alone with the market maker.
- The market maker receives the agents' trust scores weighted by their orders in the last 10 s,
  instead of the unweighted mean over the agents present.
- The calibration command takes the event file with `--data` (required), chooses how ties are
  treated with `--ties spread|distinct`, prints its results and writes them only to a file given
  with `--out`; it no longer picks the latest local file or writes into `data/processed/`.
- The market maker prices around the last trade between two other agents instead of the book
  mid, which contained its own quotes; it uses a fixed σ² (1 tick² per second in the standard
  configuration) and a constant risk horizon H (1 s) in place of the time left in the session.
- The `sweep` and `phase-boundary` outputs have new columns: P&L, effective spread, realised
  spread and adverse selection in ticks × lots, fills, time-weighted inventory variance and
  maximum inventory, and differences written as the trust-modified run minus the baseline.
- `plot_ablation.py` and `plot_phase_boundary.py` read the new columns; the grid plot shows
  adverse selection at 5 s, trust modifier minus baseline.
- The golden fingerprint tests also pin the market maker's effective spread, adverse selection,
  maximum inventory and largest quote distance.
- `cargo test` no longer runs the sweeps or writes files, and no test asserts a statistical
  result. The simulation tests check mechanics and counts.
- The conservation property test compares with the book's own resting quantities, read
  through the new `OrderBook::order` and `OrderBook::resting_quantity` queries.
- The adaptive spoofer's reward is credited at its next arrival and includes fills of its resting
  orders. The trust scorer counts only cancels that succeed.
- `plot_ablation.py` takes its input and output paths as arguments.
- README restructured around the problem, approach, architecture, results, engineering, quick
  start, roadmap and limitations, and checked against the code.
- CONTRIBUTING states the build steps and the commit message standard.
- SECURITY states which versions are supported and what each program opens, writes and leaves
  unprotected.

### Removed
- The market maker's exponentially weighted variance estimate and its clamps. Estimated from
  prices the market maker's own quotes had set, it grew with each fill against one-sided flow and
  widened the quotes further.
- The committed sweep outputs `sweep_results.csv` and `phase_boundary_results.csv`, produced by the
  earlier simulation loop, which the corrected loop does not reproduce.
- The Welch's t computations and the significance assertion of the sweep test, and the adaptive
  spoofer's held-out evaluation, which reused one order id.
- Result figures previously in the README: an ablation at 500 seeds per regime and a 30-cell
  phase-boundary map, both measured with a quantity that reflects spread capture rather than
  adverse selection, and latency figures recorded at the 100 ns resolution of the Windows timer.
- Working notes, root scratch files, the superseded N = 30 ablation CSV and two empty
  placeholder crates.
- The placeholder `sentinel-agents` binary, which only printed a greeting.
- The inbound ring buffer of the order book (`rtrb`) and its message type. The book held both
  ends, so it added no concurrency; the book is single-threaded.
- A queue benchmark that compared `crossbeam` and standard library channels and never used the
  book's queue.
- The Prometheus exporter (`metrics` feature) and the docker-compose Prometheus and Grafana
  stack. No program started the exporter; once started it listened on all network interfaces, and
  the compose file kept the default Grafana password.
- The line-ending rule for committed sweep outputs, which no longer exist.
- A hand-written order-book timing example superseded by the Criterion benchmark of the same name.
- The Pareto and phase-boundary figures, which plotted the withdrawn metric; plots are now
  local outputs.
