---- MODULE CfgGet ----
\* The configuration substitutes TLCGet for G.
EXTENDS Naturals, TLC
CONSTANT G(_)
VARIABLE x
Init == x = 0
Next == UNCHANGED x
Inv == G("level") < 10
====
