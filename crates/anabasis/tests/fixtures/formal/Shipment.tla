---- MODULE Shipment ----
EXTENDS Integers

\* A shop takes units from the stock when an order is placed and hands the order to a carrier,
\* which answers later with notices. With TakeWithOrder = FALSE the units are taken after the
\* order is saved, without looking at the stock again.
CONSTANTS Orders, InitialStock, Units, TakeWithOrder

VARIABLES available, status, taken, carrier, notice

vars == <<available, status, taken, carrier, notice>>

Init ==
    /\ available = InitialStock
    /\ status = [o \in Orders |-> "NONE"]
    /\ taken = [o \in Orders |-> 0]
    /\ carrier = [o \in Orders |-> "IDLE"]
    /\ notice = [o \in Orders |-> "NONE"]

PlaceAndTake(o) ==
    /\ TakeWithOrder
    /\ status[o] = "NONE"
    /\ available >= Units
    /\ available' = available - Units
    /\ status' = [status EXCEPT ![o] = "PROCESSING"]
    /\ taken' = [taken EXCEPT ![o] = 1]
    /\ UNCHANGED <<carrier, notice>>

PlaceWithoutTaking(o) ==
    /\ ~TakeWithOrder
    /\ status[o] = "NONE"
    /\ available >= Units
    /\ status' = [status EXCEPT ![o] = "PROCESSING"]
    /\ UNCHANGED <<available, taken, carrier, notice>>

TakeAfterCommit(o) ==
    /\ ~TakeWithOrder
    /\ status[o] = "PROCESSING"
    /\ taken[o] = 0
    /\ available' = available - Units
    /\ taken' = [taken EXCEPT ![o] = 1]
    /\ UNCHANGED <<status, carrier, notice>>

HandOver(o) ==
    /\ status[o] = "PROCESSING"
    /\ taken[o] = 1
    /\ carrier[o] = "IDLE"
    /\ carrier' = [carrier EXCEPT ![o] = "SENT"]
    /\ UNCHANGED <<available, status, taken, notice>>

CarrierLoses(o) ==
    /\ carrier[o] = "SENT"
    /\ carrier' = [carrier EXCEPT ![o] = "LOST"]
    /\ UNCHANGED <<available, status, taken, notice>>

HandOverAgain(o) ==
    /\ carrier[o] = "LOST"
    /\ carrier' = [carrier EXCEPT ![o] = "SENT"]
    /\ UNCHANGED <<available, status, taken, notice>>

CarrierDelivers(o) ==
    /\ carrier[o] = "SENT"
    /\ carrier' = [carrier EXCEPT ![o] = "DELIVERED"]
    /\ UNCHANGED <<available, status, taken, notice>>

CarrierRefuses(o) ==
    /\ carrier[o] = "SENT"
    /\ carrier' = [carrier EXCEPT ![o] = "REFUSED"]
    /\ UNCHANGED <<available, status, taken, notice>>

CarrierBringsBack(o) ==
    /\ status[o] = "RETURNING"
    /\ carrier[o] = "DELIVERED"
    /\ carrier' = [carrier EXCEPT ![o] = "RETURNED"]
    /\ UNCHANGED <<available, status, taken, notice>>

NotifyDelivered(o) ==
    /\ carrier[o] = "DELIVERED"
    /\ notice[o] # "DELIVERED"
    /\ notice' = [notice EXCEPT ![o] = "DELIVERED"]
    /\ UNCHANGED <<available, status, taken, carrier>>

NotifyRefused(o) ==
    /\ carrier[o] = "REFUSED"
    /\ notice[o] # "REFUSED"
    /\ notice' = [notice EXCEPT ![o] = "REFUSED"]
    /\ UNCHANGED <<available, status, taken, carrier>>

NotifyReturned(o) ==
    /\ carrier[o] = "RETURNED"
    /\ notice[o] # "RETURNED"
    /\ notice' = [notice EXCEPT ![o] = "RETURNED"]
    /\ UNCHANGED <<available, status, taken, carrier>>

ConsumeDelivery(o) ==
    /\ notice[o] = "DELIVERED"
    /\ status[o] = "PROCESSING"
    /\ status' = [status EXCEPT ![o] = "SHIPPED"]
    /\ UNCHANGED <<available, taken, carrier, notice>>

ConsumeRefusal(o) ==
    /\ notice[o] = "REFUSED"
    /\ status[o] = "PROCESSING"
    /\ status' = [status EXCEPT ![o] = "FAILED"]
    /\ available' = available + Units
    /\ UNCHANGED <<taken, carrier, notice>>

AskReturn(o) ==
    /\ status[o] = "SHIPPED"
    /\ status' = [status EXCEPT ![o] = "RETURNING"]
    /\ UNCHANGED <<available, taken, carrier, notice>>

ConsumeReturn(o) ==
    /\ notice[o] = "RETURNED"
    /\ status[o] = "RETURNING"
    /\ status' = [status EXCEPT ![o] = "RETURNED"]
    /\ available' = available + Units
    /\ UNCHANGED <<taken, carrier, notice>>

Next ==
    \E o \in Orders :
        \/ PlaceAndTake(o)
        \/ PlaceWithoutTaking(o)
        \/ TakeAfterCommit(o)
        \/ HandOver(o)
        \/ CarrierLoses(o)
        \/ HandOverAgain(o)
        \/ CarrierDelivers(o)
        \/ CarrierRefuses(o)
        \/ CarrierBringsBack(o)
        \/ NotifyDelivered(o)
        \/ NotifyRefused(o)
        \/ NotifyReturned(o)
        \/ ConsumeDelivery(o)
        \/ ConsumeRefusal(o)
        \/ AskReturn(o)
        \/ ConsumeReturn(o)

Spec == Init /\ [][Next]_vars

StockNeverNegative == available >= 0
====
