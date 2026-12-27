# Market maker

Prices are in ticks, quantities in lots and time in simulation seconds.

```text
reservation price  r = m − q · γ · σ² · H
total spread       δ = γ · σ² · H + (2 / γ) · ln(1 + γ / κ)
quotes             bid = r − δ / 2,  ask = r + δ / 2
```

m is the price of the last trade in which the market maker was neither side (before the first such
trade, the mid-price before it first quoted) plus ψ · I, q the inventory, σ² a fixed
variance of the price per second (ticks² / s), H a constant risk horizon in seconds, used in place
of the time left in the session, γ the risk aversion in 1 / (tick × lot) and κ the order-arrival
decay in 1 / tick. The trust
modifier replaces γ by γ_eff. A quote that would trade on arrival with another agent's order is
moved one tick inside that order's price, and the market maker does not quote the side whose fill
would take |q| above the inventory limit Q. In the standard configuration σ² = 1 tick² / s, the
variance per second of the fundamental value, and γ = 0.1, κ = 1, H = 1 s and Q = 50 lots are
working values that keep the quotes near the best prices, not values chosen for a research
question.

The fair value does not read the market maker's own trades or the book's mid-price, which its own
quotes often set: with no other trader present either would let its own fills move its price.
Three other sources can be selected (`FairValue` in `market_maker.rs`): the last trade between
any two agents, the micro-price of the other agents' best bid and ask, and an average of the other
agents' trade prices with weight 0.25 on each new trade. The default was chosen over them by
criteria written before the runs: in a market of the market maker and the adaptive spoofer alone,
the mean distance of the mid-price from the fundamental value is at most 10 ticks more than the
fundamental value's own mean distance from its start (in four fixed runs, and in 14 of 20 further
runs), and the simulation tests still pass in the standard market.

The imbalance I can be read from the book in full, the default, or with each resting order's
quantity counted at a trust weight computed from an anonymous order feed
([depth-trust.md](depth-trust.md)).

Off in every experiment but one: the market maker can set its distance and its use of depth by what
its trades cost it, and a second market maker can compete with it
([learning-from-trades.md](learning-from-trades.md)).

## Execution metrics

For each fill i of the market maker, ε_i is +1 for a purchase and −1 for a sale, p_i the price,
q_i the quantity, m_i the mid-price when the fill happened and m_i(h) the mid-price h = 5 s later.
Each metric is summed over fills, in ticks × lots.

| Metric | Per fill | Sign |
|---|---|---|
| Effective spread | ε_i · (m_i − p_i) · q_i | gain to the market maker |
| Realised spread | ε_i · (m_i(h) − p_i) · q_i | gain to the market maker |
| Adverse selection | ε_i · (m_i − m_i(h)) · q_i, the effective minus the realised spread | loss: the price moved against the position |

Adverse selection does not contain the fill price, so a wider spread does not lower it by
construction. Fills whose horizon ends after the run's last event are counted as censored and
left out of the realised spread and adverse selection. P&L is cash plus inventory at the final mid,
in ticks × lots, and equals the effective spread plus the change in value of the positions marked
at the final mid. Inventory risk is the time-weighted variance of the inventory, in lots², and
its largest absolute value.

The same horizon markout, ε_i · (m_i(h) − p_i) · q_i summed over an agent's fills, is reported
for every other agent, in ticks × lots and per lot traded; over all agents the markouts of one
trade sum to zero. The gap between the mid-price and V is sampled every 0.1 s and reported as its
mean and maximum in ticks.

`sentinel-sim sweep` and `phase-boundary` run each seed with the trust
modifier off (s = 0, the baseline) and on, and write the differences as modified minus baseline.
