---- MODULE ViewProp ----
\* VIEW combined with a temporal PROPERTY (lasso length differs between TLC and checker).
EXTENDS Naturals
VARIABLES a, b
Init == a = 0 /\ b = 0
Next == a' = (a + 1) % 3 /\ b' \in {0, 1, 2}
Spec == Init /\ [][Next]_<<a, b>> /\ WF_<<a, b>>(Next)
View == a
Often == []<>(b = 2)
====
