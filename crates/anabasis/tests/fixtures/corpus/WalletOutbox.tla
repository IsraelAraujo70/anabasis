---- MODULE WalletOutbox ----
\* WalletLedger, in a service that also tells some channels about each open transaction, in several
\* steps and in any order. No request shows them, and between two reads their orders multiply.
EXTENDS Integers, FiniteSets

CONSTANTS
    Txs,
    InitialBalance,
    Amount,
    Fee,
    Channels,
    Steps

VARIABLES
    available,
    status,
    debits,
    refunds,
    sent

vars == <<available, status, debits, refunds, sent>>

Required == Amount + Fee

Init ==
    /\ available = InitialBalance
    /\ status = [t \in Txs |-> "NONE"]
    /\ debits = [t \in Txs |-> 0]
    /\ refunds = [t \in Txs |-> 0]
    /\ sent = [t \in Txs |-> [c \in Channels |-> 0]]

OpenAndDebit(t) ==
    /\ status[t] = "NONE"
    /\ available >= Required
    /\ available' = available - Required
    /\ status' = [status EXCEPT ![t] = "PROCESSING"]
    /\ debits' = [debits EXCEPT ![t] = @ + 1]
    /\ UNCHANGED <<refunds, sent>>

Approve(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "APPROVED"]
    /\ UNCHANGED <<available, debits, refunds, sent>>

FailAndReverse(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "FAILED"]
    /\ available' = available + Required
    /\ UNCHANGED <<debits, refunds, sent>>

Refund(t) ==
    /\ status[t] = "APPROVED"
    /\ refunds[t] = 0
    /\ status' = [status EXCEPT ![t] = "REFUNDED"]
    /\ available' = available + Amount
    /\ refunds' = [refunds EXCEPT ![t] = 1]
    /\ UNCHANGED <<debits, sent>>

Deliver(t, c) ==
    /\ status[t] # "NONE"
    /\ sent[t][c] < Steps
    /\ sent' = [sent EXCEPT ![t][c] = @ + 1]
    /\ UNCHANGED <<available, status, debits, refunds>>

Next ==
    \E t \in Txs :
        \/ OpenAndDebit(t)
        \/ Approve(t)
        \/ FailAndReverse(t)
        \/ Refund(t)
        \/ \E c \in Channels : Deliver(t, c)

Spec == Init /\ [][Next]_vars

AvailableNeverNegative == available >= 0

DebitAtMostOnce == \A t \in Txs : debits[t] <= 1

RefundAtMostOnce == \A t \in Txs : refunds[t] <= 1

\* Not in the configuration: with it, the deliveries matter to the check.
SentInRange == \A t \in Txs, c \in Channels : sent[t][c] <= Steps
====
