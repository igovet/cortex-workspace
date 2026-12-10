//! Dead ends never loop silently: two coordinator turns that ended without a decision on
//! one wait snapshot start no third turn and ask the owner; a task with no next action
//! is found by the stall watchdog; a resume asks instead of restarting the same loop.
mod support;
use cortex_core::{
    channels::{self, Principal},
    lifecycle::{self, domain, event_tx, stall, waits::dependency, TaskMachine},
    ownership::OwnerEpoch,
    scheduler::retry::infrastructure_answer_tx,
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::json;
use support::*;

fn setup() -> (Project, Store, OwnerEpoch) {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        Ok(())
    })
    .unwrap();
    (p, s, o)
}
fn node(db: &Transaction<'_>, id: &str) -> CoreResult<()> {
    db.execute(
        "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
         VALUES ('t',1,?,'worker-backend-dev','objective','[]','[\"src\"]','execution','pending')",
        [id],
    )?;
    Ok(())
}

/// The ZeroIQ shape: a parked dependency wait whose coordinator turns end twice with
/// no decision, hours apart.
fn two_empty_turns(db: &Transaction<'_>, owner: &OwnerEpoch) -> CoreResult<String> {
    node(db, "pin_pilot_visuals")?;
    let mut wait = json!({"wait_id":"ww_zero","task_id":"t","revision":1,
        "node_id":"pin_pilot_visuals","kind":"dependency","status":"parked",
        "checkpoint":{"needed_result":"npm run build:node was refused"}});
    lifecycle::waits::change_tx(db, &mut wait)?;
    let prompt = dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
    let snapshot = prompt["decision_snapshot"].as_str().unwrap().to_owned();
    for repair in [false, true] {
        assert!(dependency::pending(db, "t")?.is_some(), "turn (repair={repair}) may start");
        let channel = channels::issue_tx(
            db,
            "t",
            owner,
            Principal::DependencyHandoff { wait: "ww_zero", snapshot: &snapshot, repair },
        )?;
        channels::revoke_tx(db, &channel.channel_id)?;
        dependency::unresolved_turn(db, "t", "ww_zero", &snapshot, repair)?;
        db.execute(
            "UPDATE runtime_events SET created_at=datetime('now','-2 hours')
             WHERE task_id='t' AND type='DEPENDENCY_COORDINATOR_STARTED'",
            [],
        )?;
    }
    Ok(snapshot)
}

#[test]
fn two_empty_dependency_turns_end_the_loop_and_ask_the_owner() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            let snapshot = two_empty_turns(db, &owner)?;
            assert!(dependency::pending(db, "t")?.is_none(), "no third turn, even hours later");
            assert!(dependency::no_progress_tx(db, "t")?, "the owner question opens");
            assert!(!dependency::no_progress_tx(db, "t")?, "asked once");
            let events: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='DEPENDENCY_NO_PROGRESS'
                 AND json_extract(payload_json,'$.decision_snapshot')=?",
                [&snapshot],
                |r| r.get(0),
            )?;
            assert_eq!(events, 1);
            let (text, options): (String, String) = db.query_row(
                "SELECT text,options_json FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert!(text.contains("not progressing"));
            let options: serde_json::Value = serde_json::from_str(&options).unwrap();
            assert_eq!(options.as_array().unwrap().len(), 4);
            assert_eq!(options[2]["after"], "pause");
            assert_eq!(options[3]["action"], "close_as_is");
            // The owner's retry is new input: a fresh decision is allowed.
            let saved: serde_json::Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='USER_QUESTION_REQUESTED'",
                [],
                |r| r.get::<_, String>(0),
            )?)
            .unwrap();
            infrastructure_answer_tx(db, "t", &saved, "retry_now", Some(0))?;
            assert!(dependency::pending(db, "t")?.is_some());
            Ok(())
        })
        .unwrap();
}

#[test]
fn resume_with_an_empty_decision_asks_instead_of_restarting_the_loop() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            two_empty_turns(db, &owner)?;
            domain::owner_pause_tx(db, "t", &owner, "pause-1", false, 0)?;
            let version = domain::pause_version_tx(db, "t")?;
            domain::owner_pause_tx(db, "t", &owner, "resume-1", true, version)?;
            assert!(dependency::pending(db, "t")?.is_none(), "resume starts no identical turn");
            let open: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(open, 1, "the resumed task asks immediately");
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_task_with_no_next_action_is_escalated_by_the_stall_watchdog() {
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            node(db, "orphan")?;
            event_tx(db, "t", "TASK_PROGRESS", json!({}))?;
            let now = chrono::Utc::now().timestamp();
            assert!(!stall::stalled(db, "t", now, stall::STALL_SECS)?, "fresh task is not stalled");
            assert!(!stall::detect_tx(db, "t", now, stall::STALL_SECS)?);
            let later = now + stall::STALL_SECS + 60;
            assert!(stall::stalled(db, "t", later, stall::STALL_SECS)?);
            assert!(stall::detect_tx(db, "t", later, stall::STALL_SECS)?);
            let detected: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='STALL_DETECTED'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(detected, 1);
            let options: String = db.query_row(
                "SELECT options_json FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| r.get(0),
            )?;
            for label in ["Retry now", "Replan", "Pause", "Close as is"] {
                assert!(options.contains(label), "{label}");
            }
            // The owner-visible question is itself the wait: nothing repeats.
            assert!(!stall::stalled(db, "t", later + 3600, stall::STALL_SECS)?);
            assert!(!stall::detect_tx(db, "t", later + 3600, stall::STALL_SECS)?);
            Ok(())
        })
        .unwrap();
}
