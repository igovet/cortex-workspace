------------------------- MODULE RestartTransition -------------------------
EXTENDS Naturals, Sequences, TLC

\* One lost worker key. "sibling" summarizes a second question for that key.
Members == {"open", "answered", "invalid"}
Batches == UNION {[1..n -> Members] : n \in 0..2}
VARIABLES binding, current, reported, batch, sibling, pass,
          known, operation, restart, settled, reverify,
          issued, carried, released, accepted
fixed == <<binding, current, reported, known, operation, restart, settled, reverify>>
vars == <<fixed, batch, sibling, pass, issued, carried, released, accepted>>

Init ==
    /\ binding \in {"ordinary", "terminated", "recovering", "mismatch"}
    /\ current \in BOOLEAN
    /\ reported \in BOOLEAN
    /\ batch \in Batches
    /\ sibling \in {"ignore", "wait", "ready"}
    /\ known \in BOOLEAN
    /\ operation \in {"command_run", "outside_command", "other"}
    /\ restart \in BOOLEAN
    /\ settled \in BOOLEAN
    /\ reverify \in BOOLEAN
    /\ accepted = {}
    /\ pass = 0
    /\ issued = 0
    /\ carried = {}
    /\ released = FALSE

\* question::decide and rebound_status
AllAnswered == \A i \in DOMAIN batch : batch[i] = "answered"
Decision ==
    IF binding = "ordinary" THEN "ordinary"
    ELSE IF reported THEN "replaced"
    ELSE IF ~current \/ Len(batch) = 0 \/ binding = "mismatch"
            \/ (\E i \in DOMAIN batch : batch[i] = "invalid") THEN "superseded"
    ELSE IF binding = "recovering" THEN IF AllAnswered THEN "ready" ELSE "open"
    ELSE IF AllAnswered THEN "answered" ELSE "wait"

\* RetrySnapshot::observe folds exact verdicts with wait taking precedence.
Command ==
    IF Decision = "wait" \/ sibling = "wait" THEN "wait"
    ELSE IF Decision = "answered" \/ sibling = "ready" THEN "recover"
    ELSE "retry"
\* "known" is the result of action_outcome_known, including legacy receipts.
Action == IF known THEN "known"
          ELSE IF restart /\ operation \notin {"command_run", "outside_command"}
                  /\ settled /\ reverify THEN "reverify" ELSE "block"
Answers == (IF Decision = "answered" THEN {1} ELSE {})
           \cup (IF sibling = "ready" THEN {2} ELSE {})

\* The question decision is independent of receipt evidence and retry budgets.
\* Project a single representative of each input, with no prior owner events.
Sample == known /\ restart /\ settled /\ reverify /\ operation = "command_run"
          /\ accepted = {}
Member(i) == IF i \in DOMAIN batch THEN batch[i] ELSE "absent"
Reference(event, after, command) ==
    PrintT(<<"REF", binding, current, reported, Member(1), Member(2), sibling,
            event, Decision, Command, after, command>>)

\* Until a verdict commits, allow owner arrivals in either order.
Answer ==
    /\ pass < 2 /\ Command = "wait"
    /\ pass' = 0
    /\ \/ /\ Decision = "wait"
          /\ \E i \in DOMAIN batch :
                /\ batch[i] = "open"
                /\ batch' = [batch EXCEPT ![i] = "answered"]
                /\ accepted' = accepted \cup {i}
          /\ UNCHANGED sibling
       \/ /\ sibling = "wait" /\ sibling' = "ready" /\ UNCHANGED batch
          /\ accepted' = accepted \cup {3}
    /\ UNCHANGED <<fixed, issued, carried, released>>
    /\ IF Sample /\ pass = 1
       THEN Reference(CHOOSE i \in accepted' : TRUE, Decision', Command')
       ELSE TRUE

\* Atomic application marks the stopped attempt consumed before replay.
Apply ==
    /\ pass < 2
    /\ IF Sample /\ pass = 0 THEN Reference(0, Decision, Command) ELSE TRUE
    /\ LET claim == ~released /\ Command # "wait" /\ Action # "block"
       IN /\ released' = (released \/ claim)
          /\ issued' = issued + (IF claim THEN 1 ELSE 0)
          /\ carried' = IF claim /\ Command = "recover" THEN Answers ELSE carried
    /\ pass' = pass + 1
    /\ UNCHANGED <<fixed, batch, sibling, accepted>>

Next == Answer \/ Apply \/ (pass = 2 /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars

Valid == binding \in {"terminated", "recovering"} /\ current /\ ~reported
         /\ Len(batch) > 0 /\ (\A i \in DOMAIN batch : batch[i] # "invalid")
Exact == Valid /\ binding = "terminated"
NoStaleQuestion ==
    /\ ((Decision \in {"wait", "answered", "ready", "open"}) <=> Valid)
    /\ ((Decision \in {"wait", "answered"}) <=> Exact)
    /\ (~Exact => 1 \notin carried)
PendingHolds == (sibling = "wait" \/ (Exact /\ ~AllAnswered)) => issued = 0
NoLostAnswer == released =>
    /\ ((1 \in carried) <=> (Exact /\ AllAnswered))
    /\ ((2 \in carried) <=> (sibling = "ready"))
AnswersPersist ==
    /\ \A i \in accepted \ {3} : batch[i] = "answered"
    /\ (3 \in accepted => sibling = "ready")
    /\ (released /\ accepted # {} => carried # {})
Safe == known \/ (operation = "other" /\ settled /\ reverify /\ restart)
NoUnsafeRetry == ~Safe => issued = 0
NoDoubleDispatch == issued <= 1
EligibleClaim == pass > 0 /\ Safe
                 /\ sibling # "wait" /\ (~Exact \/ AllAnswered) => issued = 1
=============================================================================
