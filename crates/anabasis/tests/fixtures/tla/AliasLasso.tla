---- MODULE AliasLasso ----
\* Liveness violation with an ALIAS referencing primed variables.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = 1 - x
Spec == Init /\ [][Next]_x /\ WF_x(Next)
Live == <>(x = 2)
Shown == [cur |-> x, nxt |-> x']
====
