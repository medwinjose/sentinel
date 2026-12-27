# Findings on markets, in one page

Every result of the quantitative half of this project: what was asked, on which data, how it was
measured, how large the effect is and which command gives it again. Results that failed or went
against the hypothesis stand beside the others. Brackets are 95 % intervals unless another level is
named. A test compares the figures on this page with the files in [`evidence/`](evidence)
(`analysis/tests/test_findings.py`).

**Data.** *Deribit*: BTC-PERPETUAL, the first day of each month from 2025-12 to 2026-11, from the free samples
of [Tardis.dev](https://tardis.dev); models are fitted on the first six days and tested on the last
six. *Three venues*: the same twelve days of bitcoin perpetuals on Binance, Bybit and OKX, same source.
*Hyperliquid*: every order of the bitcoin perpetual on 30 days of December 2025
([doi 10.5281/zenodo.18184441](https://doi.org/10.5281/zenodo.18184441), CC BY 4.0). *FI-2010*: five Nasdaq Nordic
stocks, ten days of June 2010 (Ntakaris et al., CC BY 4.0). *Simulation*: this project's own market;
its amounts are in ticks × lots per run and say nothing about a real market's size of effect.
Several studies share the same six Deribit test days. Those after the first are second looks, and
their pages say so.

## What prices, orders and volatility do

| Question | Result | Method |
|---|---|---|
| Does order-flow imbalance explain price changes? | Over 1 s, R² 0.367 on the training days and 0.196 [0.131, 0.251] on the test days | Deribit; linear regression, block bootstrap ([page](empirical-microstructure.md#order-flow-imbalance-and-price-impact)) |
| Does the size of the best quotes tell the next move? | Its direction, in part: AUC 0.673 [0.665, 0.681] on the test days | Deribit; logistic regression ([page](empirical-microstructure.md#book-imbalance-and-the-next-mid-move)) |
| How far do market orders reach into the book? | Not as the quoting models assume: 94.6 % stop at the best price, against 65.0 % under the fitted exponential form, which is rejected | Deribit; 289,261 orders of the training days ([page](empirical-microstructure.md#fill-intensity-against-distance)) |
| How much order flow follows from earlier orders? | Branching ratio 0.853 [0.831, 0.861], on the test days 0.852 [0.829, 0.865]; nearly all from orders of the same side | Deribit; two-sided Hawkes model, hourly baseline, five time scales ([page](empirical-microstructure.md#clustering-of-aggressive-orders-a-multivariate-hawkes-model)) |
| Does the impact of an order last? | It decays with the exponent 0.28 [0.25, 0.32] while order signs persist with 0.47 [0.38, 0.72]; it grows with size only as the power 0.08 [0.07, 0.09] | Deribit; propagator model by order count ([page](empirical-microstructure.md#trade-impact-and-its-decay)) |
| How volatile is the mid? | 131.4 ticks² per second [115.2, 150.4]; returns one step apart correlate by +0.125, so models with independent noise do not fit | Deribit; realised kernel, 30-minute pieces ([page](empirical-microstructure.md#volatility-under-microstructure-noise)) |
| Which of three venues moves first? | Trades on OKX come 25 ms [25, 40] before those on Bybit (99.29 % interval); no other leader is shown, and no venue dominates the long-run price | Three venues; Hayashi–Yoshida lags, component shares ([page](price-discovery.md)) |

## What can be forecast

| Question | Result | Method |
|---|---|---|
| The direction of the next move? | Boosted trees reach an AUC of 0.788 at 1 s, 0.030 [0.026, 0.034] above the micro-price; the advantage is 0.022 at 10 s and 0.0075 at 60 s | Deribit; settings chosen on two validation days, Holm over 12 ([page](empirical-microstructure.md#gradient-boosted-trees-and-a-network)) |
| Does the micro-price say where the mid will be? | A little: its squared error is lower by 0.47 % at 1 s, 0.13 % at 10 s and 0.03 % at 60 s than that of no change; it does not beat the size-weighted mid | Deribit; states of spread and imbalance ([page](empirical-microstructure.md#micro-price-and-short-horizon-prediction)) |
| Its size? | Hardly: the best forecast lowers the squared error by 2.3 %, at 10 s | the same |
| Do the signals survive the size of the search? | Of 39 trials Holm keeps 29 and Benjamini–Hochberg 32; the chosen rule breaks even at a fee of 0.3 to 0.7 bp, with no latency modelled | Deribit; purged folds, deflated Sharpe ratio, probability of overfitting ([page](signal-research.md)) |
| The variance of the next half hour? | Better than by the last value: QLIKE lower by 0.096 [0.055, 0.138], on 6 of 6 days; no advantage over GARCH is shown | Deribit; regression on 0.5, 2 and 4 hours ([page](empirical-microstructure.md#forecasting-the-next-half-hours-variance)) |
| The variance of the next day? | Not shown: 29 forecasts remain after a hole of 16 days in the data, and none of five comparisons passes. QLIKE 0.366 for averages of the last days, 0.727 for the last value, 0.335 for GARCH | Hyperliquid trades, October 2025 to January 2026 ([page](empirical-microstructure.md#forecasting-the-next-days-variance)) |
| FI-2010, the public benchmark? | Macro F1 up to 0.767 on the published labels, but these mostly record moves already visible. On targets that lie ahead the best is 0.465, and direction is ranked with an AUC of up to 0.703 | FI-2010; the paper's nine folds ([page](fi2010-benchmark.md)) |

## Trading against the recorded market

The replayed prices do not react to the orders placed in it. No strategy here is claimed to earn
money, and none did.

| Question | Result | Method |
|---|---|---|
| Which quoting rule loses least? | All lose, on every day. Per test day: joining the best price −0.00372 BTC, Avellaneda–Stoikov −0.00103, Guéant–Lehalle–Fernandez-Tapia −0.00175, the last with a weighted mid −0.00169; mainly by trading less | Deribit; queue-position replay, 10 ms, no fee ([page](quoting-strategies.md)) |
| Does a quoter that learns its distances from its own fills lose less? | Yes, by trading a fiftieth as much: less by 0.00093 [0.00032, 0.00153] BTC a day. Each dollar it trades loses more (3.7 against 0.84 bp), and a fixed wider quote did better on 6 of 6 days, not shown (p 0.057) | the same replay ([page](quoting-strategies.md#distances-learned-from-trades)) |
| How should a 30-minute order be spread? | Trading early (Almgren–Chriss, κT = 3) lowers the standard deviation of the cost from 15.7 to 11.9 bp on 6 of 6 days; the mean differs by −0.03 bp [−0.20, 0.07] | Deribit; 184 half hours ([page](execution-schedules.md)) |
| What does latency cost a market maker? | 10 ms multiply the daily loss of the Guéant–Lehalle–Fernandez-Tapia rule by 2.4, on 12 of 12 days. Adverse selection per unit falls by 0.27 bp [0.12, 0.46]; more stale quotes are hit | Deribit replay, all twelve days ([page](exchange-latency.md)) |

## Can a simulator be fitted to the data?

Not yet, and nothing in this project is called calibrated.

| Model | Result | Method |
|---|---|---|
| Parameters set by hand | Reproduces heavy tails and returns that hardly correlate; its order book is too thin, and order flow explains far less of its price changes than in published studies | checks of known regularities ([page](stylised-facts.md#results)) |
| Parameters estimated one by one | 6 of 8 checks pass on the test days; all 8 were required | Deribit ([page](stylised-facts.md#a-configuration-with-parameters-estimated-from-data)) |
| Eight parameters fitted jointly | 7 of 8 checks pass on the test days and 7 of 8 on six further days; the model's own test rejects it (J = 178 on 2 degrees of freedom) | simulated moments, 384 runs per step ([page](stylised-facts.md#the-agent-model-fitted-by-simulated-moments)) |
| The best quotes as reacting queues | The second model passes 2 of 5 checks on the test days and 1 of 5 on six further days | fitted rates, simulated paths ([page](empirical-microstructure.md#a-queue-reactive-model-of-the-touch)) |

## Does weighting displayed depth by trust protect a market maker?

The question the simulator was built for. A spoofer shows depth it means to withdraw; the market
maker reads depth to set its price. Each resting order is given the weight at which it can be
believed, from an anonymous order feed. The figures are the market maker's adverse selection
against the alternative, negative meaning less loss.

| Setting | Against reading depth in full | Against ignoring depth | Method |
|---|---|---|---|
| Standard market | −141.0 [−147.0, −135.2] | **+46.5 [41.1, 51.8]: ignoring depth is better** | simulation, 1,000 paired seeds, plan published first ([page](confirmatory.md)) |
| Market whose honest depth informs as much as Deribit's | −35.6 [−37.5, −33.7] | −39.8 [−42.1, −37.6] | the same ([page](informative-depth.md)) |
| Strongest attacker found, standard market | **+184 [137, 231]: the weights are worse** | −213 | attacks searched on other seeds ([page](robustness.md)) |
| Strongest attacker found, informative market | **+718 [693, 743]: the weights are worse** | −1,192 | the same |

- A market maker that learns its distance and its use of depth from what its trades cost it does better
  than each of these, but not than one that always quotes 6 ticks wider: −4.3 [−9.7, 1.0] in the
  standard market, not shown, and −17.4 [−21.9, −13.0] in the informative one, its result at the
  true value, each facing the strongest attack of limited cost made for it (simulation, 1,000 paired
  seeds, plan published first; [page](learning-from-trades.md)).
- The weights help against a spoofer that does not adapt, and only where depth is worth reading
  are they better than not reading it. **An attacker that knows the weights beats them.**
- As a detector the score tells the standard spoofer's orders from honest ones with an AUC of 0.962;
  a layer split into 25 orders mostly evades it ([page](depth-trust.md#as-a-detector)).
- On real orders the weights foretell which will be cancelled within 5 s (AUC 0.841 [0.833, 0.848])
  but remove 75.6 % of the depth, and what is left says less about the next price change: the
  AUC falls by 0.053 [0.045, 0.061] from 0.782, on 30 of 30 days (Hyperliquid;
  [page](order-level.md)). The defence as tuned in the simulator does not carry over to that
  market.
- Weights learned from what the depth at each distance foretold do no such harm: on 15 of 15 later days
  they say a little more than depth in full, by 0.0044 [0.0032, 0.0056], and more than the published
  weights by 0.050 [0.040, 0.059] ([page](order-level.md#weights-learned-from-what-depth-foretold)).

![The weights against the alternatives, standard market](figures/confirmatory.svg)

## Commands

From the repository's root, with the engine built (`cd engine && cargo build --release && cd ..`)
and the analysis package installed. Each command writes the file of [`evidence/`](evidence) that
holds its results. The two confirmatory runs need no data. The others need files that this
repository may not contain; [data-pipeline.md](data-pipeline.md) and the pages say how to get them.
Below, `$PROC` is `data/processed/tardis/deribit` and `$RAW` is `data/raw/tardis/deribit`.

```bash
E=docs/evidence; M=sentinel_analysis; PROC=data/processed/tardis/deribit; RAW=data/raw/tardis/deribit
# what prices, orders and volatility do
python -m $M.empirical.microstructure --processed $PROC --out $E/microstructure.json
python -m $M.empirical.order_flow_hawkes --processed $PROC --out $E/hawkes.json
python -m $M.empirical.impact --processed $PROC --out $E/impact.json
python -m $M.empirical.volatility --processed $PROC --out $E/volatility.json
python -m $M.empirical.price_discovery --raw data/raw/tardis --out $E/price-discovery.json
# what can be forecast
python -m $M.empirical.prediction_ml --processed $PROC --out $E/prediction-nonlinear.json
python -m $M.empirical.signals --processed $PROC --out $E/signals.json
python -m $M.empirical.volatility_forecast --processed $PROC --out $E/volatility-forecast.json
# trading against the recorded market
python -m $M.market_making --raw $RAW --out $E/market-making.json
python -m $M.execution --raw $RAW --processed $PROC --out $E/execution.json
# the defence
python -m $M.confirmatory run --plan $E/preregistration.json \
    --runs $E/confirmatory-runs.csv --out $E/confirmatory.json
python -m $M.confirmatory run --plan $E/preregistration-informative.json \
    --runs $E/confirmatory-informative-runs.csv --out $E/confirmatory-informative.json
python -m $M.depth_detector run --out $E/depth-detector.json
```

The remaining results take several steps, given on their pages: [FI-2010](fi2010-benchmark.md#reproduce),
[latency](exchange-latency.md#reproduce), [the simulator's parameters](stylised-facts.md),
[the queue models](empirical-microstructure.md#a-second-model-joint-moves-and-memory),
[the adapting attacker](robustness.md#commands), [the market maker that
learns](learning-from-trades.md#commands) and [real orders](order-level.md#reproduce).
