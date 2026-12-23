# The whole exchange with one command

```bash
cd engine && cargo run --release -p sentinel-cluster
```

This starts every part of the exchange as a process of its own on one machine, lets the
simulation's agents trade on it, kills nodes and corrupts a replica on the way, and checks the
outcome. It prints one line per check and ends with exit code 0 only if all twelve hold. It needs
no container, no configuration and no network beyond 127.0.0.1, and takes about 15 to 30 s on
Linux and 25 to 55 s on Windows (one laptop, after the build). CI runs it on every push.

## The processes

```mermaid
flowchart LR
  T[trader: seed book and 4 agents] -- "orders, one session each" --> L[node: leader]
  L -- reports --> T
  L <--> F1[node]
  L <--> F2[node]
  F1 -- committed log --> O[observer]
  O -- "market-data feed, one subscription each" --> T
  O -- records --> R1[replica 1]
  O -- records --> R2[replica 2, wrong once]
  O -- records --> R3[replica 3]
```

- **Three nodes** of the replicated sequencer ([consensus.md](consensus.md)), each with its
  write-ahead log, synced on every batch, and a metrics endpoint
  ([observability.md](observability.md)).
- **An observer** that follows the committed log from any one node. It publishes the market-data
  feed made from it and sends it to the replicas, whose states it compares every 100 records
  ([replication.md](replication.md)).
- **Three replicas** of the exchange. The second applies one record wrongly.
- **A trader**: the noise trader, the informed trader, the spoofer and the market maker, and the
  seed book they start from. Each has its own session with the cluster and its own subscription to
  the feed, and decides on the book it has built from them ([network-clients.md](network-clients.md)).

**Following the log.** A node can serve its committed log on one more port (`gateway::tail`): a
follower names the first record it wants and is sent every committed record from there on. When its
node goes away it continues at another, after the last record it has. A node that does not lead
learns that a record is committed with the leader's next message, so the feed can be one heartbeat
(5 ms here) late.

**Agents on a real exchange.** The trader also keeps a gateway of its own, which tells it how many
reports and feed messages each request must cause; it waits until they have all come. What the
agents act on is what came over the network, and each message is compared with what it should be.
Requests go one at a time, so the outcome can be compared with a run without a network.

## A second scenario: a member that lies

`cargo run --release -p sentinel-cluster -- byzantine` starts four replicas of the ordering that
tolerates lying members and four clients. One replica lies, a correct one is killed and started
again, and the outcome is checked ([bft.md](bft.md#over-a-network)). It takes about 5 s; CI runs it
for four of the eight ways to lie.

## The scenario

With the default 1,000 events (about 2,900 requests):

1. The nodes elect a leader; the other processes connect and the agents trade.
2. After a fifth of the requests, replica 2 applies one record with a wrong quantity or order id.
3. After a third, the leader's process is killed. The clients find the new leader and send again
   what it has not applied. At half, the node is started again on its old log.
4. After two thirds, the node the observer follows is killed, and started again after five sixths.
5. The agents finish, every node reaches the same last record, and everything is stopped.

## The checks

| Check | Compared with |
|---|---|
| The agents' result, every field | the same seed run in one process without a network |
| Every report and feed message; nothing extra after the last | the trader's own gateway |
| Every request is in the log once, in each client's order | the count of requests sent |
| The three nodes' logs are equal | their files, read after the end |
| Trading went on under a later leader after the kill | the terms in the log |
| The observer went on at another node | its lost connections |
| Each node's metrics give the number of committed records | the log |
| The wrong replica is found at the first comparison after its fault, and no other | the log applied with the same fault |
| It is rebuilt from the others | |
| The replicas agree at every comparison | the state the log gives there |
| Every replica ends in the right state | the log applied from the start |
| Every book built from the feed is the exchange's | the log applied from the start |

It passed 20 of 20 runs on Windows, four at a time, and 10 of 10 on Linux, each with another seed.
`--seed`, `--events` and `--dir` (where to keep the files) change a run; 3,000 events also passed
on both.

**Do the checks notice?** Eighteen faults were planted, one at a time: in the feed, the session, the
followed log, the monitor, the metrics, the observer, the agents and the script itself. Fifteen
made the command fail. The other three were repaired by the system and left nothing to see: a feed
message lost on the way is asked for again, a gap in the followed log is fetched again, and a node
that comes back without its log gets it from the leader.

## Limits

- One machine: all processes share its disk and processor, and none of the ports leaves it.
- **The wrong replica is outside the agreement.** The nodes that order the requests may stop, not
  lie; a copy that lies is found by comparing states. In the second scenario the members
  themselves may lie, but no agents, feed or metrics run there.
- One request at a time, so this says nothing about throughput or about requests that race; those
  are in the measurements and fault campaigns of [consensus.md](consensus.md).
- The nodes take no snapshots here, so that the whole log can be read at the end. A follower that
  asks for a record already dropped after a snapshot is refused.
- The kills are of processes. The machine's power does not fail, so what the operating system had
  not written yet is not lost; the simulated crashes in [durability.md](durability.md) cover that.
- The observer itself is not replicated.
