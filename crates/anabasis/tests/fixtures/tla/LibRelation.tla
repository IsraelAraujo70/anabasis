---- MODULE LibRelation ----
\* Uses IsStrictlyTotallyOrderedUnder from Relation.
EXTENDS Naturals, Relation
VARIABLE s
Init == s = {1}
Next ==
    IF s # {1, 2, 3}
    THEN \E n \in {2, 3} : n \notin s /\ s' = s \cup {n}
    ELSE UNCHANGED s
Inv == IsStrictlyTotallyOrderedUnder(<, s) /\ ~IsStrictlyTotallyOrderedUnder(<=, s)
====
