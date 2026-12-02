---- MODULE Wide ----
\* Many states per level, so several workers share a level.
EXTENDS Naturals
VARIABLES a, b
Init == a = 0 /\ b = 0
Next == \/ a < 30 /\ a' = a + 1 /\ UNCHANGED b
        \/ b < 30 /\ b' = b + 1 /\ UNCHANGED a
Small == a + b < 50
====
