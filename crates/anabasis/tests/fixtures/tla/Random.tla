---- MODULE Random ----
\* The first value is drawn at random: TLC's count changes from run to run.
\* (RandomElement in this comment is not a use.)
EXTENDS Naturals, Helper
VARIABLE x
Init == x = RandomElement(0..9)
Next == UNCHANGED x
====
