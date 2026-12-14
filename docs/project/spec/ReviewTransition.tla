------------------------ MODULE ReviewTransition ------------------------
EXTENDS Naturals, FiniteSets, TLC

\* One accepted execution. A name in both sets has conflicting observations.
\* "bound" includes any assigned, resulted or non-pending row.
Nodes == {1, 2}
VARIABLES pending, bound, target, parallel, paths, pass, queues, original
vars == <<pending, bound, target, parallel, paths, pass, queues, original>>

Init ==
    /\ pending \in SUBSET Nodes
    /\ bound \in SUBSET Nodes
    /\ target \in Nodes
    /\ parallel \in BOOLEAN
    /\ paths \in BOOLEAN
    /\ original = pending
    /\ pass = 0
    /\ queues = 0

\* reconcile_node_review, projecting the ordered commands onto row changes.
Queue == bound = {} /\ target \notin pending /\ parallel /\ paths
Keep == IF bound # {} THEN bound
        ELSE IF target \in pending \/ Queue THEN {target} ELSE {}
Retire == pending \ Keep

\* Canonical queue order is 1 then 2. A conflicting observation protects
\* that name. Export the entire first command stream and its replay.
Replacement == IF bound # {} THEN IF 1 \in bound THEN 1 ELSE 2
               ELSE IF Keep # {} THEN target ELSE 0
Reason == IF bound # {} THEN "bound" ELSE IF Keep # {} THEN "scope" ELSE "final"
Reference ==
    PrintT(<<"REF", 1 \in original, 2 \in original, 1 \in bound, 2 \in bound,
            target, parallel, paths, pass, 1 \in Retire, 2 \in Retire,
            IF Retire = {} THEN 0 ELSE Replacement,
            IF Retire = {} THEN "none" ELSE Reason, Queue>>)

Observe ==
    /\ pass < 2
    /\ Reference
    /\ pending' = (pending \ Retire) \cup (IF Queue THEN {target} ELSE {})
    /\ queues' = queues + (IF Queue THEN 1 ELSE 0)
    /\ pass' = pass + 1
    /\ UNCHANGED <<bound, target, parallel, paths, original>>

Next == Observe \/ (pass = 2 /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars

NoDoubleQueue == queues <= 1 /\ (bound # {} => queues = 0)
PreserveBinding == (original \cap bound) \subseteq pending
NoStalePending == pass > 0 =>
    pending \ bound = (IF bound = {} /\ (target \in original \/ (parallel /\ paths))
                        THEN {target} ELSE {})
QueueWhenNeeded == pass > 0 =>
    ((queues = 1) <=> (bound = {} /\ target \notin original /\ parallel /\ paths))
ReplaySilent == pass > 0 => ~Queue /\ Retire = {}
=============================================================================
