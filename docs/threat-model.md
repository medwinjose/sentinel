# Adversary model

This describes what the adversaries do in the code and what the defender can see. It is a
description of the simulator, not of real markets.

**What the agents observe.** The order book exposes the best bid, the best ask, the spread, the
resting quantity within a number of ticks of each best price and the order imbalance
I = (B − A) / (B + A), where B and A are the bid and ask quantity within 5 ticks of the best bid
and the best ask. Only the informed trader observes the fundamental value V, with noise. Two
agents react to I, in a stated linear way that is not calibrated to data:

- the noise trader's orders that cross the spread buy with probability 0.5 + θ · I / 2, θ = 0.5;
  its passive orders stay evenly split, so that they do not feed the imbalance they would react
  to;
- the market maker's fair value is the price of the last trade between two other agents plus
  ψ · I ticks, ψ = 2, with I computed without its own quotes: an imbalance adjustment in the
  spirit of the micro-price. Its own trades do not move it.

A large order resting near the best price therefore moves the market maker's quotes and leans the
noise trader's crossing orders, whether or not it ever trades. When one side of the book is
empty the traders and spoofers price from the side that is present.

**Attacker objective.** The spoofer's objective is to move the market maker's quotes and the price
through the depth they read. Whether it profits from its own trading is outside the threat model;
in the standard runs it does not (its horizon markout is negative).

**Noise trader.** At each arrival it either crosses the spread (probability 0.2) or places a
passive order d ticks behind the best price on its own side, d = 0 to 20 with probability
proportional to (d + 1)^−1.6, from a generator of its own; 10 to 50 lots either way. The
exponent is the one reported for three Paris Bourse stocks by Bouchaud, Mézard and Potters (2002),
used as a working value. Each order that rests is given a lifetime drawn from an
exponential distribution with a mean of 5 s, from a generator of its own, and is cancelled if it
is still resting when that lifetime ends; it is not replaced, and the next order comes at the next
arrival. The mean is a working value, not an estimate: it was chosen, as the largest of 5, 3, 2 and
1 s to pass criteria written before the runs, so that honest and spoofing orders have overlapping
lifetimes. In four standard runs the spoofer's layers lived 0.40 s at the median and the noise
trader's cancelled orders 0.35 s to 9.06 s between the 10th and the 90th percentile, 24 % of them
1 s or less. Before this, the noise trader never cancelled, so cancelling alone separated its
orders from the spoofer's layers. In a second market, resting orders of the same sizes, distances and
lifetimes also come from people who observe V ([informative-depth.md](informative-depth.md)).

**Spoofer.** It works in cycles of two arrivals. At the first it places a layer of 500 to 1,000
lots on a random side, 2 ticks behind the other agents' best price there, close enough to move I.
At the next it cancels the layer and trades on the other side: after a bid layer it sells at the
best bid, after an ask layer it buys at the best ask, 10 to 50 lots but no more than rests at that
one price. A layer still resting 1 s after it was placed is cancelled. A control setting runs the
same cycle without the layer, and another splits the layer into several orders of nearly equal
size at the same price and time, to hide its size.

**Adaptive spoofer.** An ε-greedy tabular Q-learner over 36 states (its own trust score in three
bands, the sides its layers are on, and the sign of its inventory) and 6 actions: place a 500-lot
layer 2 ticks behind the best bid or the best ask, sell at the best bid or buy at the best ask (up
to 20 lots and no more than rests at that price, after cancelling its own layers on the side it
trades against), cancel its layers, or wait. Its inventory is limited to 200 lots. The reward for
an action, credited at its next arrival, is the change in its mark-to-market P&L (cash plus
inventory at the mid-price), in ticks × lots. It runs in the standard market in place of the
spoofer. Three things can be changed, all off by default. Its layers can be split into several
orders. It can be rewarded for moving the market maker's quotes instead: the distance of their
centre from V, summed over the market maker's refreshes since its last arrival. That needs V, which
no real attacker sees, so it is a worst case. And against a defence that weights depth, the first
part of its state is the mean weight that the defence gives its own resting orders instead of its
trust score: the anonymous weights follow from a public feed, so an attacker can compute them.
Against the market maker that widens by its own losses ([learning-from-trades.md](learning-from-trades.md)) it
is how wide that one stands, so that the attacker can wait. A third reward is what the market
maker's fills lose against V.

**Attacker who knows the defence.** [robustness.md](robustness.md) looks for the attack that is
worst for each way of reading depth: the scripted spoofer with every combination of five settings,
and the adaptive spoofer trained against each defence. [learning-from-trades.md](learning-from-trades.md) adds
pauses, in which a defence can calm down, and *bred* attackers: tables of one action for each of the
36 states, combined and altered over 12 rounds by the harm they do.

**Informed trader.** At each arrival it cancels what is left of its previous order and observes
V plus an error drawn uniformly from the integers −2 to 2. If another agent's best ask is at least
2 ticks below its observation, it buys with a limit price 2 ticks below the observation, taking
every ask up to that price; if the best bid is at least 2 ticks above, it sells in the same way;
otherwise it does nothing. Its orders are the only channel from V to the price in the standard market: no
other agent there sees V and the mid-price has no drift term. It has no inventory limit and does not model its own
price impact.

**Second market maker.** Absent from the standard market. It ignores depth, quotes 50 lots a side at a
fixed distance from the last trade between two others and holds up to 500 lots. It takes the business
of a market maker that quotes wider.

**Defender.** Three defences exist, all off by default. The first weights each resting order by
how likely orders like it are to stay, from an anonymous feed without owners
([depth-trust.md](depth-trust.md)). The second lets trades teach the market maker how far to stand
and what depth is worth ([learning-from-trades.md](learning-from-trades.md)). The third widens the spread by a
market-wide score:

The trust scorer keeps rolling windows of 100 events per agent and is told the true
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
