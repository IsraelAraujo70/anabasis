---- MODULE Postcond ----
\* A counter with a postcondition: TLC 1.8.0 reads POSTCONDITION and disagrees with the checker.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Done == TRUE
====
