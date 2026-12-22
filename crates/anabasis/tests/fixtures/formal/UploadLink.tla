---- MODULE UploadLink ----
EXTENDS Integers

\* A link to upload the photos of an album. The first device that opens it keeps it. Each request
\* reads the link and writes in another step, so requests can cross. With BindsOnce = FALSE the
\* write does not look at the device again.
CONSTANTS Devices, Photos, BindsOnce

VARIABLES status, required, boundTo, uploads, emitted, reading, devicesBound

vars == <<status, required, boundTo, uploads, emitted, reading, devicesBound>>

Open == status \in {"CREATED", "IN_PROGRESS"}

Init ==
    /\ status = "NONE"
    /\ required = {}
    /\ boundTo = "NONE"
    /\ uploads = [p \in Photos |-> 0]
    /\ emitted = 0
    /\ reading = [d \in Devices |-> "NONE"]
    /\ devicesBound = {}

Issue ==
    /\ status = "NONE"
    /\ status' = "CREATED"
    /\ required' = Photos
    /\ UNCHANGED <<boundTo, uploads, emitted, reading, devicesBound>>

Written(d, what) ==
    /\ Open
    /\ reading[d] = what
    /\ reading' = [reading EXCEPT ![d] = "NONE"]

BindRead(d) ==
    /\ Open
    /\ reading[d] = "NONE"
    /\ reading' = [reading EXCEPT ![d] = "BIND"]
    /\ UNCHANGED <<status, required, boundTo, uploads, emitted, devicesBound>>

BindWrite(d) ==
    /\ Written(d, "BIND")
    /\ BindsOnce => boundTo \in {"NONE", d}
    /\ status' = "IN_PROGRESS"
    /\ boundTo' = d
    /\ devicesBound' = devicesBound \cup {d}
    /\ UNCHANGED <<required, uploads, emitted>>

UploadRead(d) ==
    /\ Open
    /\ boundTo = d
    /\ reading[d] = "NONE"
    /\ reading' = [reading EXCEPT ![d] = "UPLOAD"]
    /\ UNCHANGED <<status, required, boundTo, uploads, emitted, devicesBound>>

UploadWrite(d, p) ==
    /\ Written(d, "UPLOAD")
    /\ uploads[p] = 0
    /\ uploads' = [uploads EXCEPT ![p] = 1]
    /\ UNCHANGED <<status, required, boundTo, emitted, devicesBound>>

FinishRead(d) ==
    /\ Open
    /\ boundTo = d
    /\ \A p \in required : uploads[p] = 1
    /\ reading[d] = "NONE"
    /\ reading' = [reading EXCEPT ![d] = "FINISH"]
    /\ UNCHANGED <<status, required, boundTo, uploads, emitted, devicesBound>>

FinishWrite(d) ==
    /\ Written(d, "FINISH")
    /\ status' = "FINISHED"
    /\ emitted' = emitted + 1
    /\ UNCHANGED <<required, boundTo, uploads, devicesBound>>

GiveUp(d) ==
    /\ reading[d] # "NONE"
    /\ reading' = [reading EXCEPT ![d] = "NONE"]
    /\ UNCHANGED <<status, required, boundTo, uploads, emitted, devicesBound>>

Cancel ==
    /\ Open
    /\ status' = "CANCELLED"
    /\ UNCHANGED <<required, boundTo, uploads, emitted, reading, devicesBound>>

Expire ==
    /\ Open
    /\ status' = "EXPIRED"
    /\ UNCHANGED <<required, boundTo, uploads, emitted, reading, devicesBound>>

Next ==
    \/ Issue
    \/ Cancel
    \/ Expire
    \/ \E d \in Devices :
        \/ BindRead(d)
        \/ BindWrite(d)
        \/ UploadRead(d)
        \/ \E p \in Photos : UploadWrite(d, p)
        \/ FinishRead(d)
        \/ FinishWrite(d)
        \/ GiveUp(d)

Spec == Init /\ [][Next]_vars

OneDevicePerLink == \A d, e \in devicesBound : d = e
FinishedOnce == emitted <= 1
====
