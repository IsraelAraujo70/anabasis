---- MODULE TheoremRefOp ----
\* A named theorem referenced by a definition is evaluated, so its uncompared op is refused.
EXTENDS Naturals, Functions
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
THEOREM Helper == IsInjective(<<1, 2>>)
Inv == Helper /\ x < 3
====
