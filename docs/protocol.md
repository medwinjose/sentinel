# Order-entry gateway and protocol

The crate `sentinel-gateway` (`engine/crates/gateway`) puts the order book behind a TCP service.
Clients log on, send new orders, cancels and replaces, and receive acknowledgements, rejects and
fills. The book stays single-threaded: one core thread takes every request from a single inbound
queue and applies it in order. The server binds loopback addresses only.

```bash
cd engine
cargo run --release -p sentinel-gateway --bin sentinel-gateway -- --bind 127.0.0.1:7001
```

The binary prints the address it listens on and runs until stopped. A Rust client is in
`sentinel_gateway::client`.

## Components

| Module | Role |
|---|---|
| `protocol` | Message types, the binary encoding and decoding, and a buffer that cuts a byte stream into frames. |
| `exchange` | The order book with the gateway's bookkeeping: exchange order ids, each client's order ids, match ids, and the reports each request produces. |
| `gateway` | The session layer as a state machine without input or output: it takes bytes and the time from a connection and returns frames to send and connections to close. Logon, sequence numbers, duplicates, heartbeats, timeouts and replay live here. |
| `server` | Threads and sockets: an acceptor, a reader and a writer thread per connection, and one core thread that owns the gateway and hands every response to its writer. |
| `intake`, `outbox` | What one connection may have waiting for the core, and what may wait to be written to it ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)). |
| `client` | A blocking client that logs on, numbers its requests, keeps those not yet confirmed, and resends them after a reconnect. |

Because the gateway does no input or output itself, its tests drive it with byte strings and
chosen times, and the same code runs behind simulated networks ([consensus.md](consensus.md#how-it-is-checked),
[network-clients.md](network-clients.md)).

## Framing

Every message is one frame: a 2-byte length, then the content. All integers are little-endian.

| Field | Size | Value |
|---|---|---|
| length | 2 | bytes of content that follow (version, type and body) |
| version | 1 | 4 |
| type | 1 | message type, below |
| body | fixed per type | fields below, in order |

A length of 0 or 1 or above 128, an unknown version or type, or a body of the wrong size ends the
connection with a logout giving the reason `Malformed`. Version 4 adds the confirmation of reports,
its answer, reject reason 14, logout reasons 9 and 10 and the logout's last field; version 3 added
the kill and resume requests, the kill-state report and reject reasons 6 to 13 ([risk.md](risk.md));
version 2 added the leader's port and reason 8 to the logout. The market-data feed carries the same
version number. Frames of earlier versions are rejected. Prices are signed integer ticks;
quantities are lots. Side is 0 for a bid and 1 for an ask.

## Client to server

| Type | Name | Body (bytes) | Fields |
|---|---|---|---|
| 0x01 | Logon | 24 | client id u32, next sequence number u64, last report received u64, heartbeat interval ms u32 |
| 0x02 | NewOrder | 33 | sequence u64, client order id u64, side u8, price i64, quantity u64 |
| 0x03 | Cancel | 16 | sequence u64, client order id u64 |
| 0x04 | Replace | 40 | sequence u64, client order id u64, new client order id u64, price i64, quantity u64 |
| 0x05 | Heartbeat | 0 | |
| 0x06 | Logout | 0 | |
| 0x07 | Kill | 12 | sequence u64, target client id u32 |
| 0x08 | Resume | 12 | sequence u64, target client id u32 |
| 0x09 | Confirm | 16 | sequence u64, number of the last report stored u64 |

## Server to client

| Type | Name | Body (bytes) | Fields |
|---|---|---|---|
| 0x81 | LogonAck | 16 | next sequence number expected from the client u64, the server's next report number u64 |
| 0x82 | Ack | 24 | report number u64, client order id u64, exchange order id u64 |
| 0x83 | Reject | 18 | report number u64, client order id u64, reason u16 |
| 0x84 | Fill | 58 | report number u64, client order id u64, exchange order id u64, side u8, price i64, quantity u64, leaves u64, liquidity u8, match id u64 |
| 0x85 | CancelAck | 24 | report number u64, client order id u64, quantity cancelled u64 |
| 0x86 | Heartbeat | 0 | |
| 0x87 | Logout | 12 | reason u16, leader port u16, oldest report kept u64 |
| 0x88 | KillState | 29 | report number u64, target client id u32, killed u8 (1 after a kill, 0 after a resume), orders cancelled u64, quantity cancelled u64 |
| 0x89 | Confirmed | 24 | report number u64, last report forgotten u64, number of the request that confirmed u64 |

Reject reasons: 1 invalid price (below one tick), 2 invalid quantity (zero or above 2^32 − 1),
3 invalid side, 4 duplicate client order id, 5 unknown client order id, and from the risk checks
([risk.md](risk.md)): 6 rate limit, 7 order too large, 8 notional too large, 9 price collar,
10 position limit, 11 open notional limit, 12 kill switch active, 13 not permitted; and
14 client order id too old. Logout reasons: 1 client request, 2 sequence gap, 3 timeout, 4 malformed, 5 logon required, 6 already logged on, 7 bad logon, 8 not the leader: the server is a node of a replicated cluster that is not its leader, and
the leader port is the leader's order port on the same host if the node knows it (0 otherwise; 0
with every other reason), 9 too many reports unconfirmed, 10 reports forgotten: the last field then
holds the number of the oldest report the server has (0 with every other reason).

## Requests and reports

- **New order.** An Ack with the exchange order id, then one pair of Fill reports per trade: the
  resting order's owner receives a Fill with liquidity 0, then the incoming order's owner one with
  liquidity 1, both with the same match id. `leaves` is what remains of that order. A remainder
  rests in the book.
- **Cancel.** A CancelAck with the quantity removed, or a Reject (unknown client order id) if the
  order is not resting.
- **Replace.** A cancel of the resting order followed by a new order with a new client order id,
  at the new price and quantity, on the same side; the new order loses time priority. If the new
  order would be rejected, the reject carries the new client order id and the old order stays in
  the book.
- **Kill and resume.** A kill cancels the target's resting orders (a CancelAck each, to the target)
  and answers the sender with a KillState; a resume answers with a KillState. See
  [risk.md](risk.md) for who may send them.
- **Confirm.** The client has stored its reports up to the number given, and the server forgets
  them. Its answer, Confirmed, says up to which report they are gone; it also tells the client that
  its requests up to that one were applied, so it need not keep them to send them again.
- A client order id is never accepted twice, even after its order is gone. The server keeps the
  1,024 largest ids each client has used; an id at or below one it no longer keeps is refused as
  too old, whether it was used or not. A client that counts its ids up is not affected.

## Sessions

- The first message on a connection must be a Logon; anything else ends the connection with
  `LogonRequired`. The heartbeat interval must lie between 100 ms and 60 s.
- Each client numbers its requests 1, 2, 3, …; the server numbers its reports to each client in
  the same way, across connections. A request numbered below the next expected one is a
  duplicate and is ignored; one above it is a gap and ends the session with `SequenceGap`.
- The server keeps every report to a client until the client confirms it. Confirmations are
  numbered requests like any other and are in the log, so every replica and every recovery forgets
  the same reports at the same record.
- A client with 100,000 reports unconfirmed (`GatewayConfig::max_unconfirmed`) can only confirm:
  any other request ends its session with `Unconfirmed` and is not applied, so nothing is lost, and
  it goes on after confirming at its next logon. Its resting orders still trade meanwhile. If its
  unconfirmed reports reach twice that number, the oldest are forgotten.
- A logon that asks for a forgotten report is refused with `ReportsForgotten` and the number of the
  oldest report there is, from which the client may log on; it knows how many it has missed.
- The clients in `client` and `follow` confirm by themselves, every 1,000 reports, those that
  earlier calls returned. A program that has to store its reports first switches that off
  (`confirm_every(0)`) and confirms itself.
- On logon, a client gives the number of
  the last report it received, and the server sends again every report after it before anything
  new. The LogonAck tells the client which request number the server expects next, so the client
  sends again every request it had not seen confirmed; requests already applied are not applied
  twice.
- A logon is refused with `BadLogon` if the client's next number is below what the server has
  already applied, or if it claims a report the server never sent; a second logon for a client
  that is still connected is refused with `AlreadyLoggedOn`.
- The server sends a Heartbeat when it has sent nothing for one interval and ends a session with
  `Timeout` when it has received nothing for two.

## Market-data feed

With `--feed ADDR` (also a loopback address only) the server publishes the book's changes to any
number of subscribers on a second port, in the same framing. The feed carries no client ids or
order ids: only trades and the total quantity at each price level.

```bash
cd engine
cargo run --release -p sentinel-gateway --bin sentinel-gateway -- --bind 127.0.0.1:7001 --feed 127.0.0.1:7002
```

| Type | Name | Body (bytes) | Fields |
|---|---|---|---|
| 0xA1 | Trade | 33 | sequence u64, price i64, quantity u64, aggressor side u8, match id u64 |
| 0xA2 | Level | 25 | sequence u64, side u8, price i64, total quantity at the price u64 (0: the level is empty) |
| 0xA3 | Heartbeat | 8 | last sequence number published u64 |
| 0xA4 | SnapshotStart | 12 | as of sequence u64, number of levels u32 |
| 0xA5 | SnapshotLevel | 29 | as of sequence u64, index u32, side u8, price i64, quantity u64 |
| 0x21 | RequestSnapshot | 0 | (subscriber to server) |
| 0x22 | RequestRetransmit | 16 | from u64, to u64 (subscriber to server) |

- **Publishing.** After each request the core applies, it sends one Trade per trade and one Level
  for each price level whose total changed, numbered 1, 2, 3, … across the feed. A level's total
  is read from the book after the request, so several changes to one level within a request give
  one message. The server sends a Heartbeat every 50 ms by default.
- **Recovery.** The server keeps the last 4,096 messages. A subscriber that sees a sequence number
  above the next one it expects, or a heartbeat that says more was published, has a gap: it keeps
  the later messages and asks for the missing range. The server answers with those messages if it
  still holds them, otherwise with a snapshot of every level, numbered as of the last message
  published. A subscriber asks again after 50 ms without an answer, and asks for a snapshot after
  three unanswered requests or when it holds more than 10,000 messages ahead of a gap, of which it
  keeps the newest. It puts together at most 8 snapshots at a time. Duplicates
  are ignored; snapshot levels carry their index, so a snapshot is complete when all its levels
  have arrived in any order, and one older than the subscriber's book is ignored.
- **Fan-out.** Each subscriber has its own writer thread and a bounded queue (4,096 batches by
  default). When a subscriber's queue is full, the batch is dropped for that subscriber only, and
  it recovers as above; the core never waits for a subscriber. Answers to a subscriber's requests
  wait in a queue of their own, which is written first and drops nothing, so a subscriber can
  recover while orders keep coming; one that leaves 64 answers unread is disconnected.
- `sentinel_gateway::feed` holds the publisher and the subscriber's book rebuild as state machines
  without input or output; `client::FeedSubscriber` connects one to a socket.
- Trades missed in a gap that is closed by a snapshot are not sent again; the levels are.

## Limits

- The server refuses to bind an address that is not a loopback address, and accepts at most 64
  connections by default, and at most 64 feed subscribers; further connections are closed at once.
- A subscriber too slow for the load falls behind again and again: it recovers under load, but
  is in step only part of the time (measured in [observability.md](observability.md#feed-recovery-under-load)).
  There is no authentication on the feed either.
- A client that reads its reports too slowly is disconnected and gets the rest
  at its next logon ([fuzzing.md](fuzzing.md#clients-that-send-too-much-or-read-too-little)). Without a log directory a restart loses every session and
  the book; with one (`--wal`), every applied request is logged before its reports are sent and
  the state is recovered at start ([durability.md](durability.md)). Per-client limits and the kill
  switch are in [risk.md](risk.md); they are off by default, and the rate is counted in requests,
  not seconds.
- There is no authentication: any local process can log on as any client id, the operator's
  included.
- Latency through the gateway was measured on one laptop over loopback only
  ([observability.md](observability.md#latency-objectives)).

## Tests

Run with `cargo test -p sentinel-gateway`.

- `tests/protocol.rs`: every message encodes and decodes to itself (2,000 random cases per
  direction), random bytes never make the decoder panic, a stream cut into random pieces gives the
  same messages, each malformed case gives its error, and the byte layout of one frame of each
  kind is fixed.
- `tests/sessions.rs`: the session rules above, driven with byte strings and chosen times, and the
  reports each request produces, written out by hand.
- `tests/tcp.rs`: four clients send 400 seeded random orders, cancels and replaces each,
  concurrently, over 127.0.0.1; every report each client receives equals what an order book fed
  the same requests in the order the server applied them produces, using id bookkeeping written
  separately in the test. Reconnecting replays missed fills and resends a lost request once; a
  sequence gap ends the session; non-loopback addresses are refused; connections above the limit
  are closed.
- `tests/feed.rs`: feed messages round-trip and keep their byte layouts; recovery cases written
  out by hand (duplicates, a gap closed by retransmission, a tail gap found by a heartbeat,
  repeated requests then a snapshot, snapshots out of order, stale or incomplete); and 20 seeded
  runs in which eight subscribers read through channels that drop, duplicate and delay messages
  in both directions, each ending with every subscriber's book equal to the engine's.
- `tests/feed_tcp.rs`: eight subscribers over 127.0.0.1 with queues small enough to overflow end
  with the engine's book; a subscriber that never reads holds up neither the order clients nor
  the others; the server's heartbeats carry the last sequence number; non-loopback feed addresses
  are refused; a malformed request closes the subscriber.
