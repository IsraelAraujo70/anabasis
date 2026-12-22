---- MODULE WalletRejects ----
EXTENDS Integers, FiniteSets

CONSTANTS
    Txs,
    InitialBalance,
    Amount,
    Fee

VARIABLES
    available,
    status,
    debits,
    refunds

vars == <<available, status, debits, refunds>>

Required == Amount + Fee

Init ==
    /\ available = InitialBalance
    /\ status = [t \in Txs |-> "NONE"]
    /\ debits = [t \in Txs |-> 0]
    /\ refunds = [t \in Txs |-> 0]

\* Without balance, the transaction is recorded as rejected: a step of the model, and not a refusal.
OpenAndDebit(t) ==
    /\ status[t] = "NONE"
    /\ IF available >= Required
       THEN /\ available' = available - Required
            /\ status' = [status EXCEPT ![t] = "PROCESSING"]
            /\ debits' = [debits EXCEPT ![t] = @ + 1]
       ELSE /\ status' = [status EXCEPT ![t] = "REJECTED"]
            /\ UNCHANGED <<available, debits>>
    /\ UNCHANGED refunds

Approve(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "APPROVED"]
    /\ UNCHANGED <<available, debits, refunds>>

FailAndReverse(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "FAILED"]
    /\ available' = available + Required
    /\ UNCHANGED <<debits, refunds>>

Refund(t) ==
    /\ status[t] = "APPROVED"
    /\ refunds[t] = 0
    /\ status' = [status EXCEPT ![t] = "REFUNDED"]
    /\ available' = available + Amount
    /\ refunds' = [refunds EXCEPT ![t] = 1]
    /\ UNCHANGED debits

Next ==
    \E t \in Txs :
        \/ OpenAndDebit(t)
        \/ Approve(t)
        \/ FailAndReverse(t)
        \/ Refund(t)

Spec == Init /\ [][Next]_vars

AvailableNeverNegative == available >= 0

DebitAtMostOnce == \A t \in Txs : debits[t] <= 1

RefundAtMostOnce == \A t \in Txs : refunds[t] <= 1
====
