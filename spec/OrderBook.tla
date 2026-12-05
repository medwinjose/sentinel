----------------------------- MODULE OrderBook -----------------------------
(***************************************************************************)
(* The limit order book of engine/crates/core/src/book.rs as its callers   *)
(* see it: each step is one call of add_limit_order or cancel_order.       *)
(*                                                                         *)
(* The book is the sequence of resting orders in arrival order. An         *)
(* incoming order is matched against the opposite side, best price first   *)
(* and, at one price, earliest arrival first; each fill trades at the      *)
(* resting order's price; what remains rests. Price levels, the slab and   *)
(* the id index of the implementation are not modelled: only what the     *)
(* calls return and which orders rest, in which priority.                  *)
(*                                                                         *)
(* Bug plants a known error, so that a check can show that the property    *)
(* meant to catch it does: "none" is the book as implemented.              *)
(* CancelWeight repeats the cancel action so that TLC's simulation mode,   *)
(* which picks among actions uniformly, cancels more often; it is 1 when   *)
(* the model is checked and changes no reachable state.                    *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS Ids, Owners, Prices, Quantities, MaxSteps, Bug, CancelWeight

Sides == {"bid", "ask"}
Errors == {"none", "InvalidPrice", "InvalidQuantity", "DuplicateOrderId", "OrderNotFound"}

VARIABLES book, last, steps
vars == <<book, last, steps>>

Order == [id: Ids, owner: Owners, side: Sides, price: Prices, qty: Quantities]
Resting == [id: Ids, owner: Owners, side: Sides, price: Prices, qty: Quantities]
Trade == [maker: Ids, taker: Ids, makerOwner: Owners, takerOwner: Owners,
          takerSide: Sides, price: Prices, qty: Quantities]

Opp(s) == IF s = "bid" THEN "ask" ELSE "bid"
Min(a, b) == IF a < b THEN a ELSE b

\* An incoming order on side s with limit p trades at price q.
CrossesAt(s, p, q) == IF s = "bid" THEN p >= q ELSE p <= q
Crosses(o, q) ==
    IF Bug = "strictCross"
    THEN IF o.side = "bid" THEN o.price > q ELSE o.price < q
    ELSE CrossesAt(o.side, o.price, q)

\* Price q is better than price r for resting orders of side s.
Better(s, q, r) == IF s = "bid" THEN q > r ELSE q < r

\* Resting order i is ahead of resting order j of the same side.
Ahead(b, i, j) ==
    \/ Better(b[i].side, b[i].price, b[j].price)
    \/ b[i].price = b[j].price /\ i < j

Remove(s, i) == SubSeq(s, 1, i - 1) \o SubSeq(s, i + 1, Len(s))

\* Position of the resting order with this id (0 when none rests).
Idx(b, id) == IF \E i \in 1..Len(b) : b[i].id = id
              THEN CHOOSE i \in 1..Len(b) : b[i].id = id
              ELSE 0
Qty(b, id) == IF Idx(b, id) = 0 THEN 0 ELSE b[Idx(b, id)].qty

RECURSIVE SeqSum(_)
SeqSum(s) == IF s = <<>> THEN 0 ELSE Head(s) + SeqSum(Tail(s))
TradedQty(ts) == SeqSum([k \in 1..Len(ts) |-> ts[k].qty])
MakerQty(ts, id) == SeqSum([k \in 1..Len(ts) |-> IF ts[k].maker = id THEN ts[k].qty ELSE 0])
Makers(ts) == {ts[k].maker : k \in 1..Len(ts)}

\* The resting order the incoming order trades with next, among cand.
Pick(cand, b) ==
    CHOOSE i \in cand : \A j \in cand \ {i} :
        IF Bug = "lifo"
        THEN Better(b[i].side, b[i].price, b[j].price) \/ (b[i].price = b[j].price /\ i > j)
        ELSE Ahead(b, i, j)

\* <<book after matching, trades, quantity left>> for incoming order o.
RECURSIVE Match(_, _, _)
Match(o, b, ts) ==
    LET cand == {i \in 1..Len(b) : /\ b[i].side = Opp(o.side)
                                   /\ b[i].qty >= 1
                                   /\ Crosses(o, b[i].price)}
    IN IF o.qty = 0 \/ cand = {}
       THEN <<b, ts, o.qty>>
       ELSE LET i == Pick(cand, b)
                r == b[i]
                f == Min(o.qty, r.qty)
                t == [maker |-> r.id, taker |-> o.id,
                      makerOwner |-> IF Bug = "swapOwners" THEN o.owner ELSE r.owner,
                      takerOwner |-> IF Bug = "swapOwners" THEN r.owner ELSE o.owner,
                      takerSide |-> o.side,
                      price |-> IF Bug = "takerPrice" THEN o.price ELSE r.price,
                      qty |-> f]
                left == IF Bug = "noReduce" THEN r.qty ELSE r.qty - f
                b2 == IF r.qty = f /\ Bug # "keepFilled" THEN Remove(b, i)
                      ELSE IF r.qty > f /\ Bug = "requeuePartial"
                           THEN Append(Remove(b, i), [r EXCEPT !.qty = left])
                           ELSE [b EXCEPT ![i].qty = left]
            IN Match([o EXCEPT !.qty = o.qty - f], b2, Append(ts, t))

NoOutcome == [kind |-> "init", id |-> 0, owner |-> 0, side |-> "none", price |-> 0,
              qty |-> 0, error |-> "none", trades |-> <<>>]
Outcome(kind, o, error, trades) ==
    [kind |-> kind, id |-> o.id, owner |-> o.owner, side |-> o.side, price |-> o.price,
     qty |-> o.qty, error |-> error, trades |-> trades]

Init == /\ book = <<>>
        /\ last = NoOutcome
        /\ steps = 0

Submit(o) ==
    /\ steps < MaxSteps
    /\ steps' = steps + 1
    /\ IF o.price < 1 THEN /\ last' = Outcome("submit", o, "InvalidPrice", <<>>)
                           /\ UNCHANGED book
       ELSE IF o.qty < 1 THEN /\ last' = Outcome("submit", o, "InvalidQuantity", <<>>)
                              /\ UNCHANGED book
       ELSE IF Idx(book, o.id) # 0 THEN /\ last' = Outcome("submit", o, "DuplicateOrderId", <<>>)
                                       /\ UNCHANGED book
       ELSE LET m == Match(o, book, <<>>)
            IN /\ book' = IF m[3] > 0 THEN Append(m[1], [o EXCEPT !.qty = m[3]]) ELSE m[1]
               /\ last' = Outcome("submit", o, "none", m[2])

Cancel(id) ==
    LET c == [id |-> id, owner |-> 0, side |-> "none", price |-> 0, qty |-> 0]
        i == Idx(book, id)
    IN /\ steps < MaxSteps
       /\ steps' = steps + 1
       /\ IF i = 0
          THEN /\ last' = Outcome("cancel", c, "OrderNotFound", <<>>)
               /\ UNCHANGED book
          ELSE /\ last' = Outcome("cancel", c, "none", <<>>)
               /\ book' = IF Bug = "cancelLevel"
                          THEN SelectSeq(book, LAMBDA r : ~(r.side = book[i].side /\ r.price = book[i].price))
                          ELSE Remove(book, i)

Next == \/ \E o \in Order : Submit(o)
        \/ \E id \in Ids, w \in 1..CancelWeight : Cancel(id)

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* State invariants. *)

TypeOK == /\ book \in Seq(Resting)
          /\ steps \in 0..MaxSteps
          /\ last.error \in Errors
          /\ \A k \in 1..Len(last.trades) : last.trades[k] \in Trade

RestingValid == \A i \in 1..Len(book) : book[i].price >= 1 /\ book[i].qty >= 1

UniqueIds == \A i, j \in 1..Len(book) : i # j => book[i].id # book[j].id

NoCrossedBook ==
    \A i, j \in 1..Len(book) :
        (book[i].side = "bid" /\ book[j].side = "ask") => book[i].price < book[j].price

-----------------------------------------------------------------------------
(* Properties of each step, stated from the book before (book), the book   *)
(* after (book') and what the call returned (last'), not from Match.       *)

Accepted == last'.kind = "submit" /\ last'.error = "none"
In == last'
Ts == last'.trades

\* Every lot of the incoming order is traded or rests; every resting
\* order loses exactly the lots it traded as maker.
Conservation ==
    Accepted =>
        /\ Qty(book, In.id) = 0
        /\ In.qty = TradedQty(Ts) + Qty(book', In.id)
        /\ \A id \in Ids \ {In.id} : Qty(book, id) = Qty(book', id) + MakerQty(Ts, id)
        /\ \A k \in 1..Len(Ts) : Ts[k].qty >= 1

\* No resting order ahead of a filled maker in price-time priority is left
\* untouched while it crosses, and the fills come in priority order.
PriorityRespected ==
    Accepted =>
        /\ \A k \in 1..Len(Ts) : \A i \in 1..Len(book) :
               LET m == Idx(book, Ts[k].maker)
               IN (/\ m # 0
                   /\ book[i].side = book[m].side
                   /\ CrossesAt(In.side, In.price, book[i].price)
                   /\ book[i].id \notin Makers(Ts)) => ~Ahead(book, i, m)
        /\ \A k \in 1..(Len(Ts) - 1) :
               Ahead(book, Idx(book, Ts[k].maker), Idx(book, Ts[k + 1].maker))

TradeAtMakerPrice ==
    Accepted =>
        \A k \in 1..Len(Ts) :
            /\ Idx(book, Ts[k].maker) # 0
            /\ Ts[k].price = book[Idx(book, Ts[k].maker)].price
            /\ book[Idx(book, Ts[k].maker)].side = Opp(In.side)

TradeWithinLimit ==
    Accepted => \A k \in 1..Len(Ts) : CrossesAt(In.side, In.price, Ts[k].price)

OwnersAttributed ==
    Accepted =>
        \A k \in 1..Len(Ts) :
            /\ Ts[k].makerOwner = book[Idx(book, Ts[k].maker)].owner
            /\ Ts[k].takerOwner = In.owner
            /\ Ts[k].taker = In.id
            /\ Ts[k].takerSide = In.side

\* Orders present before and after keep their relative arrival order, and an
\* order that comes to rest is the latest arrival.
TimePriorityKept ==
    /\ \A x, y \in Ids :
           (Idx(book, x) # 0 /\ Idx(book, y) # 0 /\ Idx(book', x) # 0 /\ Idx(book', y) # 0) =>
               (Idx(book, x) < Idx(book, y) <=> Idx(book', x) < Idx(book', y))
    /\ (Accepted /\ Qty(book', In.id) > 0) => Idx(book', In.id) = Len(book')

\* A cancel removes that order and changes nothing else.
CancelExact ==
    (last'.kind = "cancel" /\ last'.error = "none") =>
        /\ Qty(book, In.id) > 0
        /\ Qty(book', In.id) = 0
        /\ \A id \in Ids \ {In.id} : Qty(book', id) = Qty(book, id)

RejectsChangeNothing ==
    last'.error \notin {"none"} => book' = book /\ Ts = <<>>

\* The step properties as temporal formulas, for TLC's PROPERTY entries.
AlwaysConservation == [][Conservation]_vars
AlwaysPriorityRespected == [][PriorityRespected]_vars
AlwaysTradeAtMakerPrice == [][TradeAtMakerPrice]_vars
AlwaysTradeWithinLimit == [][TradeWithinLimit]_vars
AlwaysOwnersAttributed == [][OwnersAttributed]_vars
AlwaysTimePriorityKept == [][TimePriorityKept]_vars
AlwaysCancelExact == [][CancelExact]_vars
AlwaysRejectsChangeNothing == [][RejectsChangeNothing]_vars
=============================================================================
