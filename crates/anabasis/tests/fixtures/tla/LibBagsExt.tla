---- MODULE LibBagsExt ----
\* Uses BagAdd and BagRemove on a multiset.
EXTENDS Naturals, Bags, BagsExt
VARIABLE b
Init == b = EmptyBag
Next ==
    \/ (BagCardinality(b) < 2 /\ b' = BagAdd(b, "a"))
    \/ (b' = BagRemove(b, "a"))
Inv == BagCardinality(b) <= 2
====
