# Hostile input

What happens when a peer, a file or a client is broken or malicious: which parsers are fuzzed,
what that found, and what the network code does with a client that sends too much or reads too
little. Everything here listens on loopback addresses only and has no authentication
([SECURITY.md](../SECURITY.md)).

## Fuzz targets

The targets are in `engine/fuzz` (cargo-fuzz, libFuzzer with the address sanitizer and overflow
checks). Each builds structured input as well as raw bytes, so that it gets past checksums and
sequence numbers, and checks properties besides "does not crash".

| Target | What it drives | What it checks |
|---|---|---|
| `messages` | A byte stream, cut in different ways, through the frame buffer and the four message decoders | The frames do not depend on the cuts, at most one incomplete frame is held, and a message that decodes encodes to the same bytes |
| `gateway` | Up to 400 steps of connecting, logging on, requests, wrong numbers, raw bytes, clock steps and restarts from the encoded state, with and without risk limits | Each client's reports are consecutive, the book is not crossed at rest, positions and sizes stay inside the limits, and afterwards the gateway serves a new client |
| `feed_client` | A feed client: any messages at all, or a real publisher through a channel that drops, repeats and reorders | What it holds stays inside its limits; behind an honest publisher it ends in step with the same book |
| `log_files` | Recovery from log segments and snapshots, valid and damaged | Accepted records have no gap; what recovers takes a new record and recovers again to the same state |
| `state` | The decoder of the gateway's state: a valid state with changed bytes, or any bytes | An accepted state encodes to the same bytes and the gateway built from it works |
| `replica` | Replication and consensus frames with right checksums into the decoders and a replica | Messages encode to the same bytes; the hash a replica reports after installing a state is that state's |
| `http` | A request head into the metrics endpoint | One complete, well-formed response, and a page only for a `GET` of a known path |
| `ordering` | Messages, proofs, memories and log files of the Byzantine-tolerant ordering, into a new replica and into one that has executed 40 requests, as they come and signed by the replica they name | What decodes encodes to the same bytes; a replica never goes back and can go on from what it has on disk; one that remembers signatures says the same as one that does not; a record written after a damaged end is read again |

They need Linux and a nightly toolchain; from `engine/fuzz`:

```
cargo +nightly fuzz run --fuzz-dir . messages -- -max_total_time=600
```

A crash is saved under `artifacts/<target>/`, and passing that file in place of the time limit
runs it again. The corpus is not committed. The build on CI checks that the targets compile; it
does not fuzz.

## What was found

On the code as it was, four of the first seven targets failed within 8,000 runs, in under two minutes.
A fifth defect needed a longer run. Some of the rest came from reading the code around the parsers.

| Found by | Defect | Now |
|---|---|---|
| `feed_client` | A message, heartbeat or snapshot numbered 2⁶⁴ − 1 overflowed the client's next number | Numbers 0 and 2⁶⁴ − 1 are counted as invalid and ignored |
| `log_files` | The same in a log segment and in a segment's name | The largest record number is 2⁶⁴ − 2, checked when reading and when appending |
| `replica` | The same in a replica that installs a state under that number | Refused, as are consensus messages with that number |
| `state` | A state with its resting orders out of priority order was accepted, so one state had two encodings, and with them two hashes in the check between replicas | A state must encode to the bytes it came from; counters and positions have a limit, and no order may be newer than the state |
| `log_files` and `replica`, in the long campaign | The risk check added the best bid and ask in 64 bits. Any client could overflow it with a bid and an ask above about 4.6 × 10¹⁸ ticks and one more order: a debug build stopped, a release build compared the price collar with a wrong midpoint | Added in 128 bits |
| `ordering`, in a later campaign | A state of the Byzantine-tolerant ordering was accepted with its table of replies out of order or with an entry twice, so one state had several encodings. No replica could be misled by it: a state is installed only under a digest that 2f + 1 replicas signed | A state must encode to the bytes it came from |
| Reading, before the run | A feed client held messages ahead of a gap, unfinished snapshots and recovery times without a limit | 10,000 messages, 8 snapshots with 1,000,000 levels between them (a book with more levels cannot be taken over by snapshot), 65,536 times |
| Reading, before the run | The queue in front of the core had no limit | 64 pieces of at most 4 KiB per connection |
| Reading, after it | The core wrote to clients itself. A client that never read its reports stopped a cluster's leader for good, and a single gateway for up to a second at a time | One writer thread per client (below) |
| Reading, after it | A cluster node kept a handle of every connection it had ever accepted, and accepted any number | Forgotten when closed; 64 clients at once |

The last two cannot be found by these targets, which use no sockets.

## Clients that send too much or read too little

- **Input.** Each connection has 64 slots, one for each read of at most 4 KiB that waits for the
  core, in a cluster for the commit of what it holds. Its reader waits for a free slot before it
  reads, so what a client sends beyond that stays in its own socket. Feed requests are limited in the same way, 64 per subscriber.
- **Output.** The core adds reports to a queue per client, and a thread per client writes them.
  While more than 256 KiB wait, nothing more is read from that client. A client is closed when a
  write moves nothing for one second, when more than 256 KiB have waited for ten seconds, or
  when 16 MiB wait. What waits is still written, for up to five seconds, so a client that missed
  more than 16 MiB gets the rest at its next logon.
- **What remains.** A client next to a flooding one is served, but behind up to 64 pieces of the
  other's input: with many flooding clients or a slow disk its answers take long, and a heartbeat
  interval of a second can run out. A node accepts any number of connections on the port for its peers.
- **Elections under a flood.** Enough input used to load the nodes of a cluster so much that they
  elected a new leader, which closes every client's connection: in 14 of 60 runs with the log
  synced on the protocol thread, in 10 of 14 with an unoptimised build on 2 processors, and, under
  a flood of orders that are cancelled later, in 3 of 3 with a release build on 12. Three things
  held up the protocol thread: encoding a snapshot of the growing state, writing to the log while
  the disk flushed other files, and requests that waited for their commit by the million. Since
  the snapshot is built from a second copy, the log is written by the thread that syncs it, and a
  slot is held until its requests are committed, none of 60 such runs had an election
  ([consensus.md](consensus.md#measurements)).
- **Cost.** On one laptop, alternating with the previous version, the cluster of 3 nodes answered
  5 to 8 % more requests per second with every record synced (13,700 to 13,900 against 12,000 to
  12,900), and the median time to an answer at 200 requests per second rose by 0.25 ms (1.9 to
  2.15 ms), the price of handing reports to another thread.

## Checks

`engine/crates/gateway/tests/hostile_input.rs` holds a test for each defect in the ordinary
suite, `outbox` and `intake` have unit tests, and `tests/consensus_tcp.rs` runs a client that
never reads against a cluster's leader; on the previous code that test fails with no answer to
the next client's order. Each of 43 bugs planted one at a time in the
limits, the queues and the network runners made a test fail.

A target that has never failed proves little, so 16 bugs were planted for the targets, 1 to 5
each. Twelve were found from an empty corpus within ten minutes. The other four showed that a
target could not see them: nearly all its invalid logons were refused for another reason, one
limit hid another, and nothing checked the applied request numbers or that a feed client's
position never goes back. With that corrected, each was found within about two minutes.

The targets then ran on the final code for 61 minutes each, one process per target, on one laptop
under Linux (WSL2):

| Target | Runs | Edges covered | Inputs kept |
|---|---|---|---|
| `messages` | 74,026,370 | 581 | 251 |
| `gateway` | 2,789,231 | 2,700 | 2,325 |
| `feed_client` | 7,816,943 | 2,756 | 2,598 |
| `log_files` | 5,429,480 | 3,292 | 2,500 |
| `state` | 7,195,646 | 1,792 | 470 |
| `replica` | 2,088,313 | 3,225 | 2,733 |
| `http` | 176,677,472 | 168 | 38 |
| `ordering` | 9,590,274 | 7,336 | 973 |

None failed. `ordering` was written later, with the network version of the ordering
([bft.md](bft.md)). In its first form it found two of four bugs planted for it: its replica had
executed nothing, so the code for replicas that lag behind was out of reach. Extended by a replica with
a history it found all four, the slowest after 52 seconds. The figures above are those of its present
form, with a second replica that remembers signatures.

A later campaign of `ordering`, built without the address sanitizer, found the second encoding of a
state after about 13.5 million runs, more than the hour in the table had made. On the corrected code
it ran again for 61 minutes, built the same way: 35,200,228 runs, none failed.

Of the functions of the parsing modules that the first seven targets' programs contain, the kept
inputs reach all but the ones that print values for debugging and, in the targets without
connections, one that sends to a connection and one that reads a report's reason code. Fuzzing for an
hour shows that these inputs do no harm, not that none does: the overflow in the risk check needed 0.4 and 0.9 million runs of the
two targets that found it, and the short first runs had missed it.
