---- MODULE ProofOnlyOp ----
\* Names uncompared native operators only in a proof: not evaluated by TLC.
EXTENDS Naturals, Functions, SequencesExt, TLAPS
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Small == x < 3

THEOREM ProofUsesUncompared == TRUE
<1>1. SetToSeq({1}) = <<1>> /\ IsInjective(<<1>>)
  BY SMT DEF SetToSeq, IsInjective
<1> QED
  BY <1>1
====
