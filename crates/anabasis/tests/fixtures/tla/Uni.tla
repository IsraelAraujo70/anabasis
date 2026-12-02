---- MODULE Uni ----
\* Unicode operators: TLC 1.7.4 does not lex them (a comment may: café).
EXTENDS Naturals
VARIABLE x
Init ≜ x = 0
Next ≜ x' = (x + 1) % 3
====
