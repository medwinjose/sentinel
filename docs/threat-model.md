# Adversary model

This describes what the adversaries do in the code and what the defender can see. It is a
description of the simulator, not of real markets.

**What the agents observe.** The order book exposes the best bid, the best ask, the spread, the
resting quantity within a number of ticks of each best price and the order imbalance
I = (B − A) / (B + A), where B and A are the bid and ask quantity within 5 ticks of the best bid
and the best ask. Only the informed trader observes the fundamental value V, with noise. Two
agents react to I, in a stated linear way that is not calibrated to data:

- the noise trader's orders that cross the spread buy with probability 0.5 + θ · I / 2, θ = 0.5;
  its orders that join the best price stay evenly split, so that they do not feed the imbalance
  they would react to;
- the market maker's fair value is the price of the last trade between two other agents plus
  ψ · I ticks, ψ = 2, with I computed without its own quotes: an imbalance adjustment in the
  spirit of the micro-price. Its own trades do not move it.

A large order resting near the best price therefore moves the market maker's quotes and leans the
noise trader's crossing orders, whether or not it ever trades. When one side of the book is
empty the traders and spoofers price from the side that is present.

**Spoofer.** It works in cycles of two arrivals. At the first it places a layer of 500 to 1,000
lots on a random side, 2 ticks behind the other agents' best price there, close enough to move I.
At the next it cancels the layer and trades on the other side: after a bid layer it sells at the
best bid, after an ask layer it buys at the best ask, 10 to 50 lots but no more than rests at that
one price. A layer still resting 1 s after it was placed is cancelled. A control setting runs the
same cycle without the layer.

**Adaptive spoofer.** An ε-greedy tabular Q-learner over 36 states (its own trust score in three
bands, the sides its layers are on, and the sign of its inventory) and 6 actions: place a 500-lot
layer 2 ticks behind the best bid or the best ask, sell at the best bid or buy at the best ask (up
to 20 lots and no more than rests at that price, after cancelling its own layers on the side it
trades against), cancel its layers, or wait. Its inventory is limited to 200 lots. The reward for
an action, credited at its next arrival, is the change in its mark-to-market P&L (cash plus
inventory at the mid-price), in ticks × lots. It runs in the standard market in place of the
spoofer.

**Informed trader.** At each arrival it cancels what is left of its previous order and observes
V plus an error drawn uniformly from the integers −2 to 2. If another agent's best ask is at least
2 ticks below its observation, it buys with a limit price 2 ticks below the observation, taking
every ask up to that price; if the best bid is at least 2 ticks above, it sells in the same way;
otherwise it does nothing. Its orders are the only channel from V to the price: no other agent
sees V and the mid-price has no drift term. It has no inventory limit and does not model its own
price impact.

**Defender.** The trust scorer keeps rolling windows of 100 events per agent and is told the true
owner of each order it records: the view of an exchange or a regulator, not of a market maker
on an anonymous venue, so it is an upper bound on what such a market maker could know. It
receives the fills of resting and of incoming orders, and only cancels that succeed. Its four components carry equal weight:

- markout: the mean price move in the agent's favour five simulation steps after its fills,
  mapped through a sigmoid, so that favourable moves for the agent lower its trust;
- cancel ratio: cancellations divided by placements, each counted in its own window;
- order lifetime: mean time from placement to cancel or fill, mapped as `1 − exp(−t / 1 s)`;
- aggressiveness: the share of orders that cross the spread.

The market maker receives one number: the agents' scores weighted by the number of orders each
placed in the last 10 seconds of simulated time (1 when none did). A quote on a lit book is shown
to every counterparty, so a score per counterparty could not be applied to it.
