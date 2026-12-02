---- MODULE AfterEnd ----
\* Text after ==== with decimals and big numbers is ignored as in TLC.
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Small == x < 3
====
Notes: version 1.3 and 10.1, id 3000000000, RandomElement, TLCGet("config").
