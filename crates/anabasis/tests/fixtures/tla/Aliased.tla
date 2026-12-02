---- MODULE Aliased ----
\* A counter that wraps: every state keeps the invariant.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Small == x < 3
Shown == [count |-> x]
====
