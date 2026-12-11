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
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::WaitingUser);
            let count: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE status='open'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(count, 1);
            let text: String = db.query_row("SELECT text FROM pending_questions WHERE status='open'", [], |row| row.get(0))?;
            assert_eq!(text, "May I change the checkout setup?");
            let stored: String = db.query_row("SELECT options_json FROM pending_questions WHERE status='open'", [], |row| row.get(0))?;
            let labels: Vec<String> = serde_json::from_str::<Vec<serde_json::Value>>(&stored)?
                .iter().map(|o| o["label"].as_str().unwrap().to_owned()).collect();
            let wanted: Vec<String> = expected.iter().map(|a| format!("Choose {a}")).collect();
            assert_eq!(labels, wanted);
            Ok(())
        })
        .unwrap();
}
