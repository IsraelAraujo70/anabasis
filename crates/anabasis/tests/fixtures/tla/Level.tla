---- MODULE Level ----
\* TLCGet("level") is not one of the keys compared with TLC.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Inv == TLCGet("level") < 10
====
