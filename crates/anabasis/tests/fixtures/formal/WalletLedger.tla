---- MODULE WalletLedger ----
EXTENDS Integers, FiniteSets, WalletHelper

CONSTANTS
    Txs,
    InitialBalance,
    Amount,
    Fee,
    AllowOverdraft,
    Flow

VARIABLES
    available,
    status,
    debits,
    refunds,
    meta

vars == <<available, status, debits, refunds, meta>>

Required == RequiredAmount(Amount, Fee)

Init ==
    /\ available = InitialBalance
    /\ status = [t \in Txs |-> "NONE"]
    /\ debits = [t \in Txs |-> 0]
    /\ refunds = [t \in Txs |-> 0]
    /\ meta = [flow |-> Flow, closed |-> FALSE]

OpenAndDebit(t) ==
    /\ status[t] = "NONE"
    /\ (AllowOverdraft \/ available >= Required)
    /\ available' = available - Required
    /\ status' = [status EXCEPT ![t] = "PROCESSING"]
    /\ debits' = [debits EXCEPT ![t] = @ + 1]
    /\ UNCHANGED <<refunds, meta>>

Approve(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "APPROVED"]
    /\ UNCHANGED <<available, debits, refunds, meta>>

FailAndReverse(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "FAILED"]
    /\ available' = available + Required
    /\ UNCHANGED <<debits, refunds, meta>>

Refund(t) ==
    /\ status[t] = "APPROVED"
    /\ refunds[t] = 0
    /\ status' = [status EXCEPT ![t] = "REFUNDED"]
    /\ available' = available + Amount
    /\ refunds' = [refunds EXCEPT ![t] = 1]
    /\ UNCHANGED <<debits, meta>>

Cancel(t) ==
    /\ status[t] = "NONE"
    /\ status' = [status EXCEPT ![t] = "CANCELLED"]
    /\ meta' = [meta EXCEPT !.closed = TRUE]
    /\ UNCHANGED <<available, debits, refunds>>

DeadAction ==
    /\ FALSE
    /\ UNCHANGED vars

Next ==
    \/ \E t \in Txs :
        \/ OpenAndDebit(t)
        \/ Approve(t)
        \/ FailAndReverse(t)
        \/ Refund(t)
        \/ Cancel(t)
    \/ DeadAction

Spec == Init /\ [][Next]_vars

AvailableNeverNegative == available >= 0

DebitAtMostOnce == \A t \in Txs : debits[t] <= 1

RefundOnlyOnce == \A t \in Txs : refunds[t] <= 1
====
