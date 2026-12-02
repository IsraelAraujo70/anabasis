---- MODULE RefuseCfgOp ----
\* Substitutes uncompared native IsInjective for a constant in the configuration.
EXTENDS Naturals, Functions
CONSTANT Check(_)
VARIABLE b
Init == b = Check(<<1, 2>>)
Next == UNCHANGED b
====
