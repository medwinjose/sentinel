# Durability: write-ahead log, snapshots and recovery

The order-entry gateway (`engine/crates/gateway`) can keep its state on disk. With a log
directory, every request the matching core applies is appended to a write-ahead log before any
output of that request is sent, snapshots of the state are written from time to time, and at
start the state is rebuilt from the newest valid snapshot and the records after it.

From `engine/`:

```
cargo run --release -p sentinel-gateway --bin sentinel-gateway -- --wal ./wal --fsync always
```

Options: `--wal DIR` turns the log on; `--fsync always | every:N | never` sets the sync policy
(default `always`); `--snapshot-every N` sets the number of records between snapshots (default
100,000; 0 turns automatic snapshots off). Without `--wal` the state is held in memory only.

## What is logged

Each record is one request the core applied: the client id and the request as it arrived, with
the client's own request number. The position in the log is the global sequence number, from 1.
Logons, heartbeats, duplicate requests and malformed frames change no matching state and are not
logged. Reports are not logged either: the core is deterministic, so applying the same requests in
the same order produces the same reports, which recovery uses to rebuild each client's report
journal.

The server's core thread handles one event at a time (for example, one TCP read that may hold
several requests). It appends the requests that event applied as one batch, syncs as the policy
says, and only then sends that event's outputs: acknowledgements, fills and market-data messages.
Under `always`, no report leaves the server before the request that caused it is on stable
storage, and one sync covers the whole batch (group commit). If the log cannot be written, the
core stops without sending the batch's outputs, and `Server::shutdown` returns the error.

## Sync policies and what survives a crash

| Policy | When the log is synced | A process crash loses | A power loss or OS crash loses |
| --- | --- | --- | --- |
| `always` | after every batch | nothing acknowledged | nothing acknowledged |
| `every:N` | once N records are unsynced | nothing acknowledged | at most N − 1 acknowledged records |
| `never` | never explicitly | nothing acknowledged | whatever the OS had not written back |

Under every policy the bytes are handed to the operating system (one `write` per batch) before any
output is sent, so a crash of the process alone loses nothing that was acknowledged. A full segment
is synced before the next one starts, and the log is synced before a snapshot is written, under
every policy. The guarantees assume that the storage device honours a flush (`fsync` on Linux,
`FlushFileBuffers` on Windows). On Linux the directory is synced after a file is created or
renamed; on Windows the standard library cannot open a directory to sync it, so the creation of a
new segment or snapshot relies on the file system's own metadata journal.

## File format

All integers are little-endian. CRC-32 is the IEEE polynomial (reflected 0xEDB88320).

**Segments** `wal-<first sequence number, 20 digits>.log`: a 16-byte header (magic `SNTLWAL2`, the
sequence number of the segment's first record as u64), then records. A new segment starts when the
current one reaches 64 MiB.

**Records**: a 20-byte header, then the payload.

| Bytes | Field |
| --- | --- |
| 0–3 | payload length, u32 |
| 4–11 | sequence number, u64 |
| 12–15 | CRC-32 of bytes 0–11 |
| 16–19 | CRC-32 of the payload |
| 20– | payload: the term in which the record was created (u64; 0 for a single gateway), the client id (u32), then the request frame's content as the protocol encodes it (version, type, body with the client's request number), without its length prefix |

A payload with client id 0 and no request frame is a no-op: it changes no state. A replicated
leader writes one as the first record of its term, which commits the records of earlier terms. The
writer can also remove every record after a given one (`Wal::truncate_after`, for records a
replicated log must replace), remove whole segments whose records a snapshot covers
(`Wal::remove_through`), and restart an empty log at a given number (`Wal::reset`); each leaves the
segments durable.

**Snapshots** `snap-<sequence number, 20 digits>.bin`: magic `SNTLSNP2`, the sequence number of the
last record the snapshot covers (u64), the payload length (u64), the payload's CRC-32 (u32), then
the payload. The payload is a canonical encoding of the gateway's state: the order and match id
counters and the logical clock; every resting order in priority order (bids from the best price,
then asks; id, client, client order id, side, price, remaining quantity, timestamp); every client
order id ever used, in ascending order; the risk state (the request counter, the last trade
price and, per client with anything to remember, its position, kill mark and rate entries;
[risk.md](risk.md)); and for each client with any request or report, its next
expected request number and its report journal. A snapshot is written to a temporary file,
synced and renamed. The two newest snapshots are kept.

## Recovery

1. Take the newest snapshot whose header and checksum hold and whose state decodes; a newer one
   that does not is skipped and reported. With no usable snapshot, start from an empty state.
2. Read every segment in order, checking every record from the first, and apply each record after
   the snapshot's sequence number through the gateway, as if its client had sent it.
3. Continue appending after the last whole record.

A torn tail is what a crash during an append leaves, and is cut off and reported. A torn tail is
the last segment ending inside its header, inside a record header, inside a payload whose header
checksum holds, or with zero bytes only from a record's start to the end of the file. Anything else
is an error that names the file and byte offset, and nothing is applied:

- a header or payload checksum that fails on complete bytes, including in the last record;
- a sequence number out of order, or a segment that does not start where the previous one ended;
- a missing segment, or a log that does not start at record 1 (a replicated node's log may start
  later, after records a snapshot covers: `wal::scan_any`);
- a log that ends before the snapshot's sequence number;
- a request whose client request number is not the next one for its session.

Under the model in which a crash leaves a prefix of what was appended, a complete record was
written whole. So a checksum failure on complete bytes is treated as corruption rather than as a
torn write, and an acknowledged record is never dropped silently.

The resting orders are restored by entering them again in priority order. Since they rested
together they cannot cross; a trade during the restore means corrupt input, and recovery fails.

## How it is checked

`cargo test -p sentinel-gateway --test durability` (20 tests). All file access goes through a
`Storage` trait with two implementations: files in a directory, and files in memory that record
how many of their bytes are durable and can build the files a crash would leave.

- **Torn writes.** A log of 300 records in 5 segments is cut at each of its 17,084 byte offsets in
  turn (earlier segments whole, later ones absent). Each time, recovery succeeds, reports a torn
  tail exactly when the cut is not at a record boundary, recovers exactly the records lying wholly
  before the cut, and rebuilds the state of a gateway fed those requests. Appending after recovery
  continues the sequence. The same is done on real files, at each of the 510 offsets of a log's
  last segment, and with zero-filled tails of 1 to 100 bytes.
- **Corruption.** One bit is flipped at each of the 8,508 byte positions of a 150-record log in
  5 segments, one position at a time. Every flip is an error that names the file. A missing first
  or middle segment, a skipped sequence number, a wrong client request number, and a log shorter
  than the snapshot are each an error. A corrupt newest snapshot falls back to the older one, two
  corrupt snapshots fall back to the log from its start, and with neither the recovery fails.
- **Crashes.** The test runs 20 seeds of 2,000 requests from 4 clients, under each policy
  (`always`, `every:16`, `never`), with snapshots every 150 to 400 records. Each run is cut at a
  seeded point and three crash images are built: everything written (a process crash), only the
  synced bytes, and the synced bytes plus a seeded part of the rest (a power loss). In every case
  the recovered state equals that of a gateway fed the first m requests, where m is the number
  recovered. Under `always`, no acknowledged request was lost in any of the 60 crash images.
  Under `every:16`, at most 15 were lost. In the process-crash images no request was lost under
  any policy. After a process crash, the recovered gateway and the live one, given the remaining
  requests, end in the same state.
- **Server.** Three clients send 140 requests to a server over 127.0.0.1. A copy of the log
  directory, taken while the server runs, recovers every acknowledged request and the same book.
  A new server on the same directory starts in that state. A client that had disconnected
  receives the 17 reports it missed and continues with its next request number. When the log
  cannot be written, the client receives no acknowledgement and the server stops with an error.
- **Replacing and compacting.** A log is truncated after each of its records in turn and keeps
  exactly the records before, durably; compaction removes only whole segments a snapshot covers;
  a reset log starts at the number given; a record with the wrong number is not appended.
- Each of 9 bugs planted in the checksum checks, the sequence check, the torn-tail rule, the
  snapshot checksum, the sync under `always`, the replay start after a snapshot, the snapshot's
  set of used ids, and the order of logging and sending made a test fail.

## Throughput

`wal_throughput` appends 20,000 new-order records (59 bytes each) to a fresh log in batches of 1 or
16 records, commits after each batch, and reads the log back to check it. Release build, 5 runs per
setting, one laptop (Intel i5-12450HX, NVMe SSD). On Windows 11 the log was on NTFS; on Linux
(WSL2, kernel 6.6) it was on the WSL ext4 virtual disk, whose flushes pass through the virtual
machine. Medians over the 5 runs, with the range in brackets:

| Policy | Batch | Windows, records/s | Linux (WSL2), records/s |
| --- | --- | --- | --- |
| `always` | 1 | 485 [337–1,002] | 186 [154–337] |
| `always` | 16 | 15,485 [3,315–16,214] | 7,209 [7,175–7,320] |
| `every:64` | 1 | 46,510 [45,167–48,964] | 28,227 [27,353–28,332] |
| `every:64` | 16 | 60,650 [57,596–61,703] | 27,610 [26,680–28,301] |
| `never` | 1 | 163,552 [135,075–165,864] | 1,215,148 [1,071,576–1,225,170] |
| `never` | 16 | 552,125 [474,708–630,477] | 2,135,212 [1,802,054–2,249,044] |

A commit under `always`, nearly all of it the sync (the same commit under `never` took a median
of 5 to 15 µs on Windows), took a median of 0.93 to 1.12 ms on Windows and 2.07 to 2.43 ms under
WSL2. Its 99th percentile ranged from 1.6 to 60 ms on Windows and from 3.5 to 97 ms under WSL2,
with stalls of up to 0.6 s in some runs. Batching is what makes `always` usable: at
16 records per sync it was about 30 to 40 times faster than at one. The figures measure the log
alone, not the gateway.

From `engine/`:

```
cargo build --release -p sentinel-gateway --bin wal_throughput
./target/release/wal_throughput --dir <empty or new directory> --policy always --batch 16 --records 20000
```

## Limits

- A single gateway does not compact its log: the log grows without bound, and recovery reads it
  from the first record. Nodes of the replicated sequencer compact theirs after a snapshot
  (docs/consensus.md).
- A snapshot holds every report journal and every used client order id, so it grows with the
  history. It is written by the core thread, which does nothing else meanwhile.
- The market-data feed's state is not recovered: a restart closes every connection, and feed
  subscribers start again with a snapshot. The gateway's counters are not recovered.
- The log files are neither encrypted nor authenticated against deliberate change. The checksums
  detect accidental corruption only.
- Recovery is strict: a checksum failure in the last complete record stops the start, even when
  the record was never acknowledged (for example after a power loss under `never`, if the device
  wrote pages out of order). The operator then decides what to remove.
