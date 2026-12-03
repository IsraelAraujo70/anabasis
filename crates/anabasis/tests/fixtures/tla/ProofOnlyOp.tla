---- MODULE ProofOnlyOp ----
\* Names refused native operators only in a proof: not evaluated by TLC.
EXTENDS Naturals, Bags, BagsExt, SequencesExt, TLAPS
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Small == x < 3

THEOREM ProofUsesUncompared == TRUE
<1>1. FoldBag(+, 0, SetToBag({1})) = 1 /\ ReplaceAllSubSeqs(<<1>>, <<1>>, <<1>>) = <<1>>
  BY SMT DEF FoldBag, ReplaceAllSubSeqs
<1> QED
  BY <1>1
====
