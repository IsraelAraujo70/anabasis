---- MODULE TlapsHolds ----
\* A counter spec with TLAPS theorems and proofs.
EXTENDS Naturals, TLAPS, NaturalsInduction, WellFoundedInduction,
        FiniteSetTheorems, SequenceTheorems, FunctionTheorems
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Small == x < 3

THEOREM InitOk == Init => Small
  BY Zenon DEF Init, Small

THEOREM StepOk == Small /\ Next => Small'
  BY SMT DEF Next, Small

THEOREM Arith == 1 + 1 = 2
  OBVIOUS

THEOREM UsesInd == TRUE
<1>1. TRUE
  BY DEF NatInductiveDefHypothesis
<1> QED
  BY <1>1
====
