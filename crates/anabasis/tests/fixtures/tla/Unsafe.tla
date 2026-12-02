---- MODULE Unsafe ----
\* The counter passes the bound its invariant sets.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 5 /\ x' = x + 1
Small == x < 3
====
