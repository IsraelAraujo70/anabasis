---- MODULE Stuck ----
\* No step leaves x = 2.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 2 /\ x' = x + 1
====
