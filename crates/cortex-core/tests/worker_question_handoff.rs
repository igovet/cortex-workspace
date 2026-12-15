//! A coordinator decision can commit before the worker receives its reply.
mod support;

use cortex_core::{
    channels::{self, Principal},
    lifecycle::{
        waits::{self, question_consultation as consultation, QuestionForm, QuestionPresentation},
        TaskMachine,
    },
};
use serde_json::json;
use support::Project;

#[test]
fn committed_coordinator_answer_survives_reopen_before_worker_reply() {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "Choose check order", "owner")
        .unwrap();
    let forms = [QuestionForm {
        question: "Run the integration suite first?".into(),
        description: None,
        options: vec![
            json!({"label":"Integration first","recommended":true}),
            json!("Unit first"),
        ],
    }];
    let source = || QuestionPresentation {
        forms: &forms,
        topics: &[],
    };
    let (worker, proposal) = store
        .write(|db| {
            db.execute_batch(
                "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t';
                 INSERT INTO runtime_nodes VALUES
                 ('t',1,'checks','worker-general','Check','[]','[]','execution','running','a',NULL);",
            )?;
            let worker = channels::issue_tx(db, "t", &owner, Principal::Worker { assignment: "a" })?;
            channels::bind_session_tx(db, &worker, "worker-session")?;
            let id = channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
            let proposal = consultation::request(db, &id, &worker.channel_id, "checks", source())?;
            let pending = consultation::pending(db, "t", Some(&proposal))?.unwrap();
            assert_eq!(pending.assignment, "a");
            assert!(!pending.started);
            assert!(consultation::outcome(db, "t", &proposal)?.is_none());
            let coordinator = channels::issue_tx(
                db, "t", &owner, Principal::OwnerDecision { obstacle: &proposal },
            )?;
            channels::bind_session_tx(db, &coordinator, "coordinator-session")?;
            channels::authenticate(db, &coordinator.channel_id, coordinator.secret(), true)?;
            let args = json!({"worker_question_ref":proposal,"request_key":"resolve","answer":"Unit first"});
            consultation::resolve(db, "t", &coordinator.channel_id, "resolve", "worker_question_resolve", &args)?;
            channels::revoke_tx(db, &coordinator.channel_id)?;
            Ok((worker, proposal))
        })
        .unwrap();
    drop(store);

    let reopened = project.open();
    let receipt = reopened
        .write(|db| {
            let id = channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
            assert!(consultation::pending(db, "t", None)?.is_none());
            assert_eq!(
                consultation::request(db, &id, &worker.channel_id, "checks", source())?,
                proposal
            );
            let decision = consultation::outcome(db, "t", &proposal)?.unwrap();
            let reply =
                consultation::reply_tx(db, "t", &worker.channel_id, "checks", source(), &decision)?;
            assert_eq!(reply["status"], "answered_by_coordinator");
            assert_eq!(reply["answer"], "Unit first");
            assert_eq!(reply["answer_source"], "coordinator");
            assert!(waits::projection_tx(db, "t")?.is_empty());
            Ok(reply)
        })
        .unwrap();
    drop(reopened);

    let store = project.open();
    store
        .write(|db| {
            channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
            assert_eq!(
                waits::question_replay_tx(db, "t", &worker.channel_id, "checks", &forms, &[])?,
                Some(receipt)
            );
            for (kind, expected) in [
                ("WORKER_QUESTION_CONSULTATION_REQUESTED", 1),
                ("WORKER_QUESTION_CONSULTATION_SETTLED", 1),
                ("OWNER_QUESTION_DECIDED_BY_RUNTIME", 0),
            ] {
                let count: i64 = db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [kind],
                    |row| row.get(0),
                )?;
                assert_eq!(count, expected, "{kind}");
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(support::count(&store, "pending_questions"), 0);
}
