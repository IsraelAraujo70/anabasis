---- MODULE Ext ----
\* TLCExt is not in TLC 1.7.4.
EXTENDS Naturals, TLCExt
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
====
