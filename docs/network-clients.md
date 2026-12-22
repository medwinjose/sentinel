# The agents as network clients

The simulation's agents can trade through the order-entry gateway and read the market-data
feed, as separate clients, instead of calling the order book directly. The code is the crate
`sentinel-netsim` (`engine/crates/netsim/`, standard library only); the runner reaches every
exchange through one interface, `sentinel_agents::venue::Venue`.

## The interface between the runner and an exchange

The runner sends each agent's actions to a venue and handles two kinds of event it gets back:

- **what the exchange did**, at the time it did it: an order applied with its fills (the
  resting order's fill first, for each trade) and whether part of it rests, an order refused,
  a cancel applied or not found. The runner's counts, the trust scorer (which by design sees
  owners, as an exchange or regulator would), the markouts and the market maker's inventory
  measures are recorded from these;
- **what an agent learns**, at the time it learns it: its own fills and refusals, and, for the
  market maker, each trade on the feed and whether it was one of its own fills.

Each agent decides on the venue's `view` of the book for it. The in-process exchange applies
every action at once, reports both kinds of event at once, and gives every agent the book
itself; `sentinel_agents::sim::run` uses it and its results are what they were before the
interface existed (the fixed-seed fingerprints and the 500-seed sweep are unchanged).

## The networked venue

`NetVenue` holds one gateway (`sentinel_gateway::gateway::Gateway`, with its matching core) and
one feed publisher. Each agent, and the seed book, is a client with its agent id:

- it logs on, sends each action as a numbered request in the protocol's bytes, and decodes the
  numbered reports the gateway returns (a report out of sequence is counted);
- it subscribes to the feed and rebuilds the price levels with the feed client, asking for a
  snapshot at the start;
- it builds the book it decides on from what it received only: its own resting orders (from
  its acknowledgements, fills and cancel acknowledgements) and, at each price, one placeholder
  order holding the feed's total less its own quantity there, owned by an id no agent has. At
  each update, everything at a touched price is first taken out and then put back, so the view
  never holds more than its final state and cannot cross;
- clients and publisher send heartbeats on the simulated clock, and the gateway's timer runs on
  it.

The queries the agents make (best prices, best prices without their own orders, depth within a
distance, imbalance, their own orders) give the same answers on such a view as on the
exchange's book. No agent asks who owns another agent's order.

**Latency.** Every message between a client and the exchange (requests, reports and feed
messages) takes that client's stated one-way latency, in whole microseconds; the gateway
applies requests in the order they arrive, and messages due at the same time keep the order in
which they were sent. With every latency 0 every message arrives at once, in that order.
Optionally the exchange holds its outputs (`exchange_delay`), as a replicated exchange does until
a commit: for delays drawn from a table or read from a measured series, never releasing them
before those of an earlier request.

## What is checked

- With every latency 0, the whole result of a run (every count, markout, trust score, book
  sample and the adaptive spoofer's learned table) equals the in-process run's, byte for byte,
  on 20 seeds of each of the standard, estimated, following and adaptive configurations at
  5,000 events, and on the two fixed-seed fingerprint runs: 82 runs. In each, every request
  crossed the gateway as protocol bytes of a logged-on session, the gateway counted no
  malformed or duplicate message, no report or feed message was out of sequence, no session
  was closed, and every client's rebuilt levels equal the exchange's book at the end. In 42
  of them every agent's view gave the same answers as the exchange's book after every
  delivery, at distances 0 to 10 ticks.
- With a latency, unit tests check when an order reaches the exchange (after one latency) and
  each view (after two), what the market maker learns of its own trades, a cancel that arrives
  after a fill, a refused order, and that quiet sessions stay open.
- 15 bugs planted in the venue, the views, the sessions, the latency queue and the runner's use
  of the interface are each caught by a test; the first run left two survivors, for which two
  tests were added.

Long check, about 45 s in a release build:
`cargo test -p sentinel-netsim --release -- --ignored`.

## Latency and the market maker

`netsim_latency` (in `engine/`: `cargo run --release -p sentinel-netsim --bin netsim_latency --
--out ../docs/evidence/netsim-latency.json`) runs the standard configuration with trust
strength 0 for 20,000 events on seeds 7200 to 7239, in process and with three latency
settings, and compares the market maker's outcomes paired by seed (simulation; ticks × lots;
95 % bootstrap intervals over seeds). The hypothesis written before the run was that the market
maker's adverse selection rises with its own latency; a two-sided sign-flip test per
comparison, Holm-corrected over the two.

| Setting | Adverse selection at 5 s | Effective spread | P&L | Fills | Cancels too late |
|---|---|---|---|---|---|
| In process | 1,901.6 | 1,084.9 | −832.0 | 1,303.6 | 0 |
| Every agent 1 ms, against in process | −2.9 [−45.2, 41.7] | −19.8 [−27.6, −11.9] | −2.7 [−56.0, 44.1] | +7.3 [2.2, 12.3] | +23.9 |
| Market maker 5 ms, against every agent 1 ms | −78.1 [−122.3, −33.7] | −72.8 [−90.0, −56.0] | +13.0 [−33.2, 61.3] | +36.6 [29.8, 43.6] | +96.3 |
| Market maker 20 ms, against every agent 1 ms | −230.7 [−300.1, −160.3] | −323.7 [−359.7, −288.7] | −46.4 [−107.7, 15.9] | +183.1 [174.1, 192.4] | +472.6 |

First row: means over seeds; other rows: mean paired differences. The hypothesis is not
supported: a slower market maker has *lower* adverse selection in this market (p = 0.0015 at
5 ms and p < 0.0001 at 20 ms, both below their Holm limits, in the opposite direction), with a
lower effective spread, more fills and no difference in P&L that the intervals can show. Its
cancels more often arrive after the quote has filled. The two spread measures fall together
because a stale quote fills after the mid has moved: the loss is then in the effective spread, not
in the adverse selection that follows the fill ([exchange-latency.md](exchange-latency.md)). The
agents were written for an exchange that answers at once and do not allow for orders in flight.

## Limits

- The clients, gateway and feed run in one process on one simulated clock: no operating-system
  sockets and no threads. The gateway's TCP server and the feed's TCP fan-out are tested
  separately ([protocol.md](protocol.md)).
- The channel neither loses nor reorders messages; the feed's recovery from loss is tested
  separately.
- The trust score reaches the market maker at once, whatever its latency.
