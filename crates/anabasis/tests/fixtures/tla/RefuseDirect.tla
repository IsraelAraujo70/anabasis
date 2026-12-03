---- MODULE RefuseDirect ----
\* Uses ReplaceAllSubSeqs directly, which stays refused (diverges from TLC on sequences).
EXTENDS Naturals, SequencesExt
VARIABLE s
Init == s = ReplaceAllSubSeqs(<<9>>, <<2, 3>>, <<1, 2, 3, 4>>)
Next == UNCHANGED s
====
