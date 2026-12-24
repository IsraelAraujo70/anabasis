---- MODULE Values ----
\* One step per operator family: the states are the values the checker computes.
EXTENDS Integers, Sequences, FiniteSets, TLC

CONSTANTS a, b, c

VARIABLES step, value

Names == {"b", "a", "ab", "B", "", "a_1"}

fact[n \in 0..6] == IF n = 0 THEN 1 ELSE n * fact[n - 1]

Values(n) ==
    CASE n = 0 -> SUBSET {a, b, c}
      [] n = 1 -> [{a, b} -> {1, 2, 3}]
      [] n = 2 -> [x : {a, b}, y : BOOLEAN]
      [] n = 3 -> {CHOOSE s \in Names \ S : TRUE : S \in SUBSET {"", "a", "B"}}
      [] n = 4 -> {<<i \div 3, i % 3>> : i \in -4..4}
      [] n = 5 -> {fact[i] : i \in 0..6}
      [] n = 6 -> {<<1, 2>>, [i \in 1..2 |-> i], (1 :> 1 @@ 2 :> 2 @@ 1 :> 9)}
      [] n = 7 -> {SubSeq(<<a, b, c, a>>, i, j) : i \in 1..4, j \in 0..4}
      [] n = 8 -> {{x, y} : x \in {a, b, c}, y \in {a, b, c}} \ {{a}}
      [] n = 9 -> UNION {{<<x, y>> \in S \X S : x # y} : S \in {{1, 2}, {2, 3}}}
      [] n = 10 -> {[[i \in {a, b} |-> 0] EXCEPT ![x] = @ + 1, ![b] = @ + 2] : x \in {a, b}}
      [] OTHER -> {TLCEval(Cardinality([1..3 -> SUBSET {a, b}]))}

Init == step = 0 /\ value \in Values(0)
Next == step < 11 /\ step' = step + 1 /\ value' \in Values(step')
Spec == Init /\ [][Next]_<<step, value>>

Typed == step \in 0..11
====
