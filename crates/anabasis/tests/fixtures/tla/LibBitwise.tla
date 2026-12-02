---- MODULE LibBitwise ----
\* Uses Bitwise &, | and ^^ (which call compared And, Or and Xor).
EXTENDS Naturals, Bitwise
VARIABLE x
Init == x = 5
Next == x' = (x ^^ 3) \/ x' = (x & 3) \/ x' = (x | 2)
Inv == x \in 0..7
====
