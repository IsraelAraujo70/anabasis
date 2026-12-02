---- MODULE Assumes ----
\* The configuration gives N a value its assumption rules out.
EXTENDS Naturals
CONSTANT N
ASSUME N > 5
VARIABLE x
Init == x = N
Next == UNCHANGED x
====
