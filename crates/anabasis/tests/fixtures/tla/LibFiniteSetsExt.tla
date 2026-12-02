---- MODULE LibFiniteSetsExt ----
\* Uses Max and Min to grow a set until Small is violated.
EXTENDS Naturals, FiniteSetsExt
VARIABLE s
Init == s = {1, 2}
Next == s' = s \cup {Max(s) + Min(s)}
Small == Max(s) < 5
====
