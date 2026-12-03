---- MODULE RefuseCfgOp ----
\* Substitutes refused native FoldBag for a constant in the configuration.
EXTENDS Naturals, Bags, BagsExt
CONSTANT Fold(_, _, _)
VARIABLE n
Init == n = Fold(+, 0, SetToBag({1, 2}))
Next == UNCHANGED n
====
