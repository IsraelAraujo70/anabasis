---- MODULE RefuseInstance ----
\* Uses FoldBag through a named INSTANCE of BagsExt.
EXTENDS Naturals, Bags
B == INSTANCE BagsExt
VARIABLE n
Init == n = B!FoldBag(+, 0, SetToBag({1, 2}))
Next == UNCHANGED n
====
