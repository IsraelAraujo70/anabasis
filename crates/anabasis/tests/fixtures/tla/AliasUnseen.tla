---- MODULE AliasUnseen ----
\* The ALIAS names a definition of an instantiated module, which the spec
\* sees only as I!Shown.
EXTENDS Naturals
VARIABLE x
I == INSTANCE AliasUnseenInner
Init == x = 0
Next == x < 3 /\ x' = x + 1
Small == x < 3
====
