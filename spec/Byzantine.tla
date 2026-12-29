----------------------------- MODULE Byzantine -----------------------------
(***************************************************************************)
(* The ordering of engine/crates/bft, which stays in agreement while one   *)
(* of its four replicas lies: PBFT with signatures, at the level of        *)
(* headers, prepares, commits, checkpoints, view changes and new views,    *)
(* with what a replica keeps on disk and a restart from it.                *)
(*                                                                         *)
(* The network is the set of everything the correct replicas have signed.  *)
(* A replica may act on any of it at any time or never, so loss, delay,    *)
(* repetition and any order of delivery need no action of their own.       *)
(*                                                                         *)
(* The liar has no state. Whatever it could sign, it may have signed: a    *)
(* rule that counts signatures counts the liar's wherever a correct        *)
(* replica would accept it. It can therefore tell each replica something   *)
(* else, sign the opposite of what it signed before, and stay silent. It   *)
(* cannot sign for others: a vote names a header that the view's primary   *)
(* signed, and a view change or new view holds only certificates that the  *)
(* signatures of others allow. What a correct replica refuses at sight (a  *)
(* wrong signature, a new view that does not follow from its view changes) *)
(* has no effect and is left out.                                          *)
(*                                                                         *)
(* A step of a replica is atomic: it writes down what it may not forget,   *)
(* waits for the disk, then sends. A crash before the write is a step not  *)
(* taken; one after it is a message that nobody receives. A restart keeps  *)
(* the headers accepted, the batches prepared, the view and whether it was *)
(* left; it falls back to a checkpoint on disk, which may be older than    *)
(* the newest stable one, and executes again from there.                   *)
(*                                                                         *)
(* Not modelled: clients and requests inside a batch (a batch is a value;  *)
(* "forged" stands for one with a request no client signed), exclusion     *)
(* (it only makes a replica hear less), time (a replica may leave its view *)
(* at any moment), the wait for a state that is fetched (it is checked     *)
(* against the checkpoint and taken in one step), and progress.            *)
(*                                                                         *)
(* Bug plants a known error so that a check can show that the property     *)
(* meant to catch it does; "none" is the protocol as implemented.          *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets, TLC

CONSTANTS Replicas,       \* 3f + 1 of them
          Liar,           \* the one that need not follow the protocol
          Lead0, Lead1, Lead2,   \* the primaries of views 0, 1 and 2
          F,
          Batches, Empty, Forged, None,
          MaxView, MaxSeq,
          Every,          \* a checkpoint after so many batches; 0: never
          Pipeline,       \* batches a primary has under way at most
          MaxRestarts,
          Bug

VARIABLES
    view, changing,       \* on disk
    accepted,             \* on disk: the header accepted, by view and number
    prepared,             \* on disk: the newest certificate, by number
    done,                 \* batches executed, in order: the replica's state
    stable,               \* the state at its stable checkpoint
    headers, votes, checkpoints, viewChanges, newViews,   \* signed by correct replicas
    restarts,
    executed              \* history: every (number, batch) ever executed

local == <<view, changing, accepted, prepared, done, stable>>
net == <<headers, votes, checkpoints, viewChanges, newViews>>
vars == <<local, net, restarts, executed>>

Correct == Replicas \ {Liar}
Views == 0..MaxView
Seqs == 1..MaxSeq
Digests == Batches \cup {Empty, Forged}
States == UNION {[1..n -> Digests] : n \in 0..MaxSeq}
Leaders == <<Lead0, Lead1, Lead2>>
Primary(v) == Leaders[v + 1]
Quorum == 2 * F + 1

Max(a, b) == IF a > b THEN a ELSE b
MaxOf(S) == CHOOSE x \in S : \A y \in S : y <= x
IsPrefix(a, b) == Len(a) <= Len(b) /\ \A i \in 1..Len(a) : a[i] = b[i]

NoCert == [v |-> -1, d |-> None]

----------------------------------------------------------------------------
(* What signatures can show, counting the liar's *)

HeaderOk(v, s, d) == Primary(v) = Liar \/ [v |-> v, s |-> s, d |-> d] \in headers

Voters(phase, v, s, d) ==
    {r \in Correct : [phase |-> phase, r |-> r, v |-> v, s |-> s, d |-> d] \in votes}

\* 2f prepares of distinct backups for a header of the primary.
PreparedOk(v, s, d) ==
    LET liars == IF Primary(v) = Liar THEN {} ELSE {Liar}
        need == IF Bug = "fewPrepares" THEN 2 * F - 1 ELSE 2 * F
    IN /\ HeaderOk(v, s, d)
       /\ Cardinality((Voters("prepare", v, s, d) \ {Primary(v)}) \cup liars) >= need

CommittedOk(v, s, d) ==
    LET need == IF Bug = "fewCommits" THEN Quorum - 1 ELSE Quorum
    IN /\ HeaderOk(v, s, d)
       /\ Cardinality(Voters("commit", v, s, d) \cup {Liar}) >= need

\* 2f + 1 checkpoints of one state. The liar signs any state.
CheckpointOk(c) ==
    LET need == IF Bug = "fewCheckpoints" THEN F ELSE Quorum
    IN Cardinality({r \in Correct : [r |-> r, state |-> c] \in checkpoints} \cup {Liar}) >= need

Certified ==
    IF Every = 0 THEN {<<>>}
    ELSE {<<>>} \cup {c \in (IF Bug = "fewCheckpoints" THEN States
                             ELSE {x.state : x \in checkpoints}) :
                        Len(c) > 0 /\ Len(c) % Every = 0 /\ CheckpointOk(c)}

\* The certificates that anybody can show in a view change for view v.
ValidCerts(v) ==
    {c \in [v : 0..v - 1, s : Seqs, d : Digests] :
        PreparedOk(c.v, c.s, c.d) \/ Bug = "uncheckedCertificates"}

\* The view changes the liar can sign for view v: any certified state, and
\* above it for each number a valid certificate or none.
LiarViewChanges(v) ==
    LET certs == ValidCerts(v)
        picks == {p \in [Seqs -> {{}} \cup {{c} : c \in certs}] :
                    \A s \in Seqs : \A c \in p[s] : c.s = s}
    IN {[v |-> v, r |-> Liar, stable |-> x[1],
         certs |-> {c \in UNION {x[2][s] : s \in Seqs} : c.s > Len(x[1])}] :
          x \in Certified \X picks}

\* What a set of view changes determines: the newest checkpoint among them, and
\* above it up to the highest prepared number the batch prepared in the newest
\* view, an empty one where none was. More than one outcome only if two
\* certificates of one view differ.
Outcomes(v, S) ==
    LET pickStable == {m \in S : \A o \in S : IF Bug = "oldestCheckpoint"
                                                THEN Len(m.stable) <= Len(o.stable)
                                                ELSE Len(m.stable) >= Len(o.stable)}
    IN UNION {
        LET base == Len(top.stable)
            certs == {c \in UNION {m.certs : m \in S} : c.s > base}
            last == IF certs = {} THEN base ELSE MaxOf({c.s : c \in certs})
            newest(s) == {c \in certs : c.s = s /\ \A o \in certs : o.s = s =>
                             IF Bug = "oldestView" THEN c.v <= o.v ELSE c.v >= o.v}
            want(s) == IF s <= base \/ s > last THEN {None}
                       ELSE IF newest(s) = {} \/ Bug = "dropPrepared" THEN {Empty}
                       ELSE {c.d : c \in newest(s)}
        IN {[v |-> v, stable |-> top.stable, batches |-> b] :
              b \in {x \in [Seqs -> Digests \cup {None}] : \A s \in Seqs : x[s] \in want(s)}}
        : top \in pickStable}

\* The new views that hold for v: every outcome of view changes of 2f + 1
\* replicas, the liar's among them or not.
ValidNewViews(v) ==
    LET need == IF Bug = "smallNewView" THEN Quorum - 1 ELSE Quorum
        own == {m \in viewChanges : m.v = v}
        sets == {S \in SUBSET own : \A a, b \in S : a.r = b.r => a = b}
        of(S) == (IF Cardinality(S) >= need THEN Outcomes(v, S) ELSE {}) \cup
                 (IF Cardinality(S) + 1 >= need
                  THEN UNION {Outcomes(v, S \cup {m}) : m \in LiarViewChanges(v)} ELSE {})
    IN UNION {of(S) : S \in sets}

\* The new views a correct replica may receive for v and accept.
NewViewsFor(v) ==
    IF Primary(v) # Liar THEN {m \in newViews : m.v = v}
    ELSE IF Bug = "uncheckedNewView"
         THEN {[v |-> v, stable |-> <<>>, batches |-> b] : b \in [Seqs -> Digests \cup {None}]}
         ELSE ValidNewViews(v)

----------------------------------------------------------------------------

Init ==
    /\ view = [r \in Correct |-> 0]
    /\ changing = [r \in Correct |-> FALSE]
    /\ accepted = [r \in Correct |-> [v \in Views |-> [s \in Seqs |-> None]]]
    /\ prepared = [r \in Correct |-> [s \in Seqs |-> NoCert]]
    /\ done = [r \in Correct |-> <<>>]
    /\ stable = [r \in Correct |-> <<>>]
    /\ headers = {}
    /\ votes = {}
    /\ checkpoints = {}
    /\ viewChanges = {}
    /\ newViews = {}
    /\ restarts = 0
    /\ executed = {}

Entries(c) == {[s |-> i, d |-> c[i]] : i \in 1..Len(c)}

\* The primary gives the next free number to a batch.
Propose(r, d) ==
    LET v == view[r]
        used == {s \in Seqs : accepted[r][v][s] # None}
        s == 1 + Max(Max(Len(done[r]), Len(stable[r])), IF used = {} THEN 0 ELSE MaxOf(used))
    IN
    /\ Primary(v) = r
    /\ ~changing[r]
    /\ s <= MaxSeq
    /\ s <= Len(done[r]) + Pipeline
    /\ accepted' = [accepted EXCEPT ![r][v][s] = d]
    /\ headers' = headers \cup {[v |-> v, s |-> s, d |-> d]}
    /\ UNCHANGED <<view, changing, prepared, done, stable, votes, checkpoints, viewChanges,
                   newViews, restarts, executed>>

\* A backup accepts the first header it sees for a number of its view.
Accept(r, s, d) ==
    LET v == view[r]
    IN
    /\ Primary(v) # r
    /\ ~changing[r]
    /\ s > Len(stable[r])
    /\ s > Len(done[r])
    /\ accepted[r][v][s] = None
    /\ HeaderOk(v, s, d)
    /\ d # Forged \/ Bug = "acceptForged"
    /\ accepted' = [accepted EXCEPT ![r][v][s] = d]
    /\ votes' = votes \cup {[phase |-> "prepare", r |-> r, v |-> v, s |-> s, d |-> d]}
    /\ UNCHANGED <<view, changing, prepared, done, stable, headers, checkpoints, viewChanges,
                   newViews, restarts, executed>>

\* With 2f prepares the replica keeps the certificate and says so. In the
\* planted "voteAfterLeaving" it still does for the view it has just left.
Prepare(r, v, s) ==
    LET d == accepted[r][v][s]
    IN
    /\ IF Bug = "voteAfterLeaving" THEN v <= view[r] ELSE v = view[r] /\ ~changing[r]
    /\ s > Len(stable[r])
    /\ d # None
    /\ PreparedOk(v, s, d)
    /\ [phase |-> "commit", r |-> r, v |-> v, s |-> s, d |-> d] \notin votes
    /\ prepared' = IF prepared[r][s].v < v
                   THEN [prepared EXCEPT ![r][s] = [v |-> v, d |-> d]] ELSE prepared
    /\ votes' = votes \cup {[phase |-> "commit", r |-> r, v |-> v, s |-> s, d |-> d]}
    /\ UNCHANGED <<view, changing, accepted, done, stable, headers, checkpoints, viewChanges,
                   newViews, restarts, executed>>

\* 2f + 1 commits of one view decide the next number, whatever view r is in.
Execute(r) ==
    /\ Len(done[r]) < MaxSeq
    /\ Len(done[r]) >= Len(stable[r])
    /\ \E v \in Views, d \in Digests :
        LET s == Len(done[r]) + 1
            state == Append(done[r], d)
        IN /\ CommittedOk(v, s, d)
           /\ done' = [done EXCEPT ![r] = state]
           /\ executed' = executed \cup {[s |-> s, d |-> d]}
           /\ checkpoints' = IF Every > 0 /\ s % Every = 0
                             THEN checkpoints \cup {[r |-> r, state |-> state]}
                             ELSE checkpoints
    /\ UNCHANGED <<view, changing, accepted, prepared, stable, headers, votes, viewChanges,
                   newViews, restarts>>

\* r's states once checkpoint c is stable for it: one that is behind takes c.
StateAt(r, c) == IF Len(done[r]) < Len(c) THEN c ELSE done[r]

MakeStable(r) ==
    /\ \E c \in Certified :
        /\ Len(c) > Len(stable[r])
        /\ stable' = [stable EXCEPT ![r] = c]
        /\ done' = [done EXCEPT ![r] = StateAt(r, c)]
        /\ executed' = executed \cup Entries(c)
    /\ UNCHANGED <<view, changing, accepted, prepared, net, restarts>>

\* What r says when it asks for view v, given what it holds.
ViewChange(r, v, c, p) ==
    [v |-> v, r |-> r, stable |-> c,
     certs |-> {[v |-> p[s].v, s |-> s, d |-> p[s].d] :
                  s \in {x \in Seqs : x > Len(c) /\ p[x] # NoCert}}]

Leave(r, v) ==
    /\ v > view[r]
    /\ view' = [view EXCEPT ![r] = v]
    /\ changing' = [changing EXCEPT ![r] = TRUE]
    /\ viewChanges' = viewChanges \cup {ViewChange(r, v, stable[r], prepared[r])}
    /\ UNCHANGED <<accepted, prepared, done, stable, headers, votes, checkpoints, newViews,
                   restarts, executed>>

\* r enters the view that m starts: it takes over the checkpoint if it is
\* behind it, and votes for every batch of m above its own. On its disk is the
\* whole of m: after a restart from an older checkpoint no number in it may be
\* given out again.
Enter(r, m) ==
    LET c == IF Len(m.stable) > Len(stable[r]) THEN m.stable ELSE stable[r]
        new == {s \in Seqs : m.batches[s] # None /\ s > Len(c)}
    IN
    /\ view' = [view EXCEPT ![r] = m.v]
    /\ changing' = [changing EXCEPT ![r] = FALSE]
    /\ stable' = [stable EXCEPT ![r] = c]
    /\ done' = [done EXCEPT ![r] = StateAt(r, c)]
    /\ executed' = executed \cup Entries(m.stable)
    /\ accepted' = [accepted EXCEPT ![r][m.v] =
                      [s \in Seqs |-> IF s \in new \/ (m.batches[s] # None /\ Bug # "keepPart")
                                       THEN m.batches[s] ELSE @[s]]]
    /\ votes' = IF Primary(m.v) = r THEN votes
                ELSE votes \cup {[phase |-> "prepare", r |-> r, v |-> m.v, s |-> s,
                                  d |-> m.batches[s]] : s \in new}

\* The primary of the view r asked for starts it, once.
StartView(r) ==
    LET v == view[r]
    IN
    /\ Primary(v) = r
    /\ (changing[r] /\ \A m \in newViews : m.v # v) \/ Bug = "secondNewView"
    /\ \E m \in ValidNewViews(v) :
        /\ newViews' = newViews \cup {m}
        /\ headers' = headers \cup {[v |-> v, s |-> s, d |-> m.batches[s]] :
                                      s \in {x \in Seqs : m.batches[x] # None}}
        /\ Enter(r, m)
    /\ UNCHANGED <<prepared, checkpoints, viewChanges, restarts>>

FollowView(r, v) ==
    /\ Primary(v) # r
    /\ v > view[r] \/ (v = view[r] /\ changing[r])
    /\ \E m \in NewViewsFor(v) : Enter(r, m)
    /\ UNCHANGED <<prepared, headers, checkpoints, viewChanges, newViews, restarts>>

\* A crash and a restart from the files. The checkpoint there is the newest
\* stable one or one before it. The votes for the batches accepted above it are
\* signed again.
Restart(r) ==
    /\ restarts < MaxRestarts
    /\ restarts' = restarts + 1
    /\ \E n \in 0..Len(stable[r]) :
        LET c == SubSeq(stable[r], 1, n)
            p == IF Bug = "forgetPrepared" THEN [s \in Seqs |-> NoCert] ELSE prepared[r]
            left == changing[r] /\ Bug # "forgetLeaving"
            v == IF changing[r] /\ ~left THEN view[r] - 1 ELSE view[r]
            again == {x \in Views \X Seqs :
                        x[2] > n /\ accepted[r][x[1]][x[2]] # None /\ Primary(x[1]) # r}
        IN /\ Every > 0 => n % Every = 0
           /\ votes' = votes \cup {[phase |-> "prepare", r |-> r, v |-> x[1], s |-> x[2],
                                    d |-> accepted[r][x[1]][x[2]]] : x \in again}
           /\ stable' = [stable EXCEPT ![r] = c]
           /\ done' = [done EXCEPT ![r] = c]
           /\ prepared' = [prepared EXCEPT ![r] = p]
           /\ accepted' = IF Bug = "forgetAccepted"
                          THEN [accepted EXCEPT ![r] = [w \in Views |-> [s \in Seqs |-> None]]]
                          ELSE IF Bug = "forgetNewView" /\ Primary(view[r]) = r
                          THEN [accepted EXCEPT ![r][view[r]] = [s \in Seqs |-> None]]
                          ELSE accepted
           /\ view' = [view EXCEPT ![r] = v]
           /\ changing' = [changing EXCEPT ![r] = left]
           /\ viewChanges' = IF left THEN viewChanges \cup {ViewChange(r, v, c, p)}
                             ELSE viewChanges
    /\ UNCHANGED <<headers, checkpoints, newViews, executed>>

Next ==
    \E r \in Correct :
        \/ \E d \in Batches : Propose(r, d)
        \/ \E s \in Seqs, d \in Digests : Accept(r, s, d)
        \/ \E v \in Views, s \in Seqs : Prepare(r, v, s)
        \/ Execute(r)
        \/ MakeStable(r)
        \/ \E v \in Views : Leave(r, v)
        \/ StartView(r)
        \/ \E v \in Views : FollowView(r, v)
        \/ Restart(r)

Spec == Init /\ [][Next]_vars

\* Batches stand for each other, and so do correct replicas that lead no view.
Followers == Correct \ {Leaders[i] : i \in 1..MaxView + 1}
Symmetry == {p @@ q : p \in Permutations(Followers), q \in Permutations(Batches)}

----------------------------------------------------------------------------
(* Properties *)

TypeOK ==
    /\ view \in [Correct -> Views]
    /\ changing \in [Correct -> BOOLEAN]
    /\ accepted \in [Correct -> [Views -> [Seqs -> Digests \cup {None}]]]
    /\ prepared \in [Correct -> [Seqs -> [v : -1..MaxView, d : Digests \cup {None}]]]
    /\ \A r \in Correct : done[r] \in States /\ stable[r] \in States
    /\ headers \subseteq [v : Views, s : Seqs, d : Digests]
    /\ votes \subseteq [phase : {"prepare", "commit"}, r : Correct, v : Views, s : Seqs,
                        d : Digests]
    /\ checkpoints \subseteq [r : Correct, state : States]
    /\ restarts \in 0..MaxRestarts
    /\ executed \subseteq [s : Seqs, d : Digests]

\* No two correct replicas ever execute different batches at one number, and
\* none executes another one after a restart.
Agreement == \A a, b \in executed : a.s = b.s => a.d = b.d

\* Nobody executes a request that no client signed.
OnlySigned == \A a \in executed : a.d # Forged

\* A replica never signs two votes of one kind for a view and number.
OneVote ==
    \A a, b \in votes :
        a.phase = b.phase /\ a.r = b.r /\ a.v = b.v /\ a.s = b.s => a.d = b.d

\* Whoever asks for a view tells of every commit it signed in an earlier one:
\* it is below its checkpoint, or shown by a certificate as new or newer.
CommitsTold ==
    \A m \in viewChanges, a \in votes :
        a.phase = "commit" /\ a.r = m.r /\ a.v < m.v =>
            \/ a.s <= Len(m.stable)
            \/ \E c \in m.certs : c.s = a.s /\ (c.v > a.v \/ (c.v = a.v /\ c.d = a.d))

\* No proof that the code accepts can be made against a correct replica: two
\* headers for one place, a header for a batch with a forged request, a vote
\* for a header the primary did not sign, two checkpoints for one number, and a
\* checkpoint against 2f + 1 others. (The liar's part of a quorum is always
\* there.) The sixth proof, a new view that its view changes do not determine,
\* cannot arise here: StartView signs no other, and what is valid stays valid.
NoProofAgainstCorrect ==
    /\ \A a, b \in headers : a.v = b.v /\ a.s = b.s => a.d = b.d
    /\ \A a \in headers : a.d # Forged
    /\ \A a \in votes : HeaderOk(a.v, a.s, a.d)
    /\ \A a, b \in checkpoints : a.r = b.r /\ Len(a.state) = Len(b.state) => a.state = b.state
    /\ \A a \in checkpoints, c \in Certified : Len(a.state) = Len(c) => a.state = c

\* A stable checkpoint holds what was executed.
StableIsExecuted ==
    \A r \in Correct : IsPrefix(stable[r], done[r]) /\ Entries(done[r]) \subseteq executed

----------------------------------------------------------------------------
(* Situations a model must reach to mean anything: each is stated as never *)
(* happening, and the check must refute it.                                *)

\* A batch decided in view 0 is decided again in a later one.
NeverCarriedOver ==
    ~\E a, b \in votes : a.phase = "commit" /\ b.phase = "commit" /\ a.s = b.s /\ a.d = b.d
        /\ a.v < b.v /\ CommittedOk(a.v, a.s, a.d) /\ CommittedOk(b.v, b.s, b.d)

\* The liar, as primary, has two correct replicas accept different batches.
NeverDivided ==
    ~\E a, b \in votes : a.phase = "prepare" /\ b.phase = "prepare" /\ a.v = b.v /\ a.s = b.s
        /\ a.d # b.d

\* After a restart and a change of view a batch is executed.
NeverAfterRestart ==
    ~(restarts > 0 /\ \E a \in votes : a.phase = "commit" /\ a.v > 0
        /\ CommittedOk(a.v, a.s, a.d))

\* A checkpoint is stable that a correct replica has not reached.
NeverBehind == ~\E r \in Correct : \E c \in Certified : Len(c) > Len(done[r])
=============================================================================
