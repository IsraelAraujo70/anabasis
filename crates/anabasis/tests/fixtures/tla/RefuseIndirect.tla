---- MODULE RefuseIndirect ----
\* Uses SumBag (plain TLA+ in BagsExt), which reaches refused native FoldBag.
EXTENDS Naturals, Bags, BagsExt
VARIABLE n
Init == n = SumBag(SetToBag({1, 2}))
Next == UNCHANGED n
====
