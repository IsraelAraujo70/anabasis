---- MODULE AliasViolation ----
\* Counter violating Small with an ALIAS printing computed fields.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Small == x < 3
Shown == [val |-> x, doubled |-> x * 2]
====
