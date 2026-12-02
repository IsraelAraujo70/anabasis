---- MODULE Picked ----
\* The configuration substitutes RandomElement for Pick.
EXTENDS Naturals, TLC
CONSTANT Pick(_)
VARIABLE x
Init == x = Pick(0..9)
Next == UNCHANGED x
====
