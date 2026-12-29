----------------------------- MODULE Sequencer -----------------------------
(***************************************************************************)
(* The replicated sequencer of engine/crates/gateway/src/consensus.rs, a   *)
(* protocol in the style of Raft, at the level of terms, votes, logs of    *)
(* (term, request) records, durable log lengths, commit indices and the    *)
(* client outputs a node holds and releases.                               *)
(*                                                                         *)
(* As in the node: the term and the vote survive a crash; a crash keeps    *)
(* only the durable prefix of the log; a message of a higher term makes    *)
(* the receiver adopt it and follow before handling the message; a vote    *)
(* needs a log at least as up to date; an append carries the previous      *)
(* index and term, records and the leader's commit index; a follower       *)
(* acknowledges only records it holds durably and knows to match the       *)
(* leader; a new leader appends a no-op of its term; the leader commits    *)
(* the highest record of its own term that a majority holds durably (its   *)
(* own durable records count); outputs are held until their record is      *)
(* committed, released at the end of the step that commits it, and         *)
(* dropped when the node leaves leadership. Policy "always" makes          *)
(* appended records durable at once; "batched" only at a Sync step, after  *)
(* which a follower acknowledges them.                                     *)
(*                                                                         *)
(* Not modelled: snapshots, compaction and snapshot install; the gateway's *)
(* state (the log prefix stands for it); client sessions beyond a          *)
(* request's identity; the append window; the conflict hint that skips a   *)
(* whole term (a rejected append resumes at its previous index, a slower   *)
(* search to the same place). The network is a set of messages: any       *)
(* order; loss and a second delivery are bounded fault actions; a checked  *)
(* model bounds the messages in flight (NetworkBound).                     *)
(*                                                                         *)
(* Bug plants a known error so that a check can show that the property     *)
(* meant to catch it does; "none" is the protocol as implemented.          *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets, TLC

CONSTANTS Servers, Requests, Noop, Nil,
          MaxTerm, MaxLog, MaxCrashes, MaxDrops, MaxDups, MaxMsgs,
          Cut, Policy, Bug

VARIABLES
    currentTerm, votedFor, log, durable,          \* kept across a crash
    role, leader, commitIndex, votes, verified,   \* lost in a crash
    matchIdx, nextIdx, held,
    msgs,                                         \* the network
    faults,                                       \* faults used so far
    elected, committed, released                  \* history, for the properties

persistent == <<currentTerm, votedFor, log, durable>>
volatile == <<role, leader, commitIndex, votes, verified, matchIdx, nextIdx, held>>
history == <<elected, committed, released>>
vars == <<persistent, volatile, msgs, faults, history>>

Quorum == Cardinality(Servers) \div 2 + 1
Min(a, b) == IF a < b THEN a ELSE b
Max(a, b) == IF a > b THEN a ELSE b
MaxOf(S) == CHOOSE x \in S : \A y \in S : y <= x

Rec == [term: 0..MaxTerm, req: Requests \cup {Noop}]
LastTerm(l) == IF Len(l) = 0 THEN 0 ELSE l[Len(l)].term
TermAt(l, i) == IF i = 0 THEN 0 ELSE l[i].term
NoMatch == [t \in Servers |-> 0]
NoNext == [t \in Servers |-> 1]

Init ==
    /\ currentTerm = [s \in Servers |-> 0]
    /\ votedFor = [s \in Servers |-> Nil]
    /\ log = [s \in Servers |-> <<>>]
    /\ durable = [s \in Servers |-> 0]
    /\ role = [s \in Servers |-> "follower"]
    /\ leader = [s \in Servers |-> Nil]
    /\ commitIndex = [s \in Servers |-> 0]
    /\ votes = [s \in Servers |-> {}]
    /\ verified = [s \in Servers |-> 0]
    /\ matchIdx = [s \in Servers |-> NoMatch]
    /\ nextIdx = [s \in Servers |-> NoNext]
    /\ held = [s \in Servers |-> {}]
    /\ msgs = {}
    /\ faults = [crashes |-> 0, drops |-> 0, dups |-> 0]
    /\ elected = {}
    /\ committed = {}
    /\ released = {}

\* The history after a node commits indices from+1..to of log l in term t:
\* each record is kept once, with the first term in which it was committed.
CommitHistory(l, from, to, t) ==
    committed \cup {[idx |-> i, rec |-> l[i], cterm |-> t] :
                      i \in {j \in from + 1 .. to :
                               ~\E c \in committed : c.idx = j /\ c.rec = l[j]}}

\* The outputs of the held set h that commit index cmt releases.
Out(h, cmt) == {o \in h : o.idx <= cmt \/ Bug = "outputEarly"}

\* The commit index of node s after the leader's commit rule, for log lg,
\* durable length dur, acknowledged indices mi, commit index c0, role r
\* and term trm.
LeaderCommit(s, lg, dur, mi, c0, r, trm) ==
    LET Holders(n) == {t \in Servers \ {s} : mi[t] >= n} \cup (IF dur >= n THEN {s} ELSE {})
        Enough(n) == IF Bug = "noMajority" THEN dur >= n
                     ELSE Cardinality(Holders(n)) >= Quorum
        Ok == {n \in c0 + 1 .. Len(lg) : Enough(n) /\ (lg[n].term = trm \/ Bug = "anyTerm")}
    IN IF r = "leader" /\ Ok # {} THEN MaxOf(Ok) ELSE c0

\* Node s with log lg and held set h commits up to cmt in term trm and
\* releases the outputs that allows.
CommitTo(s, lg, h, cmt, trm) ==
    /\ commitIndex' = [commitIndex EXCEPT ![s] = cmt]
    /\ committed' = CommitHistory(lg, commitIndex[s], cmt, trm)
    /\ held' = [held EXCEPT ![s] = h \ Out(h, cmt)]
    /\ released' = released \cup Out(h, cmt)

----------------------------------------------------------------------------
(* Elections *)

Timeout(s) ==
    /\ role[s] # "leader"
    /\ currentTerm[s] < MaxTerm
    /\ currentTerm' = [currentTerm EXCEPT ![s] = @ + 1]
    /\ votedFor' = [votedFor EXCEPT ![s] = s]
    /\ role' = [role EXCEPT ![s] = "candidate"]
    /\ leader' = [leader EXCEPT ![s] = Nil]
    /\ votes' = [votes EXCEPT ![s] = {s}]
    /\ verified' = [verified EXCEPT ![s] = 0]
    /\ msgs' = msgs \cup {[type |-> "vote", term |-> currentTerm[s] + 1, from |-> s, to |-> t,
                           lastIndex |-> Len(log[s]), lastTerm |-> LastTerm(log[s])]
                          : t \in Servers \ {s}}
    /\ UNCHANGED <<log, durable, commitIndex, matchIdx, nextIdx, held, faults, history>>

----------------------------------------------------------------------------
(* Client requests and replication *)

\* The leader applies a request at once, logs it and holds its output. The
\* gateway ignores a request its state (the leader's log) already holds.
ClientRequest(s, r) ==
    LET rec == [term |-> currentTerm[s], req |-> r]
        lg == Append(log[s], rec)
        dur == IF Policy = "always" THEN Len(lg) ELSE durable[s]
        cmt == LeaderCommit(s, lg, dur, matchIdx[s], commitIndex[s], "leader", currentTerm[s])
    IN
    /\ role[s] = "leader"
    /\ Len(log[s]) < MaxLog
    /\ (\A i \in 1..Len(log[s]) : log[s][i].req # r) \/ Bug = "noDedup"
    /\ log' = [log EXCEPT ![s] = lg]
    /\ durable' = [durable EXCEPT ![s] = dur]
    /\ CommitTo(s, lg, held[s] \cup {[idx |-> Len(lg), rec |-> rec]}, cmt, currentTerm[s])
    /\ UNCHANGED <<currentTerm, votedFor, role, leader, votes, verified, matchIdx, nextIdx,
                   msgs, faults, elected>>

\* How far a message may reach from record prev + 1 of a log of length n: to
\* any record, or, with Cut FALSE, only to none (a heartbeat) or to the last.
\* What a message cut elsewhere does, one sent when the log ended there and a
\* heartbeat do in two steps, unless the records are older than the leader's
\* term: a follower that holds only part of these is then left out.
Reach(prev, n) == IF Cut THEN prev..n ELSE {prev, n}

\* The leader sends t its records from nextIdx through k (none: a heartbeat).
AppendEntries(s, t, k) ==
    LET prev == nextIdx[s][t] - 1 IN
    /\ role[s] = "leader"
    /\ t # s
    /\ k \in Reach(prev, Len(log[s]))
    /\ msgs' = msgs \cup {[type |-> "append", term |-> currentTerm[s], from |-> s, to |-> t,
                           prevIndex |-> prev, prevTerm |-> TermAt(log[s], prev),
                           entries |-> SubSeq(log[s], prev + 1, k),
                           commit |-> commitIndex[s]]}
    /\ UNCHANGED <<persistent, volatile, faults, history>>

\* Records are written to disk. A follower then tells its leader; a leader
\* may commit.
Sync(s) ==
    LET dur == Len(log[s])
        cmt == LeaderCommit(s, log[s], dur, matchIdx[s], commitIndex[s], role[s],
                            currentTerm[s])
    IN
    /\ durable[s] < Len(log[s])
    /\ durable' = [durable EXCEPT ![s] = dur]
    /\ msgs' = IF role[s] = "follower" /\ leader[s] # Nil
               THEN msgs \cup {[type |-> "appendReply", term |-> currentTerm[s], from |-> s,
                                to |-> leader[s], ok |-> TRUE,
                                index |-> Min(verified[s], dur)]}
               ELSE msgs
    /\ CommitTo(s, log[s], held[s], cmt, currentTerm[s])
    /\ UNCHANGED <<currentTerm, votedFor, log, role, leader, votes, verified, matchIdx,
                   nextIdx, faults, elected>>

----------------------------------------------------------------------------
(* Message handling. A node first adopts a higher term from a message      *)
(* (forgetting its vote, following, and dropping held outputs if it led),  *)
(* then handles the message, in one step as the node does.                *)

Adopt(s, m) == m.term > currentTerm[s]
Trm(s, m) == Max(currentTerm[s], m.term)
VoteAfter(s, m) == IF Adopt(s, m) THEN Nil ELSE votedFor[s]
RoleAfter(s, m) == IF Adopt(s, m) THEN "follower" ELSE role[s]
HeldAfter(s, m) == IF Adopt(s, m) /\ role[s] = "leader" /\ Bug # "noRollback"
                   THEN {} ELSE held[s]

\* A node that does not lead keeps no leader's bookkeeping.
StepState(s, r) ==
    /\ matchIdx' = IF r = "leader" THEN matchIdx ELSE [matchIdx EXCEPT ![s] = NoMatch]
    /\ nextIdx' = IF r = "leader" THEN nextIdx ELSE [nextIdx EXCEPT ![s] = NoNext]

HandleVote(m, rest) ==
    LET s == m.to
        trm == Trm(s, m)
        vf == VoteAfter(s, m)
        upToDate == \/ m.lastTerm > LastTerm(log[s])
                    \/ m.lastTerm = LastTerm(log[s]) /\ m.lastIndex >= Len(log[s])
        free == vf \in {Nil, m.from} \/ Bug = "voteTwice"
        grant == m.term = trm /\ free /\ (upToDate \/ Bug = "staleVote")
        r == RoleAfter(s, m)
    IN
    /\ m.type = "vote"
    /\ currentTerm' = [currentTerm EXCEPT ![s] = trm]
    /\ votedFor' = [votedFor EXCEPT ![s] = IF grant THEN m.from ELSE vf]
    /\ role' = [role EXCEPT ![s] = r]
    /\ leader' = IF Adopt(s, m) THEN [leader EXCEPT ![s] = Nil] ELSE leader
    /\ votes' = IF Adopt(s, m) THEN [votes EXCEPT ![s] = {}] ELSE votes
    /\ verified' = IF Adopt(s, m) THEN [verified EXCEPT ![s] = 0] ELSE verified
    /\ held' = [held EXCEPT ![s] = HeldAfter(s, m)]
    /\ StepState(s, r)
    /\ msgs' = rest \cup {[type |-> "voteReply", term |-> trm, from |-> s,
                           to |-> m.from, granted |-> grant]}
    /\ UNCHANGED <<log, durable, commitIndex, history>>

\* The vote that gives a candidate its majority makes it lead in the same
\* step: it appends a no-op of its term (in the bounded model only if there
\* is room for it).
HandleVoteReply(m, rest) ==
    LET s == m.to
        trm == Trm(s, m)
        r == RoleAfter(s, m)
        counts == r = "candidate" /\ m.term = trm /\ m.granted
        vs == (IF Adopt(s, m) THEN {} ELSE votes[s]) \cup (IF counts THEN {m.from} ELSE {})
        wins == counts /\ Cardinality(vs) >= Quorum /\ Len(log[s]) < MaxLog
        lg == Append(log[s], [term |-> trm, req |-> Noop])
        dur == IF Policy = "always" THEN Len(lg) ELSE durable[s]
        cmt == LeaderCommit(s, lg, dur, NoMatch, commitIndex[s], "leader", trm)
    IN
    /\ m.type = "voteReply"
    /\ currentTerm' = [currentTerm EXCEPT ![s] = trm]
    /\ votedFor' = [votedFor EXCEPT ![s] = VoteAfter(s, m)]
    /\ msgs' = rest
    /\ IF wins
       THEN /\ role' = [role EXCEPT ![s] = "leader"]
            /\ leader' = [leader EXCEPT ![s] = s]
            /\ votes' = [votes EXCEPT ![s] = {}]
            /\ log' = [log EXCEPT ![s] = lg]
            /\ durable' = [durable EXCEPT ![s] = dur]
            /\ matchIdx' = [matchIdx EXCEPT ![s] = NoMatch]
            /\ nextIdx' = [nextIdx EXCEPT ![s] = [t \in Servers |-> Len(lg)]]
            /\ elected' = elected \cup {<<trm, s>>}
            /\ CommitTo(s, lg, held[s], cmt, trm)
            /\ UNCHANGED verified
       ELSE /\ role' = [role EXCEPT ![s] = r]
            /\ leader' = IF Adopt(s, m) THEN [leader EXCEPT ![s] = Nil] ELSE leader
            /\ votes' = [votes EXCEPT ![s] = vs]
            /\ verified' = IF Adopt(s, m) THEN [verified EXCEPT ![s] = 0] ELSE verified
            /\ held' = [held EXCEPT ![s] = HeldAfter(s, m)]
            /\ StepState(s, r)
            /\ UNCHANGED <<log, durable, commitIndex, history>>

\* First position in ents (1-based) that log l does not already hold after
\* index p; Len(ents) + 1 when it holds them all.
FirstNew(l, p, ents) ==
    LET new == {k \in 1..Len(ents) : p + k > Len(l) \/ l[p + k].term # ents[k].term}
    IN IF new = {} THEN Len(ents) + 1 ELSE CHOOSE k \in new : \A j \in new : k <= j

HandleAppend(m, rest) ==
    LET s == m.to
        trm == Trm(s, m)
        l == log[s]
        p == m.prevIndex
        ents == m.entries
        c == FirstNew(l, p, ents)
        keep == IF Bug = "truncateLate" THEN p
                ELSE IF c > Len(ents) THEN Len(l) ELSE p + c - 1
        newLog == IF Bug = "truncateLate" THEN SubSeq(l, 1, p) \o ents
                  ELSE IF c > Len(ents) THEN l
                  ELSE SubSeq(l, 1, p + c - 1) \o SubSeq(ents, c, Len(ents))
        stale == m.term < trm /\ Bug # "olderTerm"
        ver0 == IF Adopt(s, m) THEN 0 ELSE verified[s]
        h == HeldAfter(s, m)
        fail(index) == [type |-> "appendReply", term |-> trm, from |-> s,
                        to |-> m.from, ok |-> FALSE, index |-> index]
    IN
    /\ m.type = "append"
    /\ currentTerm' = [currentTerm EXCEPT ![s] = trm]
    /\ votedFor' = [votedFor EXCEPT ![s] = VoteAfter(s, m)]
    /\ IF stale
       THEN /\ msgs' = rest \cup {fail(0)}
            /\ UNCHANGED <<log, durable, role, leader, commitIndex, votes, verified,
                           matchIdx, nextIdx, held, history>>
       ELSE /\ role' = [role EXCEPT ![s] = "follower"]
            /\ leader' = [leader EXCEPT ![s] = m.from]
            /\ votes' = [votes EXCEPT ![s] = {}]
            /\ StepState(s, "follower")
            /\ IF p > Len(l) \/ TermAt(l, p) # m.prevTerm
               THEN /\ msgs' = rest \cup {fail(IF p > Len(l) THEN Len(l) + 1 ELSE p)}
                    /\ verified' = [verified EXCEPT ![s] = ver0]
                    /\ held' = [held EXCEPT ![s] = h]
                    /\ UNCHANGED <<log, durable, commitIndex, history>>
               ELSE LET end == p + Len(ents)
                        ver == Max(ver0, end)
                        dur == IF Policy = "always" THEN Len(newLog)
                               ELSE Min(durable[s], keep)
                        cmt == Max(commitIndex[s],
                                   IF Bug = "commitBeyond" THEN Min(m.commit, Len(newLog))
                                   ELSE Min(m.commit, end))
                        ack == IF Bug = "ackNotDurable" THEN ver ELSE Min(ver, dur)
                    IN
                    /\ log' = [log EXCEPT ![s] = newLog]
                    /\ durable' = [durable EXCEPT ![s] = dur]
                    /\ verified' = [verified EXCEPT ![s] = ver]
                    /\ CommitTo(s, newLog, h, cmt, trm)
                    /\ msgs' = rest \cup {[type |-> "appendReply", term |-> trm,
                                           from |-> s, to |-> m.from, ok |-> TRUE,
                                           index |-> ack]}
                    /\ UNCHANGED elected

HandleAppendReply(m, rest) ==
    LET s == m.to
        trm == Trm(s, m)
        r == RoleAfter(s, m)
        mine == r = "leader" /\ m.term = trm
        mi == IF mine /\ m.ok
              THEN [matchIdx[s] EXCEPT ![m.from] = Max(@, m.index)] ELSE matchIdx[s]
        ni == IF mine /\ m.ok THEN [nextIdx[s] EXCEPT ![m.from] = Max(@, m.index + 1)]
              ELSE IF mine /\ m.index > 0 /\ Bug # "noRetry"
              THEN [nextIdx[s] EXCEPT ![m.from] = Max(m.index, matchIdx[s][m.from] + 1)]
              ELSE nextIdx[s]
        cmt == LeaderCommit(s, log[s], durable[s], mi, commitIndex[s], r, trm)
    IN
    /\ m.type = "appendReply"
    /\ currentTerm' = [currentTerm EXCEPT ![s] = trm]
    /\ votedFor' = [votedFor EXCEPT ![s] = VoteAfter(s, m)]
    /\ role' = [role EXCEPT ![s] = r]
    /\ leader' = IF Adopt(s, m) THEN [leader EXCEPT ![s] = Nil] ELSE leader
    /\ votes' = IF Adopt(s, m) THEN [votes EXCEPT ![s] = {}] ELSE votes
    /\ verified' = IF Adopt(s, m) THEN [verified EXCEPT ![s] = 0] ELSE verified
    /\ IF r = "leader"
       THEN /\ matchIdx' = [matchIdx EXCEPT ![s] = mi]
            /\ nextIdx' = [nextIdx EXCEPT ![s] = ni]
       ELSE StepState(s, r)
    /\ msgs' = rest
    /\ CommitTo(s, log[s], HeldAfter(s, m), cmt, trm)
    /\ UNCHANGED <<log, durable, elected>>

----------------------------------------------------------------------------
(* Message delivery and faults *)

Handle(m, rest) ==
    \/ HandleVote(m, rest)
    \/ HandleVoteReply(m, rest)
    \/ HandleAppend(m, rest)
    \/ HandleAppendReply(m, rest)

Receive(m) ==
    /\ Handle(m, msgs \ {m})
    /\ UNCHANGED faults

\* A second delivery: the message is handled and stays in the network.
Duplicate(m) ==
    /\ faults.dups < MaxDups
    /\ Handle(m, msgs)
    /\ faults' = [faults EXCEPT !.dups = @ + 1]

Drop(m) ==
    /\ faults.drops < MaxDrops
    /\ msgs' = msgs \ {m}
    /\ faults' = [faults EXCEPT !.drops = @ + 1]
    /\ UNCHANGED <<persistent, volatile, history>>

\* The node stops and restarts at once: the term, the vote and the durable
\* records survive; everything else is lost.
Crash(s) ==
    /\ faults.crashes < MaxCrashes
    /\ log' = [log EXCEPT ![s] = SubSeq(@, 1, durable[s])]
    /\ votedFor' = IF Bug = "voteLost" THEN [votedFor EXCEPT ![s] = Nil] ELSE votedFor
    /\ role' = [role EXCEPT ![s] = "follower"]
    /\ leader' = [leader EXCEPT ![s] = Nil]
    /\ commitIndex' = [commitIndex EXCEPT ![s] = 0]
    /\ votes' = [votes EXCEPT ![s] = {}]
    /\ verified' = [verified EXCEPT ![s] = 0]
    /\ matchIdx' = [matchIdx EXCEPT ![s] = NoMatch]
    /\ nextIdx' = [nextIdx EXCEPT ![s] = NoNext]
    /\ held' = [held EXCEPT ![s] = {}]
    /\ faults' = [faults EXCEPT !.crashes = @ + 1]
    /\ UNCHANGED <<currentTerm, durable, msgs, history>>

----------------------------------------------------------------------------

Next ==
    \/ \E s \in Servers : Timeout(s) \/ Sync(s) \/ Crash(s)
    \/ \E s \in Servers, r \in Requests : ClientRequest(s, r)
    \/ \E s, t \in Servers, k \in 0..MaxLog : AppendEntries(s, t, k)
    \/ \E m \in msgs : Receive(m) \/ Duplicate(m) \/ Drop(m)

Spec == Init /\ [][Next]_vars

\* Liveness: the leader's full sends, every delivery between two nodes and
\* syncs are weakly fair; elections, client requests and faults are not.
Deliver(s, t) == \E m \in msgs : m.from = s /\ m.to = t /\ Receive(m)
Pairs == {p \in Servers \X Servers : p[1] # p[2]}
Fairness ==
    /\ \A p \in Pairs : WF_vars(AppendEntries(p[1], p[2], Len(log[p[1]])))
    /\ \A p \in Pairs : WF_vars(Deliver(p[1], p[2]))
    /\ \A s \in Servers : WF_vars(Sync(s))
LiveSpec == Spec /\ Fairness

----------------------------------------------------------------------------
(* Properties *)

TypeOK ==
    /\ currentTerm \in [Servers -> 0..MaxTerm]
    /\ votedFor \in [Servers -> Servers \cup {Nil}]
    /\ \A s \in Servers : log[s] \in Seq(Rec) /\ Len(log[s]) <= MaxLog
    /\ \A s \in Servers : durable[s] \in 0..Len(log[s])
    /\ role \in [Servers -> {"follower", "candidate", "leader"}]
    /\ commitIndex \in [Servers -> 0..MaxLog]

\* At most one leader in a term.
ElectionSafety == \A e, f \in elected : e[1] = f[1] => e[2] = f[2]

\* Two logs with a record of one term at one index agree up to it.
LogMatching ==
    \A s, t \in Servers : \A i \in 1..Min(Len(log[s]), Len(log[t])) :
        log[s][i].term = log[t][i].term =>
            \A j \in 1..i : log[s][j] = log[t][j]

\* No two nodes ever commit different records at one index.
CommittedAgree == \A c, d \in committed : c.idx = d.idx => c.rec = d.rec

\* A leader holds every record committed in its term or earlier.
LeaderCompleteness ==
    \A c \in committed, s \in Servers :
        role[s] = "leader" /\ currentTerm[s] >= c.cterm =>
            c.idx <= Len(log[s]) /\ log[s][c.idx] = c.rec

\* Every committed record is durable on a majority.
CommittedOnDurableMajority ==
    \A c \in committed :
        Cardinality({s \in Servers : durable[s] >= c.idx /\ log[s][c.idx] = c.rec}) >= Quorum

\* A client receives an output only for a committed record.
OutputsCommitted == \A o \in released : \E c \in committed : c.idx = o.idx /\ c.rec = o.rec

\* A request is logged at most once in any log.
NoDuplicateRequest ==
    \A s \in Servers : \A i, j \in 1..Len(log[s]) :
        i # j /\ log[s][i].req = log[s][j].req => log[s][i].req = Noop

CommitWithinLog == \A s \in Servers : commitIndex[s] <= Len(log[s])

\* A node's records up to its commit index are the committed ones.
CommittedPrefixMatches ==
    \A s \in Servers : \A i \in 1..commitIndex[s] :
        \E c \in committed : c.idx = i /\ c.rec = log[s][i]

\* The two liveness properties are stated for one node. No step, fairness
\* condition or bound names a node, so exchanging two names turns behaviours
\* into behaviours, and what holds for one node in all of them holds for each.
\* TLC then follows a third of the obligations.
OneNode == CHOOSE s \in Servers : TRUE
Leads(t) == role[OneNode] = "leader" /\ currentTerm[OneNode] = t

\* A record of a leader's term is committed, or the leader leaves the term.
LeaderProgress ==
    \A i \in 1..MaxLog, t \in 1..MaxTerm :
        (Leads(t) /\ Len(log[OneNode]) >= i /\ log[OneNode][i].term = t)
            ~> (commitIndex[OneNode] >= i \/ ~Leads(t))

\* A held output is released, or its node leaves its leadership.
OutputsReleased ==
    \A t \in 1..MaxTerm, i \in 1..MaxLog, r \in Requests :
        LET o == [idx |-> i, rec |-> [term |-> t, req |-> r]] IN
        (o \in held[OneNode] /\ Leads(t)) ~> (o \in released \/ ~Leads(t))

\* The bounded model: at most MaxMsgs messages in the network at once.
NetworkBound == Cardinality(msgs) <= MaxMsgs

\* Server symmetry, for the safety checks only.
Symmetry == Permutations(Servers)
=============================================================================
