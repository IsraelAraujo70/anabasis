---- MODULE AliasUnderscore ----
\* ALIAS with an identifier starting with _ (_format) is refused.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Shown == [_format |-> "%s = %s", val |-> x]
====
