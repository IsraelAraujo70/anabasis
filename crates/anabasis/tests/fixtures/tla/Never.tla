---- MODULE Never ----
\* x flips between 0 and 1 forever, so it never reaches 2.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = 1 - x
Spec == Init /\ [][Next]_x /\ WF_x(Next)
ReachesTwo == <>(x = 2)
====
