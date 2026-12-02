---- MODULE RefuseBitwiseNot ----
\* Uses Bitwise Not, which is overridden natively and not compared with TLC.
EXTENDS Naturals, Bitwise
VARIABLE x
Init == x = 5
Next == x' = Not(x)
====
