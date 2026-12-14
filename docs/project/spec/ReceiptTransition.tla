------------------------ MODULE ReceiptTransition ------------------------
EXTENDS TLC

\* One recorded action on the stopped attempt. Each witness names one
\* bounded receipt shape, independent of the outer transport flags.
VARIABLES operation, restart, complete, settled, uncertain, witness, checked
input == <<operation, restart, complete, settled, uncertain, witness>>
vars == <<input, checked>>
Commands == {"command_run", "outside_command"}
Witnesses == {"plain", "exit", "timeout", "runtimeStop", "stopUnknown", "unknown", "unknownExit",
              "neverLaunched", "contradictedLaunch", "gone", "supervisor",
              "readOnlyGone", "explicitFailure", "reverify"}
Envelopes == {"matched", "wrongId", "unsettledReply", "unknownReply"}
Init ==
    /\ operation \in Commands \cup {"project_edit"}
    /\ restart \in BOOLEAN
    /\ complete \in BOOLEAN
    /\ settled \in BOOLEAN
    /\ uncertain \in BOOLEAN
    /\ witness \in (IF operation = "outside_command" THEN Witnesses \cup Envelopes ELSE Witnesses)
    /\ checked = FALSE

\* Positive end evidence is different from knowing that a process is gone.
Known ==
    /\ ~uncertain /\ settled
    /\ \/ witness \in {"exit", "timeout", "runtimeStop", "unknownExit", "neverLaunched",
                       "supervisor", "readOnlyGone"}
       \/ (complete /\ witness \in {"plain", "matched"})
Recheck == restart /\ operation = "project_edit" /\ settled /\ witness = "reverify"
Decision == IF Recheck THEN "reverify" ELSE IF Known THEN "known" ELSE "block"
Check ==
    /\ ~checked
    /\ PrintT(<<"REF", operation, restart, complete, settled, uncertain, witness, Decision>>)
    /\ checked' = TRUE
    /\ UNCHANGED input
Next == Check \/ (checked /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars
NoCommandRecheck == operation \in Commands => Decision # "reverify"
NoBlindRetry == uncertain \/ witness \in {"unknown","stopUnknown","gone","contradictedLaunch",
                  "wrongId","unknownReply","unsettledReply","explicitFailure"} => Decision # "known"
=============================================================================
