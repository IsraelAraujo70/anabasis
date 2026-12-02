---- MODULE AliasBuilt ----
\* An ALIAS that is a record, but not written as one: its fields are strings.
EXTENDS Naturals, TLC
VARIABLE x
Init == x = 0
Next == x < 3 /\ x' = x + 1
Shown == ("_format" :> "%s = %s") @@ ("val" :> x)
====
