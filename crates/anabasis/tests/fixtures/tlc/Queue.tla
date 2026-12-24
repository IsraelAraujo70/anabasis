---- MODULE Queue ----
\* Workers take jobs from a queue. A worker may crash, and its job goes back.
EXTENDS Naturals, Sequences, FiniteSets, TLC

CONSTANTS
    Jobs, Workers, None,
    Locked,     \* a worker takes a job in one step, and not by reading it first
    MaxCrashes

VARIABLES queue, seen, holds, done, crashes

vars == <<queue, seen, holds, done, crashes>>

RECURSIVE Orders(_)
Orders(S) == IF S = {} THEN {<<>>}
             ELSE UNION {{<<j>> \o rest : rest \in Orders(S \ {j})} : j \in S}

Init ==
    /\ queue \in Orders(Jobs)
    /\ seen = [w \in Workers |-> None]
    /\ holds = [w \in Workers |-> None]
    /\ done = {}
    /\ crashes = 0

Idle(w) == seen[w] = None /\ holds[w] = None

Take(w) ==
    /\ Locked /\ Idle(w) /\ queue # <<>>
    /\ holds' = [holds EXCEPT ![w] = Head(queue)]
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<seen, done, crashes>>

Look(w) ==
    /\ ~Locked /\ Idle(w) /\ queue # <<>>
    /\ seen' = [seen EXCEPT ![w] = Head(queue)]
    /\ UNCHANGED <<queue, holds, done, crashes>>

TakeSeen(w) ==
    /\ seen[w] # None
    /\ holds' = [holds EXCEPT ![w] = seen[w]]
    /\ seen' = [seen EXCEPT ![w] = None]
    /\ queue' = SelectSeq(queue, LAMBDA j : j # seen[w])
    /\ UNCHANGED <<done, crashes>>

Finish(w) ==
    /\ holds[w] # None
    /\ done' = done \cup {holds[w]}
    /\ holds' = [holds EXCEPT ![w] = None]
    /\ UNCHANGED <<queue, seen, crashes>>

Crash(w) ==
    /\ holds[w] # None /\ crashes < MaxCrashes
    /\ crashes' = crashes + 1
    /\ queue' = Append(queue, holds[w])
    /\ holds' = [holds EXCEPT ![w] = None]
    /\ UNCHANGED <<seen, done>>

Next == \E w \in Workers : Take(w) \/ Look(w) \/ TakeSeen(w) \/ Finish(w) \/ Crash(w)

Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ \A w \in Workers : WF_vars(Take(w)) /\ WF_vars(Finish(w))

OneWorkerPerJob == \A v, w \in Workers : v # w /\ holds[v] # None => holds[v] # holds[w]
NothingLost ==
    Jobs \subseteq (done \cup {holds[w] : w \in Workers} \cup {queue[i] : i \in DOMAIN queue})
NeverCrashes == crashes = 0
StartsEmpty == queue # <<>> => Len(queue) < Cardinality(Jobs)

NeverRequeued == [][Len(queue') <= Len(queue)]_queue
AllDone == <>(done = Jobs)
TakenIsDone == \A j \in Jobs : (\E w \in Workers : holds[w] = j) ~> j \in done
Abstract == INSTANCE Counts WITH done <- Cardinality(done), Total <- Cardinality(Jobs)
Refines == Abstract!Spec

Symmetric == Permutations(Jobs) \cup Permutations(Workers)
FewCrashes == crashes < 2
NoCrashCount == <<queue, seen, holds, done>>
====
