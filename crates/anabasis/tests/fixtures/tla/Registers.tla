---- MODULE Registers ----
\* TLCGet("distinct") and the integer registers run as on TLC.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0 /\ TLCSet(1, 0)
Next == x < 3 /\ TLCGet("distinct") < 100 /\ TLCSet(1, TLCGet(1) + 1) /\ x' = TLCGet(1)
Inv == x < 3
====
