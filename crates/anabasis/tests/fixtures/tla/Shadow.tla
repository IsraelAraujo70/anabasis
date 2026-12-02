---- MODULE Shadow ----
\* Declares a module named Helper, and extends Helper: the checker loads Helper.tla.
EXTENDS Naturals, Helper
VARIABLE x
Init == x = 0
Next == UNCHANGED x
====
---- MODULE Helper ----
====
