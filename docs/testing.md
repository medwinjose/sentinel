# Tests and checks

What each part of SENTINEL is checked with and what each check found. "Planted bugs" are faults
put into the code or a specification on purpose, one at a time, to see whether a test fails.

- **Tests.** 625 Rust tests (one of them for Windows only, and two longer checks run by name) and
  558 Python tests pass. The Rust tests are unit, property-based and differential tests of the
  order book, unit tests of the agents with hand-computed quotes and fills, simulation tests of
  mechanics and counts, the tests of the exchange described below, and three fixed-seed fingerprint
  tests. No test asserts that the defence helps. Each regression test was checked by putting the old
  behaviour back and seeing it fail. Runs started from Python give the same fixed-seed fingerprints
  as the Rust tests.
- **One set of bugs against every check.** 214 bugs, most of them drawn by a script, were run against ten
  checks of the exchange with the same time each: 180 were caught, seven change nothing, and of 27
  gaps 26 now have a test ([planted-bugs.md](planted-bugs.md)).
- **Depth trust.** With every weight set to 1 the market maker must behave exactly as when it
  reads the book itself, in five runs; the anonymous weights must stay the same bit for bit when
  the orders are given other owners. Of 23 bugs planted in the scores, the feed and the split
  layer, 20 were caught and three needed a further test each
  ([details](depth-trust.md)). The detector's areas and rates are compared with counting pairs and
  orders one by one, ties included; of 29 bugs planted in it, 27 were caught at once and two after
  a further test each. The analysis of the [planned experiment](preregistration.md) is tested on
  made-up runs with known differences, and its power against simulated tests; of 25 bugs planted
  in it, 21 were caught at once and four after further tests. Its [result](confirmatory.md) was
  recomputed with separately written code, and repeated with the Linux build, byte for byte.
- **Informative depth.** The [comparisons](informative-depth.md) in the market with informative depth
  were recomputed with separately written code, and the Linux build gives the same runs byte for
  byte. The rate, sizes, distances, lifetimes and sides of the added resting orders
  are checked against their laws, and that the other orders stay as they are without them; the
  measure of how well depth foretells the price against hand-made books and counting pairs. All
  19 bugs planted in the engine and 15 in the analysis are caught.
- **Adapting spoofer and other settings.** The [comparisons](robustness.md) were recomputed with
  separately written code. The Linux build gives the same rows for every learner and six groups of
  the scripted runs on 60 of the seeds, and training gives the same tables on Windows and Linux and
  with 1 and 7 threads. All 25 bugs planted in the engine are caught, five of them only after a
  further test; of 27 planted in the analysis 26 are caught, four after further tests, and one
  changes nothing.
- **Matching engine.** A differential test runs the order book beside a reference implementation
  that finds every match by a linear scan, on 1,000 random sequences of up to 200 orders and
  cancels and on a seeded run of 20,000 actions. After each action both must return the same
  trades or error and agree on the whole resting book. Each of 16 bugs planted in the book made
  it fail.
- **Formal specification.** The order book is specified in TLA+ (`spec/OrderBook.tla`) and
  model-checked with TLC on a bounded model: no crossed book, conservation of quantity,
  price-time priority, fills at the resting price attributed to both owners, exact cancels.
  Each of 8 bugs planted in the specification is caught by its property, and 400 behaviours
  generated from it replay through the Rust book with the same results. The replicated
  sequencer and the replicas' divergence check are specified too (`spec/Sequencer.tla`,
  `spec/Divergence.tla`): TLC checks every state of small models for one leader per term,
  agreement on committed records, committed records durable on a majority and outputs only after
  commit, and each of 16 planted protocol bugs is reported by TLC and fails a Rust test. The
  checks are complete on small models when every record is synced; with batched syncs safety is
  complete for at most one change of leader, and liveness did not finish. The ordering that tolerates
  lying replicas is specified as well (`spec/Byzantine.tla`), with one liar that may send whatever it can
  sign: agreement holds in every state of eleven small models, and two larger ones did not finish. Each of 17
  bugs planted in it is reported by TLC and fails a Rust test; five of them passed every Rust test
  before, and got one each ([details](formal-verification.md)).
- **Bounded proofs.** The Kani model checker proves, for all inputs within stated bounds, that a
  price level's queue stays a well-formed list in arrival order, that freed slots are reused, and
  that matching within a level fills in time priority, conserves quantity and attributes every
  trade to both owners. Each of 4 bugs planted in the code is caught. Level selection and the id
  index, standard library maps, are covered by the tests above instead.
- **Gateway.** Four clients send 400 seeded random orders, cancels and replaces each,
  concurrently, over 127.0.0.1; every report each receives must equal what the order book,
  fed the requests in the order the server applied them, produces. Every message type
  round-trips through the encoder and decoder on 2,000 random cases, and each of 12 bugs planted
  in the codec, the session rules, the replay and the fill reports made a test fail
  ([details](protocol.md)).
- **Market-data feed.** In a seeded test of 20 runs, eight subscribers each read the feed
  through a channel that drops, duplicates and delays messages; of 75,192 messages published,
  the subscribers together detected and closed 6,632 gaps, and after recovery every subscriber's
  book matched the engine's level by level. Over TCP, subscribers whose queue overflows recover the
  same way, and one that never reads holds up neither the order clients nor the other
  subscribers. Each of 14 bugs planted in the sequence checks, the snapshot assembly, the
  retransmission, the level updates and the server's heartbeats made a test fail.
- **Write-ahead log.** A 300-record log cut at each of its 17,084 byte offsets recovers exactly
  the records before the cut, and every one of 8,508 single-bit flips in a log is reported as an
  error naming the file. In 60 seeded crash images per sync policy, the recovered state equals
  that of a gateway fed the recovered requests; under the policy that syncs every batch, no
  acknowledged request was lost. Each of 9 bugs planted in the checks, the sync, the snapshots
  and the order of logging and sending made a test fail ([details](durability.md)).
- **Bounded state.** Confirmed reports are gone from memory, state and snapshots and later ones are
  replayed; a client that never confirms is stopped at the limit without losing anything and goes on
  after confirming; an order id is never accepted twice, inside the window of ids kept or below it.
  From a copy of the files after every change that snapshots and the removal of old segments make,
  with the newest snapshot intact or damaged, no acknowledged request is lost. The separate exchange
  model agrees on 16,000 random requests with confirmations and old ids, and 600 fault runs of the
  replicated sequencer with confirming clients pass every check. Of 46 bugs planted in these rules
  45 made a test fail, three only after further tests; the other changes nothing, because a second
  check refuses the same states ([details](durability.md#a-long-run)).
- **Pre-trade risk checks.** Each of the seven checks accepts at its limit and refuses one unit
  beyond it. A reference written apart from the exchange decided every request of 20 seeds × 5,000
  random requests (all seven refusals at least 50 times) from the reports alone, and positions,
  resting quantities and kill marks agreed after every request. With the limits on, 180 crash
  images (20 seeds × 3 sync policies × 3) recovered the state of the requests the log held. Over
  TCP, with eight clients trading and the operator killing four of them, no killed client's order
  was acknowledged after its kill, none rested at the end and no fill followed a cancel (40 runs,
  20 processes in parallel). Each of 22 bugs planted in the checks, the position bookkeeping, the
  kill switch and the state encoding made a test fail ([details](risk.md)).
- **Replication.** In 20 seeded runs each with 1, 3 and 5 replicas, every checkpoint's state hash
  equals that of a single gateway fed the same requests. A replica that applies one request
  wrongly is flagged at the first checkpoint after it and rebuilt, in 20 runs; damaged frames
  (all 17,960 single-bit flips of one frame, and 1 % or 10 % of frames at random) are never
  applied; a crashed replica rejoins by state transfer or by replay. Each of 12 bugs planted in
  the checks and the rebuild made a test fail ([details](replication.md)).
- **The whole exchange.** One command runs every part as a process, kills two of three nodes in
  turn, gives a replica a wrong record and makes twelve checks; 20 of 20 runs passed on Windows and
  10 of 10 on Linux, and CI runs it. Of 18 faults planted in the parts 15 made it fail; the other
  three were repaired by the system ([details](cluster.md)). Following a node's committed log is
  also tested by itself: from any record, across a killed node, and refused after compaction.
- **Experiment scheduler.** The job table is checked by hand-worked cases and by random requests in
  any order, after each of which its own invariants, an auditor written apart from it, and the
  encoding of every message and of the state must hold. 600 seeded runs of the whole cluster with
  faults, half of them with a worker that returns wrong results, broke no rule, and tests kill
  real workers, leaders and drivers. Of 38 bugs planted in it, 35 were caught and three
  needed a further test each
  ([details](scheduler.md)).
- **Leader failover.** In 200 seeded simulated runs with 3 nodes and 100 with 5 (2,000 requests
  each; leader crashes at four phases of a commit, follower crashes, partitions, 10 % of messages
  lost, 5 % duplicated, reordering), no two nodes committed different records, no term had two
  leaders, no output left a node before its commit, every acknowledged request was applied once,
  and every node ended in the state of one gateway applying the committed log; the same with the
  log synced every 16 records. Each of 6 bugs planted in the election and the commit rule made
  tests and campaign runs fail. On loopback TCP on one laptop, a new leader committed a median of
  203 ms (3 nodes) and 200 ms (5 nodes) after the leader was stopped, in 50 runs each
  ([details](consensus.md)). In 600 further simulated runs with skewed node clocks and
  clients that resend requests the leader already holds, every client history was linearizable
  against a sequential model of the exchange written separately from the matching engine; two
  matching bugs planted in the engine were caught only by that check
  ([details](consensus.md#how-it-is-checked)). In 600 runs with a feed publisher, 3 subscribers
  and 3 divergence-checking replicas following the committed log, every subscriber's book and
  every replica's state ended equal to the committed state's after lost, duplicated and
  reordered feed messages, and the cluster's output was byte-identical to the runs without them
  ([details](consensus.md#the-feed-and-replicas-on-the-committed-log)). In 1,200 runs with the
  log's writes and syncs and the snapshot files done by a slow simulated disk outside the
  protocol (2 % of its jobs take 200 to 600 ms, and a crash loses what is under way), every check
  above passed. Each of 14 bugs planted in the hand-over (acknowledging early, crediting replaced
  or later records, compacting before the snapshot is written, and others) made a unit test fail;
  the campaign alone showed two of the eight tried on it. In 600 further runs each of 9,761
  snapshots, built from a second copy of the state, equalled the state of a gateway that applied
  the same records; crash images at every step of removing old log files, of starting a new one
  and of a batch cut in half recover without losing a durable record; and 23 of 24 bugs planted
  in this part made a test fail (the last changes nothing). In 33 runs with clients that send
  without pause no node lost its leader
  ([details](consensus.md#measurements)).
- **Metrics and traces.** A seeded session of 600 requests over TCP is counted at the clients,
  and every counter of the endpoint must equal those counts; the text format is parsed strictly,
  and the stages' times must add up to the total. On a three-node cluster each traced record
  passes its stages in a causal order on every node, is durable on two nodes before it commits,
  and its times agree with the histograms. The endpoint refuses other addresses, methods, paths,
  oversized and silent requests. Of 21 bugs planted in the metrics, the traces, the endpoint,
  the client and the feed's queues, 20 made a test fail; the last removes a check that a second one repeats
  ([details](observability.md)).
- **Byzantine faults.** In 180 seeded simulated runs with 4 replicas and 90 with 7 (600 signed
  requests each, lost, duplicated and reordered messages, one replica cut off for a while), up to
  f replicas were silent, equivocated, forged client requests or signatures, corrupted their
  state, sent a bad new view, reordered requests or signed conflicting checkpoints. In every run
  no two correct replicas executed different batches, every correct replica's state equalled a
  reference applying the agreed batches, every client result was correct and every request was
  answered; every replica whose fault left evidence was excluded by every correct replica on a
  proof that checks, and no correct replica was excluded. Each of 11 bugs planted in the protocol
  made a test fail. With replicas that keep their memory on disk, a correct replica, or all of them,
  was stopped at every single write in 19,395 further runs: no replica contradicted an earlier life
  and every request was answered. Over loopback TCP, tests cover restarts, a liar excluded while a
  correct replica is away, and connections that prove another key, replay an answer or claim a role
  they do not have; a scenario runs four replicas as processes of which one lies. Of 39 bugs planted
  in the network version tests caught 37, 9 of them after tests were added; two change nothing that
  can be seen. Of 27 in the version that remembers checked signatures tests caught 22, 5 of them after
  tests were added; the others change no message of a correct replica ([details](bft.md)).
- **Backtester.** Its replay of the 12 days of Deribit data gives the same best bid and ask,
  segments and aggressive-order events as the Python pipeline, row by row, and so does every one
  of 24 generated days. Each fill rule has a test with fills computed by hand; on 1,000 random
  cases each, fills respect order quantities and are ordered by the cancel model; each of 23
  bugs planted in the replay and the fill rules made a test fail. Its output is byte-identical
  on Windows and Linux ([details](backtester.md)).
- **Quoting strategies.** The backtester's quoter is checked against hand-computed prices
  (rounding, skew on both sides, the clamp at the touch, the weighted-mid fair value, the
  inventory limit with a cancel in flight); the two quote formulas against hand values and the
  paper's bid and ask forms. Each of 11 bugs planted in the quoter and 8 in the formulas,
  selection and paired test made a test fail
  ([details](quoting-strategies.md)).
- **Execution schedules.** The front-loaded schedule equals its closed form and has the lowest
  cost plus risk among 1,200 random changes; child orders are checked against fills computed by
  hand and on 1,000 generated markets with two orders each, at four latencies (nothing is
  overfilled, the parts of the cost sum to the cost computed from the fills alone); on a book of
  constant depth, 1,000 simulated orders per schedule cost exactly what the linear-impact model
  says and their variance agrees with it. Each of 22 bugs planted in the Rust code and 22 in
  the Python code made a test fail, 4 and 5 of them only after tests were added
  ([details](execution-schedules.md)).
- **Signal research.** On simulated data, purging and the embargo remove the skill of a
  forecaster that copies overlapping labels; under the null, Holm and Benjamini–Hochberg made
  a false discovery in 5.0 % of 200 runs; the deflated Sharpe ratio reproduces the paper's
  example; the probability of backtest overfitting is 0.49 for pure noise and 0.003 with one
  true edge. Each of 15 bugs planted in the folds, corrections, deflated Sharpe ratio,
  overfitting probability and cost model made a test fail ([details](signal-research.md)).
- **Price discovery.** On simulated prices with known answers, 40 runs per case, the lag estimate
  and its rule named the right leading venue, or none, in every run; component shares were within
  0.004 of the truth on average. Simulated feeds with the venues' own quote intervals showed that
  shares computed from quotes depend on those intervals, so they are not reported. Results are the
  same file for three and four workers. Each of 75 planted bugs made a test fail, 10 of them only
  after tests were added ([details](price-discovery.md)).
- **FI-2010 benchmark.** The recovery of each sample's day and stock is checked on synthetic
  fold files built like the dataset's, and the ordered split of the last day against an
  exhaustive search; the splits, metrics, permutation control, ridge regression and the
  label-direction check against hand values. The sequence network is checked to resume from a
  checkpoint to the same result as an uninterrupted run, and on the real data a run stopped
  twice and resumed in new processes gave the same test predictions. Each of 26 bugs planted in
  the layout, splits, metrics, selection, ridge regression and label check, and 11 in the
  network's training, windows and resume, made a test fail. The targets that start after every
  input are checked against hand values, prices shifted by one column are refused, and on
  synthetic files whose derivative feature shows the next move a target from the input's own
  sample leaks while the gapped one does not; each of 30 bugs planted there made a test fail
  ([details](fi2010-benchmark.md)).
- **Real orders.** The faster form of the depth score used on them equals the published one within
  1e-9 on random streams, a small day is counted by hand, and the book rebuilt by separate code from
  the raw records gives the same best prices, depth and imbalance in 21,600 looks at six days; three
  hours of each of two days give the same bytes on Windows and Linux. Each of 52 bugs was planted in
  the replay (49 caught, 8 of them only after tests were added; 3 change nothing visible) and each of
  44 in the statistics (all caught, 33 after tests were added) ([details](order-level.md)).
- **A market maker that learns from trades.** On random and extreme sequences of prices and fills its
  judged losses never exceed what its width allows, and a planted fault in the width breaks that;
  with every part off the simulator's fixed-seed fingerprints are unchanged. Of 58 bugs planted in
  the engine 46 were caught at once and 12 after further tests; of 52 in the analysis 40 and 12; of 14
  in the backtester's quoter 13 and one. The main comparisons were recomputed with separately written
  code, and the Linux build gives the same rows on 100 seeds of every cell, byte for byte
  ([details](learning-from-trades.md)).
- **Daily variance.** The models are checked on simulated series with a known model before the data
  are read; of 25 bugs planted 21 were caught at once and two after further tests, and two change
  nothing ([details](empirical-microstructure.md#forecasting-the-next-days-variance)).
- **The page of findings.** Every row of [quant.md](quant.md) that holds a result is compared with
  the result files.
- **Hostile input.** Eight coverage-guided fuzz targets drive the message decoders, the gateway's
  sessions, the feed client, log recovery, the state decoder, the replication and consensus frames,
  the Byzantine-fault-tolerant replica with its files and the metrics endpoint, and check properties besides not crashing. On the code as it was
  they found four overflows and two decoders that accepted states in a form that nothing writes, each fixed and
  given an ordinary test; afterwards each ran for an hour without a failure. Tests over loopback TCP check that a client that floods
  or never reads its reports holds up nobody else. Each of 22 bugs planted for the targets was
  found, 6 of them only after the target was improved, and each of 43 in the parsers' limits, the
  queues and the network runners made a test fail ([details](fuzzing.md)).
- **Agents as network clients.** With every latency 0, the whole result of a run equals the
  in-process run's on 82 runs (20 seeds of each of four configurations, and the two
  fingerprint runs), with every request sent as protocol bytes, no report or feed message out
  of sequence, no session closed, and every client's rebuilt levels equal to the exchange's;
  in 42 of them every agent's view answers every query the agents make as the exchange's book
  does after every delivery. Unit tests check delivery times and what each client learns under
  a latency. Each of 15 bugs planted in the venue, views, sessions, latency queue and runner
  made a test fail ([details](network-clients.md)).
- **Exchange delay and latency study.** Unit tests check that held outputs wait for their delay
  and requests do not, that no output overtakes an earlier one, that draws follow their table and
  seed, that a series delays one stretch of time, and that the market maker's markout split by
  counterparty adds up to the whole exactly on 20 seeds. Without a delay every networked run is
  unchanged. Each of 18 bugs planted in the delays, the split and the measuring program, and 20 in
  the analysis, made a test fail, except one in the call that puts the clients' requests in order,
  which was checked on the measured data ([details](exchange-latency.md)).
- **Execution metrics.** Every markout and attribution quantity has a test with values computed
  by hand, for linear and inverse contracts. On 2,000 random sequences of fills and mids the
  four parts of the P&L (spread capture, adverse selection, revaluation, fees) equal the total
  exactly in integer arithmetic. The total equals the simulated market maker's own P&L exactly
  on 20 seeds and the backtester account's equity exactly on 1,000 generated streams without
  fees, and within 10⁻⁹ of the gross notional with fees and inverse contracts. Each of 17 bugs
  planted in the library and its two users made a test fail ([details](execution-metrics.md)).
- **Determinism.** The 500-seed regime sweep gives byte-identical output on Windows 11 and on
  Linux (WSL2) on the same machine, and with 1, 7 or 12 threads.
- **Benchmarks.** On one laptop under Linux (WSL2), the median single insert, cross or cancel took
  56 to 72 ns and the 99th percentile 94 to 243 ns; a seeded mix of 100,000 orders and cancels ran
  at 16.2 to 16.5 million operations per second. Inserting and cancelling resting orders made no
  heap allocation in a counted run ([details](benchmarks.md)).
- **CI.** On each push and pull request: `rustfmt`, `clippy` with warnings as errors (denying
  `unwrap`, `expect` and `panic!` outside tests), the Rust and Python tests, one pass of each
  benchmark, a build of the fuzz targets, and `scripts/check-docs.sh`, which rejects unsupported performance or result wording
  and internal labels.
