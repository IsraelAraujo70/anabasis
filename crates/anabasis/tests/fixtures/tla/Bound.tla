---- MODULE Bound ----
\* A bound on the distinct states, as the models anabasis generates have: it stops the search.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0
Next == x' = x + 1
UnderBound == TLCGet("distinct") < 3
====
