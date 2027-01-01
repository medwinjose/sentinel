# Which check finds which bug

One fixed set of planted bugs, run against every check of the exchange with a fixed amount of time for
each. [testing.md](testing.md) lists what each part is checked with; this page asks what a check sees that
the others do not.

**At least one check caught 180 of the 214 bugs: 139 of the 173 drawn by a script (80 %, 95 % interval 74 to
86 %) and all 41 taken from the specifications.**

- The test suite found almost everything that was found: 135 of the 139. The simulations and the fuzzing
  found 100 of them, four of which passed every test.
- Tests written by hand caught the most, 128 of 173, and 16 that nothing else caught. They were also the
  quickest.
- Comparing every client's history with a separate model found seven bugs (four drawn, three specified)
  that the same simulation missed without it, and missed none that it found.
- Of the 34 bugs that passed everything, seven change nothing and 27 showed a gap. 26 now have a test.

## The bugs

214 bugs were put into one build of the engine, each switched on by its number, so every check meets
exactly the same code.

- **Mechanical: 173.** A script drew them at random from every place in the code where one of its
  operators applies: a comparison moved by one, an equality reversed, "and" exchanged with "or", plus with
  minus, a "1" left out, a condition reversed, always met or never met, a statement left out. There are 30 in each part and
  23 in the matching core, which has no more places that do not overlap. Nobody chose them.
- **Specified: 41.** Every bug that the [TLA+ specifications](formal-verification.md) plant in themselves, by
  hand at the matching place of the code. The model checker reports all of them by construction, so it has
  no column below. Eight tests had been written because of these bugs; the results are also given without
  those tests.

Left out: test code, constants, counters for statistics, the programs' network runners and the clients.
Two places that did not compile were replaced by the next ones drawn.

## The checks

| Check | What it compares the code with | Time |
|---|---|---|
| Examples | a situation and its outcome, written by hand (158 tests) | once |
| Generated input | properties and a separate reference, on random input (32) | once |
| Replay of the model | 400 behaviours exported from the order book's specification | once |
| Simulated clusters in the tests | short seeded runs with faults (23) | once |
| Network | programs talking over loopback (54) | once; a failure counts if it comes again |
| Fault simulation | nodes with each other, and with the same code run alone | 60 s |
| The same with the history check | also every client's history with a separate model of the exchange | 60 s |
| Simulation with a lying replica | correct replicas with each other, eight kinds of lie | 60 s |
| Stop at every write | what a replica signed in an earlier life | 60 s |
| Fuzzing | no crash, one encoding, each target's own rules; from the inputs kept earlier | 60 s for each of 8 targets |

A bug is **caught** by a check that fails, crashes, or passes its limit of time or memory with the bug on. The set, the
budget and what would be reported were fixed before the first bug was switched on. Eight complete runs
without a bug came first, and no check reported anything.

## Results

### Drawn by a script (173)

| Check | Caught | Share | Only this check | Median time |
|---|---|---|---|---|
| examples | 128 | 74% [67%, 80%] | 16 | 0.4 s |
| generated input | 72 | 42% [35%, 49%] | 0 | 0.6 s |
| replay of the model | 20 | 12% [8%, 17%] | 0 | 0.0 s |
| simulated clusters in the tests | 85 | 49% [42%, 57%] | 0 | 18.0 s |
| network | 85 | 49% [42%, 57%] | 0 | 40.8 s |
| fault simulation | 62 | 36% [29%, 43%] | 0 | 0.7 s |
| fault simulation with the history check | 66 | 38% [31%, 46%] | 0 | 0.8 s |
| simulation with a lying replica | 22 | 13% [9%, 19%] | 0 | 1.9 s |
| stop at every write | 31 | 18% [13%, 24%] | 1 | 16.2 s |
| fuzzing | 59 | 34% [27%, 41%] | 2 | 0.1 s |

"Only this check" counts the bugs that no other check caught; the time is the median until the first failure.
Most checks see only some parts, so the shares say what each adds to the whole and not how good it is at its own
part. By part:

| Part | Bugs | Caught | examples | generated | replay | clusters | network | faults | with history | liar | stops | fuzzing |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| matching core | 23 | 23 | 23 | 21 | 20 | 15 | 14 | 11 | 15 | 9 | 6 | 16 |
| sessions and exchange | 30 | 28 | 26 | 25 | 0 | 13 | 19 | 14 | 14 | 1 | 6 | 19 |
| log and snapshots | 30 | 25 | 24 | 15 | 0 | 20 | 19 | 20 | 20 | 0 | 1 | 11 |
| replica comparison | 30 | 21 | 19 | 10 | 0 | 9 | 11 | 4 | 4 | 0 | 0 | 4 |
| crash-tolerant sequencer | 30 | 20 | 18 | 0 | 0 | 11 | 7 | 13 | 13 | 0 | 0 | 0 |
| lie-tolerant ordering | 30 | 22 | 18 | 1 | 0 | 17 | 15 | 0 | 0 | 12 | 18 | 9 |

### From the specifications (41)

| Check | Caught | Share | Only this check | Median time |
|---|---|---|---|---|
| examples | 38 | 93% [81%, 97%] | 12 | 0.4 s |
| generated input | 8 | 20% [10%, 34%] | 0 | 0.4 s |
| replay of the model | 8 | 20% [10%, 34%] | 0 | 0.0 s |
| simulated clusters in the tests | 25 | 61% [46%, 74%] | 0 | 19.7 s |
| network | 11 | 27% [16%, 42%] | 0 | 57.5 s |
| fault simulation | 14 | 34% [22%, 49%] | 0 | 1.5 s |
| fault simulation with the history check | 17 | 41% [28%, 57%] | 0 | 1.3 s |
| simulation with a lying replica | 7 | 17% [9%, 31%] | 0 | 12.2 s |
| stop at every write | 10 | 24% [14%, 39%] | 0 | 22.1 s |
| fuzzing | 7 | 17% [9%, 31%] | 0 | 0.1 s |

| Part | Bugs | Caught | examples | generated | replay | clusters | network | faults | with history | liar | stops | fuzzing |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| matching core | 8 | 8 | 7 | 8 | 8 | 7 | 5 | 4 | 7 | 2 | 1 | 4 |
| crash-tolerant sequencer | 12 | 12 | 11 | 0 | 0 | 8 | 3 | 9 | 9 | 0 | 0 | 0 |
| sessions and exchange | 1 | 1 | 1 | 0 | 0 | 1 | 1 | 1 | 1 | 0 | 0 | 1 |
| replica comparison | 3 | 3 | 3 | 0 | 0 | 1 | 1 | 0 | 0 | 0 | 0 | 0 |
| lie-tolerant ordering | 17 | 17 | 16 | 0 | 0 | 8 | 1 | 0 | 0 | 5 | 9 | 2 |

Without the eight tests that had been written because of these bugs, 33 of the 41 are caught.

One of them, a replica that forgets after a restart what it had accepted, was first copied wrongly: the
replica forgot only its own vote. No check noticed that form. The bug was corrected, built apart and run
through all ten checks alone, and the tables hold that run; the first form now has a test of its own.

### Passed every test, caught by a simulation or by fuzzing (4)

| Bug | Caught by |
|---|---|
| Two length checks when a replica's message is decoded | fuzzing |
| A follower that takes over a state keeps the old records of its log | fault simulation |
| A replica accepts a batch while it is changing the view, or of another view | stop at every write |

## Bugs that no check found

All 34 were drawn by the script. Each was read against the code. The line that the bug had changed was right in
every case; what was missing was a test. The tests were written after the count and are not part of the tables. Each passes on the
code as it is and fails with its bug.

| What the bug did | Consequence |
|---|---|
| A new node of the exchange starts without its risk limits | orders beyond a limit would pass |
| A rebuild whose source goes down is not started again | the replica would stay out of the vote |
| Votes of an excluded replica are counted; votes outside the window are kept; a certificate of the very view asked for is accepted (3) | a rule against a lying replica not enforced |
| A report from before a crash judges the restarted replica; a replay that is ahead is not judged; a replayed replica votes on an older checkpoint (3) | a replica judged too early, too late or too often |
| A replica does not ask again for records after it took over a state | it would wait after a lost message |
| Damage in the last record's header taken for a torn write; a file with a similar name taken for a part of the log; a state that names a client twice accepted (3) | damaged or foreign data accepted |
| A leader that meets another leader of its term follows it | a broken rule would go unnoticed |
| A candidate that is behind puts off the election; the new view is sent too seldom (2) | slower recovery |
| A resend in one piece; a state sent again for every answer; a sync at every tick; one record too many asked for; the new view sent too often; a new file after every cut (6) | more load |
| A failed send, a crash, the first reason of a failure, the first change of view, and what is durable not noted (5) | a wrong or missing report |

The test that was there for the certificate refused it for another reason, so it would have passed without the
rule; it now holds a certificate that only this rule refuses.

One gap has no test yet: the leading replica does not clear its list of proposed requests, which would then
grow until the view changes. Nothing outside the replica shows it.

**Reading them found one real defect, which no check had reported.** Beside the rule for votes outside the
window, a replica kept headers and view changes without a limit, so a lying replica could fill the memory
of the others with messages it signed correctly. Agreement was not affected. It is fixed, with tests
([bft.md](bft.md)). The checks ask whether replicas agree and answer, not how much they
keep.

Seven change nothing: three guards for states that the code cannot reach, and four steps whose result is
overwritten before it is read, or never read.

## Limits

- The bugs are small changes at one place. A misunderstanding of the protocol, or two mistakes that need each
  other, are not among them.
- The mechanical bugs are a sample of places in this code, not of the mistakes people make, and each share
  says how this code and these tests behave, not how good a method is in general.
- 60 seconds is far less than the simulations and the fuzzing get before a change is accepted (up to an hour).
- The tests were written over months by someone who knew the code; the simulations check it from outside.
- The bounded proofs were left out: they would need a build for every bug.

## Running it

On Linux, with a copy of `engine` that may be changed, taken at commit `3be7667`, which the count used
(another version of the code gives another draw), about 17 minutes for each bug and one process:

```bash
python3 scripts/planted_bugs/plant.py <copy of engine> --per-part 30 --seed 88 --drop "gateway/src/wal.rs:48:condition never met;gateway/src/wal.rs:51:condition ignored"
python3 scripts/planted_bugs/run.py --engine <copy> --target <build> --fuzz-target <fuzz build> --corpora <kept inputs> --out results.jsonl --workers 8
python3 scripts/planted_bugs/report.py planted.json results.jsonl --out docs/evidence/planted-bugs.json
```

The tables above come from the committed file:

```bash
python3 scripts/planted_bugs/report.py --table docs/evidence/planted-bugs.json
```
