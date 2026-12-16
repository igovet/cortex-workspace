mod support;

use cortex_core::{
    channels::{self, Principal},
    lifecycle::{
        automatic::{self, ConsultationAdmission, ConsultationDecision},
        domain, TaskMachine,
    },
    TaskState,
};
use serde_json::json;
use support::Project;

#[test]
fn initial_planning_accepts_new_input_after_unavailable_decisions() {
    let project = Project::new();
    let store = project.open();
    let machine = TaskMachine::new(&store);
    let owner = machine.create("t", "Goal", "owner").unwrap();
    machine
        .transition(
            "t",
            &owner,
            "start",
            TaskState::Planning,
            None,
            &cortex_core::lifecycle::FoundationGuards,
        )
        .unwrap();
    store
        .write(|db| {
            use automatic::InitialPlanning;
            use cortex_core::lifecycle::event_tx;
            for n in 1..=2 {
                let c = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
                channels::bind_session_tx(db, &c, &format!("planner-{n}"))?;
                event_tx(
                    db,
                    "t",
                    "NATIVE_SESSION_CONFIGURED",
                    json!({"channel_id":c.channel_id}),
                )?;
                event_tx(
                    db,
                    "t",
                    "NATIVE_TURN_SETTLED",
                    json!({"channel_id":c.channel_id,"stop_reason":"end_turn"}),
                )?;
                channels::revoke_tx(db, &c.channel_id)?;
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                    [&c.channel_id],
                )?;
                if n == 1 {
                    assert_eq!(
                        automatic::initial_planning_tx(db, "t")?,
                        InitialPlanning::CorrectOnce
                    );
                }
            }
            assert_eq!(
                automatic::initial_planning_tx(db, "t")?,
                InitialPlanning::WaitingForOwner
            );
            let pending = automatic::owed(db, "t")?.unwrap();
            assert_eq!(pending.evidence["initial_planning"], true);
            for n in 1..=automatic::CONSULTATION_ATTEMPT_LIMIT {
                db.execute(
                    "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                        WHERE type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",
                    [],
                )?;
                assert!(matches!(
                    automatic::admit_consultation_tx(db, "t", pending.event)?,
                    ConsultationAdmission::Run(_)
                ));
                automatic::finish_consultation_tx(
                    db,
                    "t",
                    pending.event,
                    ConsultationDecision::Unavailable("consultation_no_decision"),
                )?;
                if n < automatic::CONSULTATION_ATTEMPT_LIMIT {
                    assert!(matches!(
                        automatic::admit_consultation_tx(db, "t", pending.event)?,
                        ConsultationAdmission::Waiting
                    ));
                }
            }
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::WaitingUser);
            assert!(matches!(
                automatic::admit_consultation_tx(db, "t", pending.event)?,
                ConsultationAdmission::Gone
            ));
            support::answer_delivery_input(db, "t")?;
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
            assert_eq!(
                automatic::initial_planning_tx(db, "t")?,
                InitialPlanning::Proceed
            );
            assert!(automatic::owed(db, "t")?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(support::count(&store, "pending_questions"), 1);
}

#[test]
fn exhausted_recovery_cannot_dispatch_planning_over_an_unsettled_command() {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    store.write(|db| {
        domain::stop_tx(db, "t", "project_unobservable_too_many_paths")?;
        let consultation = automatic::owed(db, "t")?.unwrap();
        db.execute("INSERT INTO runtime_requests VALUES ('t','initial-command','channel','command_run','-','{}')", [])?;
        assert!(matches!(
            automatic::admit_consultation_tx(db, "t", consultation.event)?,
            ConsultationAdmission::Waiting
        ));
        assert_eq!(automatic::owed(db, "t")?.unwrap().evidence["technical_consultation"]["attempts"], 0);
        // The process has exited, but its effect is unknown. That permits the
        // decision-only consultation and makes the runtime pause owe reconciliation.
        db.execute(
            "UPDATE runtime_requests SET result_json=json_object(
                'tool_call_ref','initial-command','complete',json('false'),
                'settled',json('true'),'outcome_unknown',json('true'))
             WHERE request_key='initial-command'",
            [],
        )?;
        assert_eq!(support::coordinator_asks_for_recovery(db, "t")?, TaskState::Paused);
        // A separate retained receipt becomes visible after the pause. Resume
        // must reconcile it without reusing the earlier command's settled exit.
        db.execute("INSERT INTO runtime_requests VALUES ('t','command','channel','command_run','-','{}')", [])?;
        let version = domain::pause_version_tx(db, "t")?;
        domain::owner_pause_tx(db, "t", &owner, "resume", true, version)?;
        let pending = automatic::owed(db, "t")?.unwrap();
        assert_eq!(pending.evidence["strategy"], "retry_unblocked");
        assert_eq!(pending.evidence["resume_state"], "PLANNING");
        assert_eq!(automatic::resume_tx(db, "t", pending.event).unwrap_err().code(), "native_command_outcome_pending");
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Recovering);
        // A legacy numeric flag alone is not evidence that the process exited.
        db.execute("UPDATE runtime_requests SET result_json=json_object('complete',1) WHERE request_key='command'", [])?;
        assert_eq!(automatic::resume_tx(db, "t", pending.event).unwrap_err().code(), "native_command_outcome_pending");
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Recovering);
        assert_eq!(automatic::owed(db, "t")?.unwrap().event, pending.event);
        db.execute("UPDATE runtime_requests SET result_json=json_set(result_json,'$.exit_code',0) WHERE request_key='command'", [])?;
        let resumed = automatic::resume_tx(db, "t", pending.event)?.expect("late command exit permits reconciliation");
        assert_eq!(resumed["uncertainty"][0]["request"], "initial-command");
        assert_eq!(
            cortex_core::lifecycle::effects::assess(db, "t", cortex_core::lifecycle::effects::Purpose::Replay)?,
            cortex_core::lifecycle::effects::Verdict::Blocked
        );
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        assert!(automatic::resume_tx(db, "t", pending.event)?.is_none());
        Ok(())
    }).unwrap();
}

#[test]
fn temporary_consultation_failures_allow_a_later_coordinator_recovery() {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    let event = store
        .write(|db| {
            domain::stop_tx(db, "t", "project_unobservable_too_many_paths")?;
            Ok(automatic::owed(db, "t")?.unwrap().event)
        })
        .unwrap();
    for reason in ["native_task_route_unavailable", "consultation_no_decision"] {
        store
            .write(|db| {
                assert!(matches!(
                    automatic::admit_consultation_tx(db, "t", event)?,
                    ConsultationAdmission::Run(_)
                ));
                automatic::finish_consultation_tx(
                    db,
                    "t",
                    event,
                    ConsultationDecision::Unavailable(reason),
                )?;
                assert!(matches!(
                    automatic::admit_consultation_tx(db, "t", event)?,
                    ConsultationAdmission::Waiting
                ));
                let count: i64 =
                    db.query_row("SELECT count(*) FROM pending_questions", [], |row| {
                        row.get(0)
                    })?;
                assert_eq!(count, 0);
                db.execute(
                    "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                        WHERE type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
    }
    store.write(|db| {
        let ConsultationAdmission::Run(admission) = automatic::admit_consultation_tx(db, "t", event)? else {
            panic!("available coordinator could not resume after two failed admissions");
        };
        let request = format!("stop:{event}:{admission}");
        let channel = channels::issue_tx(db, "t", &owner, Principal::TechnicalRecovery { request: &request, action: "retry" })?;
        channels::bind_session_tx(db, &channel, "coordinator-back-online")?;
        let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
        channels::record_technical_recovery_tx(db, &identity, &channel.channel_id,
            &json!({"decision":"retry","reason":"Proceed with the corrected observation and assign the remaining work."}))?;
        channels::revoke_tx(db, &channel.channel_id)?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&channel.channel_id])?;
        automatic::finish_consultation_tx(db, "t", event, ConsultationDecision::Retry)?;
        let owed = automatic::owed(db, "t")?.unwrap();
        assert_eq!(owed.evidence["strategy"], "repair");
        assert!(owed.evidence["consultation_guidance"].as_str().unwrap().contains("corrected observation"));
        assert!(automatic::resume_tx(db, "t", owed.event)?.is_some());
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        let proposed = support::with_goal(&json!({"tasks":[{"id":"remaining_work","role":"general",
            "objective":"Complete the original task on the observed checkout","dependencies":[],
            "scope":["result.md"]}],"verification":[["/usr/bin/test","-s","result.md"]]}));
        cortex_core::lifecycle::plan::accept_tx(db, "t", "coordinator", "after-recovery", &proposed)?;
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::PlanReady);
        let scheduled: i64 = db.query_row("SELECT count(*) FROM runtime_nodes
            WHERE task_id='t' AND node_id='remaining_work' AND status='pending'", [], |row| row.get(0))?;
        assert_eq!(scheduled, 1);
        Ok(())
    }).unwrap();
}

#[test]
fn path_limit_waits_for_a_channel_bound_coordinator_decision_after_restart() {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    let (event, admission) = store
        .write(|db| {
            assert_eq!(
                domain::stop_tx(db, "t", "project_unobservable_too_many_paths")?,
                TaskState::Recovering
            );
            let event = automatic::owed(db, "t")?.unwrap().event;
            let ConsultationAdmission::Run(admission) =
                automatic::admit_consultation_tx(db, "t", event)?
            else {
                panic!("consultation did not claim");
            };
            Ok((event, admission))
        })
        .unwrap();
    drop(store);
    let store = project.open();
    store
        .write(|db| {
            assert!(matches!(automatic::admit_consultation_tx(db, "t", event)?,
            ConsultationAdmission::Interrupted(prior) if prior == admission));
            automatic::finish_consultation_tx(db, "t", event, ConsultationDecision::AskOwner)?;
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Recovering);
            assert!(matches!(
                automatic::admit_consultation_tx(db, "t", event)?,
                ConsultationAdmission::Waiting
            ));
            let count: i64 = db.query_row("SELECT count(*) FROM pending_questions", [], |row| {
                row.get(0)
            })?;
            assert_eq!(count, 0);
            Ok(())
        })
        .unwrap();
    store
        .write(|db| {
            // Move only the saved wait deadline to exercise a second real admission.
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                    WHERE type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",
                [],
            )?;
            let ConsultationAdmission::Run(admission) =
                automatic::admit_consultation_tx(db, "t", event)?
            else {
                panic!("second admission is not due");
            };
            let request = format!("stop:{event}:{admission}");
            let channel = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::TechnicalRecovery {
                    request: &request,
                    action: "retry",
                },
            )?;
            channels::bind_session_tx(db, &channel, "coordinator-session")?;
            let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
            assert_eq!(identity.stage.as_deref(), Some("technical_recovery"));
            assert_eq!(
                channels::record_technical_recovery_tx(
                    db,
                    &identity,
                    &channel.channel_id,
                    &json!({"decision":"keep_both","reason":"not an admitted path decision"})
                )
                .unwrap_err()
                .code(),
                "technical_recovery_invalid_decision"
            );
            assert_eq!(
                channels::record_technical_recovery_tx(
                    db, &identity, &channel.channel_id,
                    &json!({"decision":"ask_owner","reason":"Path observation remains blocked."}),
                ).unwrap_err().code(),
                "technical_recovery_question_required",
            );
            let expected = automatic::consultation_question_actions(db, "t", &request)?;
            let options = |actions: Vec<&str>| {
                actions
                    .into_iter()
                    .map(|action| json!({"action":action,"label":format!("Choose {action}")}))
                    .collect::<Vec<_>>()
            };
            let question = |options| json!({"decision":"ask_owner","reason":"Path observation remains blocked.",
                "question":{"text":"May I change the checkout setup?",
                "description":"The path inventory exceeds the observation limit.","options":options}});
            // A refused call rolls back, as it does in the service's own transaction.
            db.execute_batch("SAVEPOINT refused")?;
            let unsupported = channels::record_technical_recovery_tx(
                db, &identity, &channel.channel_id,
                &question(options(vec!["retry", "not_an_action"])),
            ).unwrap_err();
            assert!(matches!(unsupported, cortex_core::CoreError::RecoveryQuestionActions {
                problem: "unsupported_action", .. }));
            db.execute_batch("ROLLBACK TO refused; RELEASE refused")?;
            // The same action ids in reverse order are accepted and stored in the required order.
            channels::record_technical_recovery_tx(
                db,
                &identity,
                &channel.channel_id,
                &question(options(expected.iter().rev().copied().collect())),
            )?;
            channels::revoke_tx(db, &channel.channel_id)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&channel.channel_id],
            )?;
            automatic::finish_consultation_tx(db, "t", event, ConsultationDecision::AskOwner)?;
            // The consultation found nothing more to try: a process matter is never an
            // owner question. The runtime pauses the task itself with its report, which
            // carries the consultation's assessment.
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Paused);
            let count: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE status='open'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(count, 0);
            let report: serde_json::Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='TASK_PAUSED_BY_RUNTIME'",
                [],
                |row| row.get::<_, String>(0),
            )?)?;
            assert_eq!(report["situation"], "loop_exhausted");
            assert_eq!(report["reason"], "project_unobservable_too_many_paths");
            assert_eq!(report["evidence"]["consultation"]["assessment"], "May I change the checkout setup?");
            let broken: String = db.query_row(
                "SELECT json_extract(payload_json,'$.action') FROM runtime_events WHERE type='LOOP_BROKEN' ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(broken, "runtime_pause");
            // Exhaustion does not manufacture a repair continuation. Resume only
            // opens a fresh window; the coordinator must choose any next strategy.
            let version = domain::pause_version_tx(db, "t")?;
            domain::owner_pause_tx(db, "t", &owner, "resume", true, version)?;
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
            assert!(automatic::owed(db, "t")?.is_none());
            Ok(())
        })
        .unwrap();
}

/// A consultation that keeps ending without a decision is retried on a growing delay a
/// bounded number of times; then the runtime pauses the task itself with its report
/// instead of retrying forever or asking the owner.
#[test]
fn a_consultation_without_a_decision_is_bounded_then_the_runtime_pauses() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    let event = store
        .write(|db| {
            domain::stop_tx(db, "t", "project_unobservable_too_many_paths")?;
            Ok(automatic::owed(db, "t")?.unwrap().event)
        })
        .unwrap();
    for attempt in 1..=automatic::CONSULTATION_ATTEMPT_LIMIT {
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                        WHERE type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",
                    [],
                )?;
                assert!(matches!(
                    automatic::admit_consultation_tx(db, "t", event)?,
                    ConsultationAdmission::Run(_)
                ));
                automatic::finish_consultation_tx(
                    db,
                    "t",
                    event,
                    ConsultationDecision::Unavailable("consultation_no_decision"),
                )?;
                let state = domain::task_tx(db, "t")?.0;
                if attempt < automatic::CONSULTATION_ATTEMPT_LIMIT {
                    assert_eq!(state, TaskState::Recovering, "attempt {attempt} waits");
                } else {
                    assert_eq!(state, TaskState::Paused, "the last attempt pauses");
                }
                let open: i64 =
                    db.query_row("SELECT count(*) FROM pending_questions", [], |r| r.get(0))?;
                assert_eq!(open, 0);
                Ok(())
            })
            .unwrap();
    }
    store
        .read(|db| {
            let report: serde_json::Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='TASK_PAUSED_BY_RUNTIME'",
                [],
                |row| row.get::<_, String>(0),
            )?)?;
            assert_eq!(
                report["evidence"]["consultation"]["decision"],
                "unavailable"
            );
            assert_eq!(
                report["evidence"]["consultation"]["attempts"],
                automatic::CONSULTATION_ATTEMPT_LIMIT
            );
            Ok(())
        })
        .unwrap();
}
