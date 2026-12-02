---- MODULE BoundInAction ----
\* The same bound inside the action: TLC cannot rebuild the counterexample.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0
UnderBound == TLCGet("distinct") < 3
Next == UnderBound /\ x' = x + 1
====
