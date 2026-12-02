---- MODULE TlcGetConfig ----
\* TLCGet("config") differs under -workers N and stays refused.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0
Next == x' = (x + 1) % 3
Inv == TLCGet("config").worker >= 1
====
