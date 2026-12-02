---- MODULE TlapsUnsafe ----
\* A counter spec extending TLAPS that violates its invariant.
EXTENDS Naturals, TLAPS, FiniteSetTheorems
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Small == x < 3
THEOREM T == 1 = 1
  OBVIOUS
====
