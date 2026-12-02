---- MODULE AliasEvalErr ----
\* Violation whose ALIAS fails to evaluate.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Small == x < 3
Broken == [bad |-> 1 \div 0]
====
