---- MODULE WalletSystem ----
\* The wallet, with what it does by itself under one name.
EXTENDS WalletLedger

Processing == {t \in Txs : status[t] = "PROCESSING"}

\* Approve and FailAndReverse are not told apart here: the set depends on the state.
System ==
    \/ \E t \in Processing : Approve(t) \/ FailAndReverse(t)
    \/ available > 1000 /\ available' = 1000 /\ UNCHANGED <<status, debits, refunds>>

SystemNext ==
    \/ System
    \/ \E t \in Txs : OpenAndDebit(t) \/ Refund(t)

\* The same, with a name for each.
Fail == \E t \in Processing : FailAndReverse(t)

NamedNext ==
    \/ Fail
    \/ \E t \in Txs : OpenAndDebit(t) \/ Approve(t) \/ Refund(t)
====
