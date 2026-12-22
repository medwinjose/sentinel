# A fault-tolerant scheduler for the experiments

Parameter fits, benchmarks and confirmatory experiments are hundreds of seeded runs. A process
pool runs them and loses everything when it dies. The scheduler runs the same jobs from a table
that is replicated like the exchange's order log: a worker, the leading node or the program that
asked for the jobs may stop at any moment, and the work goes on. It can also give jobs to two
workers and find out one that returns wrong results.

Nodes and workers are processes on one machine, on loopback ports. The scheduler has not run on
several machines, and could not without authentication, which it does not have.

The code is in `engine/crates/jobs`, with a Python interface in
`analysis/sentinel_analysis/scheduler.py`.

## How it works

- **One log, two machines.** The replicated sequencer ([consensus.md](consensus.md)) orders
  requests, holds each answer until a majority has the record, replays reports to a client that
  comes back, and elects a new leader when the old one stops. It now runs any deterministic state
  machine (`sentinel_gateway::machine`). The exchange is one, the job table (`table.rs`) another.
- **Jobs.** A job is the SHA-256 of a description (a program, its arguments, its environment),
  what it needs (processors, GPUs, memory), how many workers must agree on its result, and how
  often it may be tried. The log carries hashes only; descriptions and results are files named by
  their hash in a folder every process shares, checked on every read.
- **Placement.** After every request the table gives waiting jobs, in the order they were
  submitted, to the worker with the most free processors among those with room, and never the same
  job twice to one worker. A job that does not fit does not hold up a smaller one behind it.
- **Leases without a clock.** The log has no time, so that every node decides alike. The program
  that owns the jobs (the driver) sends a *sweep* every lease time. A worker that has sent nothing
  since the sweep before loses its leases, and its jobs go elsewhere. That happens after one to two
  lease times (5 s each by default). Losing a lease by mistake is harmless: the job runs again, and
  a result for a lease the worker no longer holds is refused.
- **Accepted once.** A job is settled when enough different workers gave the same hash. Later
  results count for nothing.
- **Workers that return wrong results.** When two workers disagree, a third runs the job. Those
  outvoted are excluded: they get no more work, and every accepted result that rests on their word
  alone is taken back and computed again. Three different results for one job mean that it does not
  repeat exactly; it is given up and nobody is blamed. Workers are not told which jobs are
  repeated.
- **Going on from a checkpoint.** A lease has a folder of its own. When a job is lost with its
  worker, the next lease starts with a copy of the `checkpoint` folder the lost one left. A failed
  job starts from nothing, since its checkpoint may be why it failed, and so does a repeated job,
  since a wrong checkpoint would spoil the comparison.
- **A driver that comes back** under the same number with the same jobs is sent every report again
  and goes on where it stopped.
- **Workers run only what they were told to allow** (`--allow name=path`), because any local
  process can submit jobs. Every job runs under a small guard process, so that a killed worker
  takes its jobs with it.

## Running it

From `engine/`, after `cargo build --release -p sentinel-jobs`, `sentinel-jobs local` starts nodes
and workers, runs a file of jobs and stops them; `node`, `worker` and `run` start the parts one by
one. The options are at the top of `engine/crates/jobs/src/bin/sentinel-jobs.rs`.

From Python, with functions whose arguments JSON can hold:

```python
from sentinel_analysis.scheduler import Scheduler

s = Scheduler("work", workers=4, repeat=0.1)
s.map("math:hypot", [[3, 4], [5, 12]])  # [5.0, 13.0]
```

`repeat` is the share of jobs, drawn at random, that two workers must agree on.

## How it is checked

**In simulation.** `jobs_campaign` runs nodes, five workers and two drivers on one thread with a
simulated clock, network and disk. Leaders and followers crash and restart, links split, messages
are lost, repeated and reordered, workers crash or stall for longer than their lease, and the
drivers restart. An auditor written apart from the table follows the committed requests and
reports and checks every rule above; at the end every job must have its right result, and every
node the same state.

| Nodes | Runs | Jobs | Leader crashes | Worker crashes | Workers given up for silence | Runs with a broken rule |
|---|---|---|---|---|---|---|
| 3 | 400 | 48,000 | 1,182 | 2,380 | 1,456 | 0 |
| 5 | 200 | 24,000 | 582 | 1,162 | 689 | 0 |

Half of the runs sync every record and half every 16; each was run twice and gave the same history,
and the output is byte-identical on Windows and Linux.
In half of the runs one of the five workers returns wrong results, and one in five jobs is
repeated. All 300 such workers were excluded, no honest one was, 1,456 results were taken back, and
no wrong result was left. In ten times as many further runs (6,000) no rule was broken either, but
in 4 of the 3,000 with a wrong worker none of its jobs happened to be compared, and 37 wrong results
stood. Without repeats, wrong results always stand: 2,524 of 12,000 in 100 runs. With a share *p* of
the jobs repeated, a worker that is always wrong passes *n* jobs unnoticed with probability
(1 − *p*)^*n*.

```bash
cargo run --release -p sentinel-jobs --bin jobs_campaign -- --seeds 1101..1200 --liars 1 --twice
```

**With processes.** Tests start real nodes, workers and drivers. One kills a worker, then the
leader, then the driver, starts them again and compares every result with one computed in the test;
others check that a worker that returns wrong results is found out, that jobs end with their
worker, and that a program not on the list does not run.

**On real work.**

- One evaluation of the simulated-moments fit
  ([stylised-facts.md](stylised-facts.md#the-agent-model-fitted-by-simulated-moments)), 384
  simulation runs in 48 jobs on four workers. A worker, the leader's process and the driver were
  killed on the way. The 384 results equal those of the fit's own process pool bit for bit.
- Training the FI-2010 sequence network ([fi2010-benchmark.md](fi2010-benchmark.md)) for one fold
  and horizon on the laptop's GPU. Its worker was killed twice, after epoch 4 of the selection and
  after epoch 2 of the final fit; each time another worker went on from the checkpoint. The
  predictions, losses and scores equal those of the earlier uninterrupted run exactly.

**Planted bugs.** Of 38 bugs planted in the table, the worker, the driver, the session, the files
and the processes, 35 made a test fail at once. Three needed a further test each: a gap in the
numbered reports, an old "nothing is open" believed too long, and a leader named by a node but not
followed (slower, never wrong).

## What it costs

Wall time of the same jobs, eight at a time, median of five runs in rotating order on one laptop
(i5-12450HX, Windows 11), nodes included:

| Jobs | Process pool | A process per job, by hand | Scheduler, every record synced | Scheduler, every 16 |
|---|---|---|---|---|
| 48 parts of a fit, about 11 s each | 49.3 s | 68.4 s | 72.1 s | 72.5 s |
| 400 that do almost nothing | | 2.1 s | 8.8 s | 7.4 s |

For real jobs the scheduler takes about 5 % longer than the same processes started by hand, and
46 % longer than the process pool. Most of the difference to the pool is Python starting anew for
every job, which larger jobs make smaller. Per job it costs about 17 ms, start and stop of the
cluster included. Work made of many jobs of a few milliseconds belongs in one process.

`python -m sentinel_analysis.scheduler compare --work DIR` repeats the measurement; the times of
every run are in [evidence/scheduler-overhead.json](evidence/scheduler-overhead.json).

## Limits

- **Jobs must repeat exactly.** One that does not is given up when it is repeated, and is not
  noticed when it is not.
- Two workers that return the *same* wrong result for a job both run win its vote, and an honest
  third would be excluded. The workers are assumed not to conspire.
- Only the job's result is compared. A worker that returns right results slowly, or refuses work,
  is not excluded.
- The nodes are trusted: they may stop, not lie ([consensus.md](consensus.md)). Nothing is
  authenticated or encrypted.
- A job that must not run twice at the same time is not safe here: a worker cut off from the
  cluster runs on until it hears that its lease is gone.
- A checkpoint of several files may be copied from the middle of an update. Keep it in one file
  that is replaced in one step, as the network's training does.
- The table keeps every job for good, and nothing in the shared folder is deleted except the
  folders of leases that ended with a result.
- Memory and GPU needs are bookkeeping: nothing stops a job from using more than it asked for.
