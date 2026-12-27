# Limitations

What SENTINEL does not do, what its measurements do not show, and where a model failed its own
criteria. The [README](../README.md#limitations) has the short version.

- The spoofer harms the market maker but does not profit. A learning spoofer rewarded for its profit
  seems to earn at the mid, which its own resting orders hold up; valued at the fundamental value the
  same positions lose ([robustness.md](robustness.md)). In four standard runs (seeds 42, 100,
  101 and 102) it raised the market maker's adverse selection at 5 s by 568.5 ticks × lots in
  total, against 351.0 without its layer and 355.5 when the market maker ignores the imbalance;
  in 20 further runs, by 5,046.5 (higher in 19 of the 20), against 1,804.5 and 763.0. Its own
  horizon markout was −0.44 ticks per lot.
- The reactions to the imbalance (θ = 0.5, ψ = 2 ticks) and the regime parameters (γ = 0.1;
  κ = 1.0, 1.0 and 0.05) are stated assumptions, not estimates.
- In the standard market the trust weights for displayed depth lose to ignoring depth in every
  setting tested, by 46.5 ticks × lots of adverse selection per run, and by 156.2 when the layer is
  split into 25 orders ([confirmatory.md](confirmatory.md)). They beat it in a market whose honest
  depth is as informative as in the exchange data ([informative-depth.md](informative-depth.md)).
- **An attacker that knows the weights beats them.** Against the best scripted attack made for each,
  they are no better than reading depth in full in either market; against the strongest attack found,
  a learner, they are worse, by 183.7 and 717.9 ticks × lots per run of 300 s. That attacker loses
  money, knows the market and has rehearsed in it; stronger attacks than those found may exist
  ([robustness.md](robustness.md)).
- **A market maker that learns from its trades does not beat one that always quotes 6 ticks wider**
  ([learning-from-trades.md](learning-from-trades.md)): it is worse in 10 of 16 comparisons and
  better in one. Its outcome, the result at the true value, was chosen after trials on other seeds had
  shown that its adverse selection does not fall everywhere. What is proved about it concerns losses
  judged 5 s after each trade, not the final result, and needs a price that moves by a bounded amount.
  In a replay of recorded prices it loses less than the Avellaneda–Stoikov quotes only by trading a
  fiftieth as much ([quoting-strategies.md](quoting-strategies.md)).
- The weights discount 15.6 % of honest displayed quantity even without a spoofer; a
  split layer keeps a mean weight of 0.59 on pilot seeds; and in the market whose honest orders
  live 0.59 s on average, as in the exchange data, layers are trusted more than honest orders
  ([depth-trust.md](depth-trust.md)).
- On the orders of a real exchange (one instrument, 30 days) the weights as tuned in the simulator
  remove 76 % of the depth near the best price, and the rest says less about the next price change
  on every day. The data hold no partial fills, have holes that were left out, and say nothing of
  what any order was meant for. What the weights would do to a market maker's result there is not
  known ([order-level.md](order-level.md)).
- As a detector the anonymous score misses most orders of a layer split into 25 (13.9 % flagged)
  and of a spoofer that acts a quarter as often (20.9 %); layers as small as honest orders are
  flagged together with 43.5 % of the honest ones. At first sight 60 % of honest orders have a
  weight below one half.
- With only the adaptive spoofer as counterparty, the spoofer's trades run one way and the market
  maker reaches its inventory limit in each of four runs, then quotes one side only. The mid-price
  was on average 5.2 to 10.6 ticks from V in those runs, and in 6 of 20 further runs it was more
  than 10 ticks further from V than V was from its start; with the noise and informed traders
  present, 1.6 to 2.0 ticks. A higher risk aversion (γ = 0.5, 1 or 2) did not keep the market
  maker off its limit in any of 24 runs and moved the mid-price further from V.
- The fundamental value V is a driftless random walk without jumps, and only the informed trader
  sees it.
- The book is thin. The noise trader's passive orders rest up to 20 ticks behind the best price,
  and each is cancelled after a lifetime with a mean of 5 s, a value chosen so that its cancelled
  orders' lifetimes overlap the spoofer's layers, not an estimate. Without the spoofer the mean
  depth is largest at the best price, not a few ticks behind it as in the empirical studies; the
  next price level is 3.1 to 3.3 ticks from the best on average. The mid-price's realised
  variance was 6.2 to 11.3 ticks² per second, against 1 for V, with changes of up to 21.5 ticks
  between samples 0.1 s apart, and order-flow imbalance explains 12 to 15 % of the variance of
  1 s mid changes. Details and sources: [docs/stylised-facts.md](stylised-facts.md).
- On the backtester, every quoting rule tried (joining the touch, Avellaneda–Stoikov,
  Guéant–Lehalle–Fernandez-Tapia, and the latter with a weighted-mid fair value) loses on every
  one of the twelve Deribit days at 10 ms latency and no fee; the inventory-aware rules lose less
  mainly by trading less, and their best risk aversion is the largest of the grid tried. The fill
  model assumes our orders do not change other participants' behaviour
  ([quoting-strategies.md](quoting-strategies.md)).
- Execution schedules are compared in a replay whose prices do not react to the order, so
  crossing looks cheaper than it is: a rough model of the missing impact outweighs the gain that
  crossing shows over posting. The test days have judged earlier analyses, the schedules' mean
  costs do not differ measurably there, and one hour of 2026-10-01 with few orders in the book raises every mean
  ([execution-schedules.md](execution-schedules.md)).
- On the FI-2010 dataset as published, an up or down label at k = 1 has the sign of the mid
  change from the previous sample into the current one in 97.5–98.3 % of cases and of the change
  to the next sample in 58–59 %; at k = 10 the label agrees with its definition moved back by
  ten samples in 90 % of cases and read forward in 58 %. The benchmark's scores (macro F1 up to
  0.77) therefore measure how well a model reads these labels, not forecasting. The paper's ridge
  regression is not reproduced under the mean of per-class F1 (one horizon of five within 0.03),
  only under F1 of the averaged precision and recall, a metric identified after the results.
  Day 10's stock blocks are inferred, and each fold's normalisation includes its validation day.
  The time-derivative features contain the move into the next sample. On targets that start after
  it, a second look at the same days, the models rank direction (AUC 0.62–0.70) but classify
  weakly (macro F1 at most 0.47, below the carried last move at k = 1), and the moves average
  0.6–0.8 ticks against a median spread of 3 ([fi2010-benchmark.md](fi2010-benchmark.md)).
- Whether the next day's variance can be forecast is open: a hole of 16 days in the source leaves 29
  forecasts, too few to tell the models apart
  ([empirical-microstructure.md](empirical-microstructure.md#forecasting-the-next-days-variance)).
- The comparison of Binance, Bybit and OKX is a second look at the same twelve days, after a first run
  with a faulty estimator was discarded. The exchanges' clocks may differ by an unknown amount, only
  leads above 5 ms count, and quotes and trades disagree on whether Binance leads Bybit
  ([price-discovery.md](price-discovery.md#limits)).
- On Deribit BTC-PERPETUAL data, the fill-intensity model λ(δ) = A·e^(−κδ) behind the market
  maker's quotes is rejected (most market orders stop at the touch, the rest have a heavy tail),
  and the mid's variance rate is about 131 ticks² per second (realised kernel, 95 % interval 115
  to 150; 49 to 249 by UTC hour) against the market maker's σ² = 1. Its high-frequency returns are
  positively autocorrelated, so the usual model of an efficient price plus independent noise does
  not describe it ([details](empirical-microstructure.md)).
- The `sentinel-sim` sweep commands write per-seed outputs only and test nothing.
- The engine's arrival parameters are set by hand. On the 12 days of Deribit data, a two-type
  Hawkes model of aggressive orders with a rate per day and hour finds that about 85 % of orders
  follow from earlier orders, almost all of the same side (branching ratio 0.853, 95 % interval
  0.831 to 0.861 on the training days, 0.852 on the test days), on time scales from 10 ms to
  100 s. The ratio depends on how the baseline is modelled (0.888 and 0.895 with coarser ones),
  the per-hour baseline underestimates it in simulation, and its one-day intervals covered the
  truth in only 60 of 100 simulations
  ([details](empirical-microstructure.md#clustering-of-aggressive-orders-a-multivariate-hawkes-model)).
  The univariate calibration recovers known parameters from simulated data, but its fit to 5,000
  Binance trades over 24 minutes was rejected by its goodness-of-fit tests. Exchange data is not
  included in the repository.
- A queue-reactive model of the touch (rates of insertions, cancellations and market orders that
  depend on the sizes of the two best queues), fitted to six days of Deribit data, fails on the
  six held-out days: it gives about a third of the mid's variance (23 against 65 ticks² per
  second at 1 s) and of its response to an aggressive order, and a quarter of the variance that
  order-flow imbalance explains. A second model with joint moves of both quotes and a memory of
  the last move describes the training days but also fails on the held-out days (two of five
  criteria), which have less than half the variance of the training days. On six further days
  that no model had used it meets one of five, and three of five when re-estimated on the three
  days before
  ([details](empirical-microstructure.md#a-queue-reactive-model-of-the-touch)).
- A configuration of the agent model with its arrival rates, order sizes, placement, lifetimes
  and imbalance reactions estimated from six days of Deribit data matches the data's total depth
  and the mid's variance within its tolerance but fails two of eight checks on the six held-out
  days (the distance to the next price level and the response to order-flow imbalance), and the
  spread is wider than one tick in 74 % of samples (2.4 % in the data)
  ([details](stylised-facts.md#a-configuration-with-parameters-estimated-from-data)).
  With a noise trader whose orders follow the price and eight parameters fitted jointly by
  simulated moments, seven of eight checks pass on those days and on six further days that the
  model had not used, not all eight as required, and the model is rejected (J = 178 on 2 degrees
  of freedom). Its mid has 2.2 to 2.6 times the variance of the training days. No configuration of
  the simulator is calibrated
  ([details](stylised-facts.md#the-agent-model-fitted-by-simulated-moments)).
- The level-2 replay disagrees with every one of the 147 mid-day snapshots in the 12 days of
  Deribit data: each follows a receive gap of at least 0.39 s in which nothing was received, so the
  book is trusted only between snapshots, and no sequence numbers exist to detect a lost
  message otherwise ([docs/data-pipeline.md](data-pipeline.md)). The Python pipeline stores
  only the best bid and ask; the backtester replays the full depth.
- The backtester estimates where an order would stand in a queue from level-2 data, which has
  no order ids, by one of three stated cancel models; its orders do not move the replayed market,
  and its inventory limit can be passed by orders already in flight
  ([details](backtester.md#what-a-replay-cannot-show)).
- The agents as network clients run in one process on one simulated clock, over a channel that
  neither loses nor reorders messages; the agents were written for an exchange that answers at
  once and do not allow for orders in flight, and the trust score reaches the market maker at
  once whatever its latency ([details](network-clients.md)).
- What the replicated exchange's delay costs a market maker is estimated in the simulation, which is
  not calibrated, from two minutes of measured delays with few disk stalls; on the replayed data
  only the latency of the orders is varied, not that of the data
  ([details](exchange-latency.md#limits)).
- Markouts in the backtester use the replayed book's mid at the end of each message group, which
  leaves out the measured trader's own orders; the C and Python interfaces to the simulator do
  not return the P&L attribution or the markout curve
  ([details](execution-metrics.md)).
- Latency and throughput were measured on one laptop only, in-process. An order that trades
  allocates the vector of trades the book returns.
- The gateway has no authentication. It keeps up to 200,000 reports for a client that never
  confirms any, and an entry for every client id that was ever used, without a limit on their number
  ([docs/protocol.md](protocol.md#sessions)). Without a log directory a restart loses its state;
  with one, a commit synced on every batch took a median of 0.9 to 2.4 ms on one laptop. Its latency was
  measured on one laptop over loopback only, at fixed request rates
  ([docs/observability.md](observability.md#latency-objectives)); its metrics endpoint has no
  authentication and no collector or alerting is included. A client next to one that floods the
  gateway is served, but waits behind up to 64 pieces of the other's input
  ([docs/fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)).
- The pre-trade limits count a client's order rate in exchange requests, not in seconds (the log
  carries no time), do not distinguish instruments, and trust the operator client id, which is
  not authenticated. They are off unless switched on, and the replicas and any recovery must run
  with the same options ([docs/risk.md](risk.md)).
- The market-data feed has no authentication, sends one level message per level per request
  rather than every change, and does not resend trades lost in a gap that a snapshot closes. A
  subscriber too slow for the load recovers but falls behind again.
- The Byzantine-fault-tolerant ordering has run on one machine only, over loopback, with four
  replicas; seven were run in simulation. Its members and keys are fixed, a state above 15 MiB
  cannot be sent to a replica that fell behind, and with one replica excluded and another stopped
  nothing is ordered until the stopped one returns. Faults that leave no evidence (silence, delay, a
  consistent reordering) are tolerated but not excluded. Over loopback it answered about 3,700
  requests per second against 14,800 of the crash-tolerant cluster; the wait for the disk sets its
  pace, and on Linux it gained less than it was meant to ([details](bft.md#measurements)). In the
  simulation it sent about 6 to 10 times as many messages between replicas per request as the
  crash-tolerant sequencer and needed about 190 to 360 times its processor time, mostly
  signature checks ([details](bft.md#measurements)).
- The experiment scheduler has run on one machine only and has no authentication. It relies on
  jobs that repeat exactly, finds a worker that returns wrong results only through the jobs it
  repeats, and trusts its nodes ([docs/scheduler.md](scheduler.md#limits)).
- The replication library runs behind a single sequencer, which is a single point of failure;
  the replicated sequencer removes it but tolerates only nodes that stop, not nodes that lie,
  has fixed members, and a stall of a majority's disks holds up every commit. Replicas are
  compared only every K records, a strict majority decides (three replicas tolerate one fault,
  and two equal faults outvote a correct replica), the replication port has no authentication,
  and a faulty replica is detected but not proven faulty to a third party. Checkpoints hash the
  whole state, so throughput falls as they are taken more often
  (16,663 records per second with one replica on its own thread and a checkpoint every 1,000
  records, 438,910 with one every 100,000, on one laptop).
