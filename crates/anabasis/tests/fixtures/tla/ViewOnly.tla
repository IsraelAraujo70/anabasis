---- MODULE ViewOnly ----
\* VIEW without a PROPERTY still runs as on TLC.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = x + 1
V == x % 2
Small == x < 3
====
