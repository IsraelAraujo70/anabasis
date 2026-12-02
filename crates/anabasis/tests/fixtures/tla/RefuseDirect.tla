---- MODULE RefuseDirect ----
\* Uses SetToSeq directly, which is overridden natively and not compared with TLC.
EXTENDS Naturals, SequencesExt
VARIABLE s
Init == s = SetToSeq({1, 2})
Next == UNCHANGED s
====
