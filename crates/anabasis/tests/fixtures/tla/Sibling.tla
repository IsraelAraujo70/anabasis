---- MODULE Sibling ----
\* TLC 1.7.4 ignores the module after ====, so it cannot find Sub.
EXTENDS Sub
VARIABLE x
Init == x = V
Next == UNCHANGED x
====
---- MODULE Sub ----
V == 0
====
