---- MODULE Substring ----
\* SubSeq of a string past its end is an error in TLC.
EXTENDS Sequences
VARIABLE x
Init == x = SubSeq("ab", 1, 5)
Next == UNCHANGED x
====
