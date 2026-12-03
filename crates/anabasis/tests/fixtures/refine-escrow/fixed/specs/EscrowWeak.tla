---- MODULE EscrowWeak ----
VARIABLE state
vars == <<state>>

States == {"OPEN", "FUNDED", "RELEASED", "REFUNDED"}

TypeOK == state \in States \cup {"absent"}

Init == state = "absent"

Create == state = "absent" /\ state' = "OPEN"
AnyTransition == state \in States /\ state' \in States

Next == Create \/ AnyTransition
====
