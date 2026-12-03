---- MODULE LedgerStrong ----
EXTENDS Integers
CONSTANT MAX_DELTA
VARIABLES state, balance
vars == <<state, balance>>

TypeOK ==
    /\ state \in {"absent", "ACTIVE", "CLOSED"}
    /\ balance \in Int

BalanceNonNegative == state # "absent" => balance >= 0
ClosedIsEmpty == state = "CLOSED" => balance = 0

Init == state = "absent" /\ balance = 0

Open ==
    /\ state = "absent"
    /\ state' = "ACTIVE"
    /\ balance' = 0

Credit ==
    /\ state = "ACTIVE"
    /\ \E amt \in 1..MAX_DELTA : balance' = balance + amt
    /\ UNCHANGED state

Debit ==
    /\ state = "ACTIVE"
    /\ \E amt \in 1..balance : balance' = balance - amt
    /\ UNCHANGED state

Close ==
    /\ state = "ACTIVE"
    /\ balance = 0
    /\ state' = "CLOSED"
    /\ UNCHANGED balance

Next == Open \/ Credit \/ Debit \/ Close
====
