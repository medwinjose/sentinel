# Pre-trade risk checks

The exchange can refuse an order before it reaches the book, and a client or the operator can stop
a client altogether. The checks sit inside the matching core ([protocol.md](protocol.md)), so they
are a function of the requests applied so far and nothing else: the write-ahead log, the replicas
and the replicated sequencer all reproduce the same refusals ([durability.md](durability.md),
[replication.md](replication.md), [consensus.md](consensus.md)).

Every check is off by default (`RiskConfig::default()`), so a gateway without limits behaves as
before. The limits are set in `GatewayConfig::risk`; they are not part of the state, so every
replica and every recovery must be started with the same configuration.

## Switching them on

```powershell
cargo run --release -p sentinel-gateway --bin sentinel-gateway -- --max-position 100 --max-order-qty 20 --collar-bps 500 --reference 100000 --rate 50:1000 --operator 900
```

Options: `--max-order-qty`, `--max-order-notional`, `--max-position`, `--max-open-notional`,
`--collar-bps`, `--reference` (the initial reference price), `--rate ORDERS:WINDOW` and
`--operator CLIENT`. A restart with a log directory must use the same options. From code, set
`GatewayConfig::risk`; `Gateway::new` applies it to the exchange it is given.

## Checks

A new order or a replace goes through the existing checks first (valid side, price, quantity, an
unused client order id) and then these, in this order; the first that fails rejects the request
with its reason code. A rejected order's client order id is used up.

| Order | Reason (code) | Rule |
|---|---|---|
| 1 | kill switch active (12) | the client has been killed and not resumed |
| 2 | rate limit (6) | the client already has `n` accepted entries within the last `w` exchange requests |
| 3 | order too large (7) | quantity above `max_order_quantity` |
| 4 | notional too large (8) | price × quantity above `max_order_notional` |
| 5 | price collar (9) | the price differs from the reference by more than `collar_bps` basis points of the reference |
| 6 | position limit (10) | the client's net position, with all its resting orders on that side and this order taken as filled, would pass `max_position` lots long or short |
| 7 | open notional limit (11) | the sum of price × resting quantity of the client's orders, with this order, would pass `max_open_notional` |

- **Reference price.** The price of the last trade; before the first trade the midpoint of the
  best bid and ask when both exist; otherwise `initial_reference`; with none of these the collar
  does not apply.
- **Rate.** The window counts requests applied by the exchange, not seconds. The write-ahead log
  carries no time, so a limit in orders per second would give different refusals on replay. The
  rate therefore bounds a client's share of the request stream, not its speed. Only entries that
  pass every check count, and cancels are never limited. A per-second limit would need timestamped log
  records, which do not exist.
- **Replace.** The order being replaced stops counting in the position and notional checks; a
  rejected replace leaves it resting.
- **Position.** Fills of both the incoming and the resting order change the net position. The check
  is worst-case: an order that would cross is counted as fully filled.

## Kill switch

`Kill { target }` cancels every resting order of `target` (lowest exchange order id first, one
`CancelAck` each, sent to the target), then marks the target killed: its new orders and replaces
are rejected with `KillSwitchActive`, its cancels still work. The sender gets
`KillState { target, killed: 1, orders, quantity }`. Killing a killed client cancels nothing and
answers again. `Resume { target }` clears the mark and answers `KillState { killed: 0 }`.

A client may kill itself. Only the configured `operator` client may kill another client or resume
anyone: a client cannot undo its own kill. Anyone else gets `NotPermitted`, with the target's id in
the `cl_ord_id` field of the reject.

Client ids are not authenticated ([SECURITY.md](../SECURITY.md)), so the operator is whichever
connection logs on with that id; the permission separates well-behaved clients, not an attacker.

## State

Per client the exchange keeps the net position, the resting quantity on each side, the resting
notional, the killed mark and the rate window's entries, and globally the request counter and the
last trade price. Resting quantities and notional are rebuilt from the resting orders when a state
is decoded; the rest is part of the state encoding (and so of the state hash and of snapshots,
magic `SNTLSNP3`). A client with nothing to remember has no record.

## Cost

`risk_bench` (`cargo run --release -p sentinel-gateway --bin risk_bench`) applies one seeded mixed
workload of 100 000 requests (60 % new orders, 30 % cancels, 10 % replaces, 8 clients) with every
check off and with every check on, in limits wide enough that no request is refused (186 972
reports in both). On the laptop of the other benchmarks, in five sessions (median of 5 or 9
alternating runs each) the checks added 17, 70, 50, 54 and 57 ns to 274 to 480 ns per request
(6 % to 15 %); the machine's speed differed between sessions, which moved the base by 1.7 times.
The figures are for `Exchange::apply` alone, not for a request through the gateway and the
network.

## Not covered

One instrument only (limits are not per instrument); no limit on cancels or on the feed; no
cancel-on-disconnect; no authentication of the operator; rate in requests, not seconds.

## Tests

`cargo test -p sentinel-gateway --test risk --test risk_durability --test risk_tcp`.

- `tests/risk.rs`: each check at its limit and one unit beyond, the replace rule, the rate window's
  edges, the kill switch and its permissions, and a reference written apart from the exchange that
  decides every request of 20 seeds × 5 000 random requests from the reports alone (positions from
  fills, resting orders from acknowledgements, fills and cancels) and compares positions, resting
  quantities and kill marks after every request.
- `tests/risk_durability.rs`: with the limits on, 20 seeds × 3 sync policies × 3 crash images
  recover the state of the requests the log holds, and a recovered gateway goes on as the live one.
- `tests/risk_tcp.rs`: eight clients trade over TCP while the operator kills four of them; no
  killed client's order is acknowledged after its kill, none rests at the end, no fill follows a
  cancel, and clients that were not killed see no refusal.
- `tests/linearizability.rs`: the separately written exchange model includes the kill and resume
  requests.
