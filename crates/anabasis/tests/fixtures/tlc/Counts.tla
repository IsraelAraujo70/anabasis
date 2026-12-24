---- MODULE Counts ----
\* What Queue does, seen from far: how many jobs are done.
EXTENDS Naturals
CONSTANT Total
VARIABLE done
Init == done = 0
Next == done < Total /\ done' = done + 1
Spec == Init /\ [][Next]_done
====
