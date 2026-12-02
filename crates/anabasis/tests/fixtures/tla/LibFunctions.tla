---- MODULE LibFunctions ----
\* Uses Range, AntiFunction and FoldFunctionOnSet to evolve state.
EXTENDS Naturals, Functions
VARIABLE f
Init == f = [k \in {1, 2} |-> k]
Next ==
    LET s == FoldFunctionOnSet(+, 0, f, {1, 2})
        inv == AntiFunction(f)
    IN IF s < 6
       THEN f' = [k \in {1, 2} |-> IF k = 1 THEN inv[f[1]] + 1 ELSE f[2] + 1]
       ELSE UNCHANGED f
Inv == \A v \in Range(f) : v \in 1..4
====
