---- MODULE SubstringIn ----
\* SubSeq of a string within its bounds.
EXTENDS Sequences
VARIABLE x
Init == x = SubSeq("abc", 2, 3)
Next == UNCHANGED x
Inv == x = "bc"
====
