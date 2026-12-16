----------------------------- MODULE Lifecycle -----------------------------
EXTENDS Naturals, Sequences, TLC

Active == {"CREATED", "PLANNING", "PLAN_READY", "ANSWER_READY", "EXECUTING",
           "REVIEWING", "VERIFYING", "RECONCILING", "WAITING_USER", "RECOVERING", "BLOCKED"}
Terminal == {"COMPLETED", "FAILED", "CANCELLED"}
States == Active \cup Terminal \cup {"PAUSED"}
Regular(s) ==
    CASE s = "CREATED" -> {"PLANNING"}
      [] s = "PLANNING" -> {"PLAN_READY", "ANSWER_READY", "WAITING_USER", "VERIFYING", "REVIEWING"}
      [] s = "ANSWER_READY" -> {"COMPLETED"}
      [] s = "PLAN_READY" -> {"EXECUTING"}
      [] s = "EXECUTING" -> {"REVIEWING", "VERIFYING", "WAITING_USER"}
      [] s = "REVIEWING" -> {"EXECUTING", "VERIFYING", "WAITING_USER"}
      [] s = "VERIFYING" -> {"RECONCILING", "PLANNING", "REVIEWING"}
      [] s = "RECONCILING" -> {"COMPLETED", "WAITING_USER", "REVIEWING", "VERIFYING"}
      [] s = "WAITING_USER" -> {"PLANNING", "RECONCILING", "EXECUTING", "REVIEWING"}
      [] s = "RECOVERING" -> {"PLANNING", "PLAN_READY", "ANSWER_READY", "EXECUTING",
                              "REVIEWING", "VERIFYING", "RECONCILING"}
      [] OTHER -> {}

Graph(s,t) ==
    \/ s = "PAUSED" /\ t = "CANCELLED"
    \/ s \in Active /\ t \in (Regular(s) \cup {"BLOCKED", "FAILED", "CANCELLED", "RECOVERING"})

\* Admitted domain writes after stage evidence checks. Certification is separate.
Domain(s,t) ==
    \/ Graph(s,t) /\ t # "COMPLETED"
    \/ s = "ANSWER_READY" /\ t = "PLANNING"
    \/ s = "REVIEWING" /\ t \in {"PLANNING", "RECONCILING"}
    \/ s = "VERIFYING" /\ t = "ANSWER_READY"
    \/ s = t /\ t \in {"EXECUTING", "REVIEWING", "VERIFYING", "WAITING_USER"}

\* Ordinary transition request without a baseline, review waiver or completion evidence.
Request(s,t) ==
    IF ~Graph(s,t) \/ t = "COMPLETED" \/ (s = "PLAN_READY" /\ t = "EXECUTING")
       \/ (s = "EXECUTING" /\ t = "VERIFYING") THEN "REJECT"
    ELSE IF t = "BLOCKED" THEN IF s = "WAITING_USER" THEN s ELSE "RECOVERING"
    ELSE t

Simple == {"START", "PAUSE", "INTERRUPT", "CANCEL", "REOPEN", "REOPEN_CLOSED",
           "COMPLETE_EMPTY", "CERTIFY_ANSWER", "REWORK", "BARRIER", "CERTIFY",
           "ASK", "TECHNICAL_PLANNING", "START_AUTHORIZED_VERIFICATION", "UPGRADE_PAUSE"}
Only(cond,t) == IF cond THEN t ELSE "REJECT"
Control(s,a) ==
    CASE a = "START" -> Only(s = "CREATED", "PLANNING")
      [] a = "PAUSE" -> Only(s \in Active, "PAUSED")
      [] a = "INTERRUPT" -> IF s \in Active THEN "RECOVERING" ELSE s
      [] a = "CANCEL" -> IF s \in Terminal THEN s ELSE "CANCELLED"
      [] a = "REOPEN" -> IF s \in {"FAILED", "COMPLETED"} THEN "RECOVERING" ELSE s
      [] a = "REOPEN_CLOSED" -> Only(s \notin {"FAILED", "COMPLETED"}, s)
      [] a = "COMPLETE_EMPTY" -> "REJECT"
      [] a = "CERTIFY_ANSWER" -> Only(s = "ANSWER_READY", "COMPLETED")
      [] a = "REWORK" -> Only(s \in Terminal \cup {"PAUSED"}, "RECOVERING")
      [] a = "BARRIER" -> IF s \in Active \ {"WAITING_USER"} THEN "RECOVERING" ELSE s
      [] a = "CERTIFY" -> Only(s \in {"ANSWER_READY","RECONCILING"}, "COMPLETED")
      [] a = "ASK" -> Only(s \in Active \ {"WAITING_USER"}, "WAITING_USER")
      [] a = "TECHNICAL_PLANNING" -> Only(s \in Active \ {"WAITING_USER"}, "PLANNING")
      \* The caller has validated the phase decision and the bound review.
      [] a = "START_AUTHORIZED_VERIFICATION" -> Only(s = "PLAN_READY", "VERIFYING")
      [] a = "UPGRADE_PAUSE" -> Only(s = "PAUSED", "PLANNING")

Resume(s,previous,unknown) ==
    Only(s = "PAUSED" /\ previous \in Active, IF unknown THEN "RECOVERING" ELSE previous)
Restore(s,previous) == Only(s = "WAITING_USER" /\ previous \in Active \ {"WAITING_USER"}, previous)

\* Emit the full relation once, including rejected commands and no-ops.
Reference ==
    \A s \in States :
      /\ \A t \in States :
          /\ PrintT(<<"REF",s,"GRAPH_" \o t,Only(Graph(s,t),t)>>)
          /\ PrintT(<<"REF",s,"DOMAIN_" \o t,Only(Domain(s,t),t)>>)
          /\ PrintT(<<"REF",s,"REQUEST_" \o t,Request(s,t)>>)
          /\ PrintT(<<"REF",s,"RESUME_" \o t,Resume(s,t,FALSE)>>)
          /\ PrintT(<<"REF",s,"RESUME_UNKNOWN_" \o t,Resume(s,t,TRUE)>>)
          /\ PrintT(<<"REF",s,"RESTORE_QUESTION_" \o t,Restore(s,t)>>)
      /\ \A a \in Simple : PrintT(<<"REF",s,a,Control(s,a)>>)

VARIABLES state, saved, budget, last, source, runtimePause
vars == <<state, saved, budget, last, source, runtimePause>>
Init ==
    /\ Reference
    /\ state = "CREATED" /\ saved = "NONE" /\ budget = 3
    /\ source = "NONE" /\ last = "CREATE"
    /\ runtimePause = FALSE

\* A successful step can use the normal path when its prerequisites are present.
Route(s) ==
    CASE s = "CREATED" -> "PLANNING"
      [] s = "PLANNING" -> "PLAN_READY"
      [] s = "PLAN_READY" -> "EXECUTING"
      [] s = "EXECUTING" -> "REVIEWING"
      [] s = "REVIEWING" -> "VERIFYING"
      [] s = "VERIFYING" -> "RECONCILING"
      [] s \in {"ANSWER_READY","RECONCILING"} -> "COMPLETED"
      [] s = "BLOCKED" -> "RECOVERING"
      [] s = "RECOVERING" -> "PLANNING"
      [] OTHER -> "REJECT"
Rest == Terminal \cup {"WAITING_USER", "PAUSED"}
Move(a,t) ==
    /\ t \in States
    /\ source' = state /\ state' = t /\ last' = a
    /\ saved' = (IF t = "PAUSED" THEN state ELSE "NONE")
    /\ runtimePause' = (a = "RUNTIME_PAUSE")

Forward ==
    /\ state \notin Rest
    /\ LET t == Route(state)
       IN IF t = "COMPLETED"
          THEN Graph(state,t) /\ Move("CERTIFY",t)
          ELSE Domain(state,t) /\ Move("ADVANCE",t)
    /\ UNCHANGED budget

\* Upgrading a stored runtime pause requires independent eligibility evidence.
\* The phase projection alone cannot authorize it on a manual pause.
Other ==
    /\ budget > 0 /\ budget' = budget - 1
    /\ \/ \E t \in States : Domain(state,t) /\ Move("DOMAIN",t)
       \/ \E a \in Simple :
              /\ a # "UPGRADE_PAUSE" \/ runtimePause
              /\ Control(state,a) # state /\ Move(a,Control(state,a))
       \/ Move("RUNTIME_PAUSE",Control(state,"PAUSE"))
       \/ Move("RESUME",Resume(state,saved,FALSE))
       \/ Move("RESUME_UNKNOWN",Resume(state,saved,TRUE))
       \/ \E t \in Active : Move("RESTORE_QUESTION",Restore(state,t))

Next == Forward \/ Other \/ (state \in Rest /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Forward)
TypeOK == state \in States /\ budget \in 0..3 /\ ((state = "PAUSED") <=> (saved \in Active))
Certified == state = "COMPLETED" =>
    source \in {"RECONCILING","ANSWER_READY"} /\ last \in {"CERTIFY","CERTIFY_ANSWER"}
TerminalFence == source \in Terminal =>
    state = "RECOVERING" /\ (last = "REWORK" \/ (last = "REOPEN" /\ source # "CANCELLED"))
OwnerHold == source = "PAUSED" =>
    state = "CANCELLED" \/ last \in {"RESUME","RESUME_UNKNOWN","REWORK","UPGRADE_PAUSE"}
UnknownEffect == last \in {"BARRIER","RESUME_UNKNOWN"} => state = "RECOVERING"
Settles == <>[](state \in Rest)
Uninterrupted == ([](budget = 3)) => <>(state = "COMPLETED")
ExactResume == [][last' = "RESUME" => state = "PAUSED" /\ state' = saved]_vars
ManualPause == [][last' = "UPGRADE_PAUSE" => runtimePause]_vars
RequestFence ==
    /\ \A t \in States : Request(state,t) # "COMPLETED"
    /\ Request("EXECUTING","VERIFYING") = "REJECT"
    /\ Request("PLAN_READY","EXECUTING") = "REJECT"
    /\ Request("PLAN_READY","VERIFYING") = "REJECT"
    /\ ~Domain("PLAN_READY","VERIFYING")
    /\ (last = "START_AUTHORIZED_VERIFICATION" => source = "PLAN_READY" /\ state = "VERIFYING")
    /\ Request("VERIFYING","EXECUTING") = "REJECT"
    /\ ~Domain("VERIFYING","EXECUTING")
    /\ Domain("VERIFYING","PLANNING")
    /\ ~Domain(state,"COMPLETED")
=============================================================================
