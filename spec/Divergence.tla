---------------------------- MODULE Divergence ----------------------------
(***************************************************************************)
(* The divergence check of engine/crates/gateway/src/replication.rs:       *)
(* replicas apply the committed log in order and report a hash of their    *)
(* state every K records; a checkpoint is decided once every voting        *)
(* replica has reported it; a hash held by a strict majority of the voters *)
(* is agreed, and every voter that reported another hash is flagged and    *)
(* rebuilt from a replica that reported the agreed hash; without a strict  *)
(* majority nobody is flagged. A rebuilt replica votes again from the      *)
(* checkpoints after the state it received; its reports for later          *)
(* checkpoints that were not yet decided are discarded.                    *)
(*                                                                         *)
(* A replica's state is the number of records applied and the fault it     *)
(* carries ("None" when every record was applied correctly); its hash is   *)
(* that pair, so two replicas with the same fault at the same point have   *)
(* the same hash. A replica misapplies at most once; at most MaxFaulty     *)
(* replicas do.                                                            *)
(*                                                                         *)
(* Not modelled: crashes and replay, damaged frames and resends, the       *)
(* transfer of a state in several messages (a rebuild is one step).        *)
(*                                                                         *)
(* Bug plants a known error; "none" is the monitor as implemented.         *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS Replicas, LogLen, K, MaxFaulty, FaultKinds, None, Bug

VARIABLES
    st,          \* replica -> [n, fault]
    faulty,      \* replicas that misapplied a record
    votesAfter,  \* replica -> it votes on checkpoints after this index
    reports,     \* set of [c, r, h]: replica r reported hash h at checkpoint c
    decided,     \* set of [c, h]: checkpoint c decided, agreed hash h (None: no majority)
    flagged,     \* set of [c, r, h]: replica r flagged at c for hash h
    rebuilds     \* set of [c, r, src, srcHash]: r rebuilt at c from src

vars == <<st, faulty, votesAfter, reports, decided, flagged, rebuilds>>

Checkpoints == {c \in 1..LogLen : c % K = 0}
Correct(c) == [n |-> c, fault |-> None]

Init ==
    /\ st = [r \in Replicas |-> [n |-> 0, fault |-> None]]
    /\ faulty = {}
    /\ votesAfter = [r \in Replicas |-> 0]
    /\ reports = {}
    /\ decided = {}
    /\ flagged = {}
    /\ rebuilds = {}

\* Replica r applies its next record, correctly or with fault f, and reports
\* its hash when it reaches a checkpoint.
ApplyAs(r, f) ==
    LET new == [n |-> st[r].n + 1, fault |-> f] IN
    /\ st[r].n < LogLen
    /\ st' = [st EXCEPT ![r] = new]
    /\ reports' = IF new.n \in Checkpoints
                  THEN reports \cup {[c |-> new.n, r |-> r, h |-> new]} ELSE reports

Apply(r) ==
    /\ ApplyAs(r, st[r].fault)
    /\ UNCHANGED <<faulty, votesAfter, decided, flagged, rebuilds>>

Misapply(r, f) ==
    /\ r \notin faulty
    /\ Cardinality(faulty) < MaxFaulty
    /\ st[r].fault = None
    /\ ApplyAs(r, f)
    /\ faulty' = faulty \cup {r}
    /\ UNCHANGED <<votesAfter, decided, flagged, rebuilds>>

Voters(c) == {r \in Replicas : votesAfter[r] < c}
Reported(c, r) == {x \in reports : x.c = c /\ x.r = r}
HashOf(c, r) == (CHOOSE x \in Reported(c, r) : TRUE).h
Count(c, h) == Cardinality({r \in Voters(c) : HashOf(c, r) = h})

\* The monitor decides checkpoint c, the earliest one not decided, once
\* every voter has reported it.
Decide(c) ==
    LET vs == Voters(c)
        hs == {HashOf(c, r) : r \in vs}
        strict == {h \in hs : 2 * Count(c, h) > Cardinality(vs)}
        plural == {h \in hs : \A g \in hs : Count(c, h) >= Count(c, g)}
        winners == IF Bug = "plurality" THEN plural ELSE strict
    IN
    /\ c \in Checkpoints
    /\ ~\E d \in decided : d.c = c
    /\ \A e \in Checkpoints : e < c => \E d \in decided : d.c = e
    /\ vs # {}
    /\ \A r \in vs : Reported(c, r) # {}
    /\ IF winners = {}
       THEN /\ decided' = decided \cup {[c |-> c, h |-> None]}
            /\ UNCHANGED <<st, votesAfter, reports, flagged, rebuilds>>
       ELSE \E agreed \in winners :
            LET bad == IF Bug = "noFlag" THEN {}
                       ELSE {r \in vs : HashOf(c, r) # agreed}
                good == {r \in vs : HashOf(c, r) = agreed}
                sources == IF Bug = "anySource" THEN Replicas ELSE good
            IN
            /\ decided' = decided \cup {[c |-> c, h |-> agreed]}
            /\ flagged' = flagged \cup {[c |-> c, r |-> r, h |-> HashOf(c, r)] : r \in bad}
            /\ \E src \in sources \ bad :
                 /\ st' = [r \in Replicas |-> IF r \in bad THEN st[src] ELSE st[r]]
                 /\ votesAfter' = [r \in Replicas |->
                                     IF r \in bad THEN st[src].n ELSE votesAfter[r]]
                 /\ rebuilds' = rebuilds \cup
                       {[c |-> c, r |-> r, src |-> src,
                         srcHash |-> IF Reported(c, src) = {} THEN None
                                     ELSE HashOf(c, src)] : r \in bad}
                 /\ reports' = {x \in reports : ~(x.r \in bad /\ x.c > c)}
    /\ UNCHANGED faulty

Next ==
    \/ \E r \in Replicas : Apply(r)
    \/ \E r \in Replicas, f \in FaultKinds : Misapply(r, f)
    \/ \E c \in Checkpoints : Decide(c)

Spec == Init /\ [][Next]_vars

----------------------------------------------------------------------------
(* Properties *)

Faulty(c, h) == h # Correct(c)

\* No replica is flagged for a correct hash.
NoFalseFlag == \A f \in flagged : Faulty(f.c, f.h)

\* A replica that reported a wrong hash at a checkpoint agreed on the
\* correct hash is flagged there.
Detection ==
    \A d \in decided, x \in reports :
        x.c = d.c /\ d.h = Correct(d.c) /\ Faulty(x.c, x.h) /\ x.r \in Voters(d.c)
            => \E f \in flagged : f.c = d.c /\ f.r = x.r

\* Without a strict majority nobody is flagged.
NoMajorityNoFlag == \A d \in decided : d.h = None => ~\E f \in flagged : f.c = d.c

\* A rebuild copies the state of a replica that reported the agreed hash.
RebuiltFromAgreed ==
    \A b \in rebuilds : \E d \in decided : d.c = b.c /\ d.h = b.srcHash

\* An agreed hash is the correct one.
AgreedCorrect == \A d \in decided : d.h # None => d.h = Correct(d.c)
=============================================================================
