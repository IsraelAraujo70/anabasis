---- MODULE RefuseInstance ----
\* Uses IsInjective through a named INSTANCE of Functions.
EXTENDS Naturals
F == INSTANCE Functions
VARIABLE b
Init == b = F!IsInjective(<<1, 2>>)
Next == UNCHANGED b
====
