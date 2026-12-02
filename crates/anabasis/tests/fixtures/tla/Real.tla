---- MODULE Real ----
\* TLC 1.7.4 does not evaluate 6 / 2; the checker does.
EXTENDS Reals
VARIABLE x
Init == x = 6 / 2
Next == UNCHANGED x
====
