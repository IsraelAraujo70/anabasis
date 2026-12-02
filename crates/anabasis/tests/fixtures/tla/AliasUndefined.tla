---- MODULE AliasUndefined ----
\* Violation with an ALIAS naming an operator not defined in the spec.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Small == x < 3
====
