---- MODULE EscrowStrong ----
VARIABLE state
vars == <<state>>

States == {"OPEN", "FUNDED", "RELEASED", "REFUNDED"}
Terminal == {"RELEASED", "REFUNDED"}

TypeOK == state \in States \cup {"absent"}

Init == state = "absent"

Create == state = "absent" /\ state' = "OPEN"
Fund == state = "OPEN" /\ state' = "FUNDED"
Release == state = "FUNDED" /\ state' = "RELEASED"
Refund == state \in {"OPEN", "FUNDED"} /\ state' = "REFUNDED"

Next == Create \/ Fund \/ Release \/ Refund
Spec == Init /\ [][Next]_vars
====
