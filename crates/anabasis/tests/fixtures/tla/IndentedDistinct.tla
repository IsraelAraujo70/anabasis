---- MODULE IndentedDistinct ----
\* Indented action right after an invariant must not inherit the invariant's role.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0
Inv == x < 5
  Next == TLCGet("distinct") < 3 /\ x' = x + 1
====
