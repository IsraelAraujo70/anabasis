---- MODULE TheoremInCfg ----
\* A named theorem listed as an INVARIANT: TLC rejects it with 151.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
THEOREM Small == x < 3
====
