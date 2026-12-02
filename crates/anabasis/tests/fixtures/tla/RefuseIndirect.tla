---- MODULE RefuseIndirect ----
\* Uses Injection (plain TLA+ in Functions), which reaches uncompared native IsInjective.
EXTENDS Naturals, Functions
VARIABLE f
Init == f \in Injection({1}, {1, 2})
Next == UNCHANGED f
====
