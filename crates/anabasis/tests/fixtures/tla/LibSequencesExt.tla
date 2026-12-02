---- MODULE LibSequencesExt ----
\* Uses IsPrefix, IsStrictPrefix and RemoveAt on a shrinking queue.
EXTENDS Naturals, Sequences, SequencesExt
VARIABLE q
Init == q = <<1, 2, 3>>
Next == IF Len(q) > 0 THEN q' = RemoveAt(q, Len(q)) ELSE UNCHANGED q
Inv == IsPrefix(q, <<1, 2, 3>>) /\ (Len(q) < 3 => IsStrictPrefix(q, <<1, 2, 3>>))
====
