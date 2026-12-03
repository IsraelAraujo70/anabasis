---- MODULE TheoremRefOp ----
\* A named theorem referenced by a definition is evaluated, so its refused op is refused.
EXTENDS Naturals, Bags, BagsExt
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
THEOREM Helper == FoldBag(+, 0, SetToBag({1, 2})) = 3
Inv == Helper /\ x < 3
====
