# Execution metrics: markouts and P&L attribution

One library, `sentinel-metrics` (`engine/crates/metrics/`, standard library only), measures the
fills of one trader in the simulator and in the backtester: markouts at several horizons,
effective and realised spread, adverse selection, time-weighted inventory, and a split of the
P&L into four parts that add up to the total exactly.

## Definitions

For a fill with sign ε (+1 buy, −1 sell), quantity q, fill price p, the mid m in force when it
filled, the mid m_h in force a horizon h later, the final mid M and fee f, and v the value of one
unit of quantity at a price (v(x) = x for a linear contract, v(x) = −1/x for an inverse one):

| Quantity | Definition | Sign |
|---|---|---|
| Effective spread (spread capture) | ES = ε q (v(m) − v(p)) | gain |
| Realised spread | RS(h) = ε q (v(m_h) − v(p)) | gain |
| Adverse selection | AS(h) = ε q (v(m) − v(m_h)) = ES − RS | loss |
| Inventory revaluation after h | IR(h) = ε q (v(M) − v(m_h)) | gain |
| Total P&L | ES − AS + IR − F = Σ ε q (v(M) − v(p)) − F | gain |
| Price markout | Σ ε q (m_h − p) / Σ q, in price units | gain |

The mid in force at time t is the mid after every market event with time ≤ t, so an event at
exactly the horizon counts; the mid at a fill is the mid before the fill's own event. A fill
whose horizon ends after the last event is *censored*: the markout curve leaves it out and the
attribution takes m_h = M for it, so the identity holds over every fill. The price markout is a
quantity-weighted move of the mid away from the fill price, in ticks or dollars, comparable
across contracts.

**Units.** In the simulator: ticks × lots (a linear contract in ticks). In the backtester on
Deribit BTC-PERPETUAL (an inverse contract): BTC, with quantity in USD contracts; the price
markout is in USD.

## Exact arithmetic

Prices and mids are integers in half a price unit (a mid of best bid b and best ask a is b + a),
so mids are exact. Every amount is an `i128` count of 2⁻⁶⁴ of the P&L unit. For a linear
contract v is exact; for an inverse contract 1/x is rounded once per price, to the nearest
2⁻⁶⁴ of the asset per unit of quantity. Each attribution term is a difference of these values,
so the four terms telescope: the identity ES − AS + IR − F = total holds as an equality of
integers, with no rounding. Fees are rounded once per fill (rate in millionths of a basis point).
The bound on any total is about 9.2 × 10¹⁸ P&L units.

What the tests check (counts from `cargo test`):

- hand-computed values for every quantity above, for linear and inverse contracts, fees and
  rebates, several horizons, an event at the horizon, censoring, maker and taker fills, inputs
  that cannot be valued, and time-weighted inventory;
- a property test (2,000 random sequences of fills and mids, both contracts, random fees and
  horizons) that the four terms equal the total exactly, that the total equals the P&L computed
  separately from the inputs, and that it agrees with a plain floating-point P&L within 10⁻⁹ of
  the gross notional;
- in the simulator, on 20 seeds, that the market maker's attribution total equals its own P&L
  exactly;
- in the backtester, on 1,000 generated streams each, that the total equals the account's equity
  exactly for a linear contract without fees, and within 10⁻⁹ of the gross notional with fees
  and for the inverse contract; and two hand-computed runs on the replayed mid, one of them a fill
  that crosses displayed depth at the end of a message group (its reference mid is the one before
  that group).

17 bugs planted in the library and its two users (signs, the horizon and censoring rules, units
of marks and fees, the maker and taker split, the inventory weighting, the time at which the mid
is set) are each caught by at least one test; the first run left one survivor, for which the
crossing-fill test was added.

## Use

- `sentinel-sim run` prints the market maker's attribution at its 5 s horizon.
- `sentinel-backtest run` prints, per simulated exchange, the attribution at
  `--attribution-horizon-us` (default 1 s) and the markout curve at `--horizons-us` (default 0.1,
  1, 5, 10 and 60 s). The mid is that of the replayed book (other participants' orders) at the
  end of each message group.
- `python -m sentinel_analysis.backtest --raw data/raw/tardis/deribit --out
  docs/evidence/backtest-attribution.json` (from `analysis/`) runs the example strategy over every
  day and records them.

The C and Python interfaces to the simulator do not return the attribution or the curve yet.

## The example strategy on the backtester

The join-touch example of [backtester.md](backtester.md) (100 USD post-only at the best bid and
ask, fees 0), summed over the 12 Deribit days, with the attribution at 1 s (results in
[evidence/backtest-attribution.json](evidence/backtest-attribution.json)). This is a description
of the fill model under stated assumptions, not a strategy under test. P&L parts in BTC; price
markout in USD, quantity-weighted, positive when the mid moved in the fill's favour.

| Cancel model | Latency | Maker quantity (USD) | Spread capture | Adverse selection (1 s) | Revaluation after 1 s | Total | Price markout 0.1 s | 1 s | 10 s | 60 s |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| back | 0 | 21,530,430 | +0.0016 | 0.0243 | −0.0060 | −0.0287 | −4.47 | −6.11 | −7.31 | −7.67 |
| proportional | 0 | 23,291,845 | +0.0017 | 0.0260 | −0.0069 | −0.0312 | −4.37 | −6.03 | −7.32 | −7.68 |
| front | 0 | 24,699,080 | +0.0017 | 0.0263 | −0.0070 | −0.0315 | −4.13 | −5.73 | −6.95 | −7.23 |
| back | 10 ms | 31,401,340 | −0.0048 | 0.0380 | −0.0118 | −0.0546 | −5.68 | −7.65 | −9.23 | −9.56 |
| proportional | 10 ms | 32,855,612 | −0.0043 | 0.0393 | −0.0127 | −0.0562 | −5.47 | −7.43 | −9.03 | −9.37 |
| front | 10 ms | 34,341,820 | −0.0042 | 0.0396 | −0.0124 | −0.0562 | −5.24 | −7.14 | −8.68 | −8.97 |

Every fill is a maker fill. The totals equal the equity at the last mid printed by the same run
(largest relative difference 5.5 × 10⁻¹³ over the 72 day-configurations), and the fills, cash
and equity are the same as before the metrics were added. Adverse selection is a cost on every
day in every configuration, and the mid keeps moving against the filled quotes from 0.1 s to
60 s. With 10 ms of latency, spread capture turns negative (stale quotes fill at prices worse
than the mid before the fill) and adverse selection rises by about half; of the extra loss,
adverse selection is the largest part.
