---- MODULE Big ----
\* TLC 1.7.4 stops on an integer past 2^31 - 1, and on a decimal.
EXTENDS Naturals
CONSTANT N
VARIABLE x
Init == x \in {3000000000, 1.5, N}
Next == UNCHANGED x
====
