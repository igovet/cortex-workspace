//! Dead ends never loop silently: two coordinator turns that ended without a decision on
//! one wait snapshot start no third turn and return the task to its coordinator for a
//! replan; a second such dead end of the same node asks the owner; a task with no next
//! action is found by the stall watchdog; a resume asks instead of restarting the same loop.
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

/// The runtime already replanned this node's dependency dead end once (since the
/// owner's last input): the next one goes to the owner.
fn replanned_once(db: &Transaction<'_>) -> CoreResult<()> {
    event_tx(
        db,
        "t",
        "RETURNED_TO_COORDINATOR",
        json!({"reason":dependency::REPLAN_REASON,"dependency":{"node":"pin_pilot_visuals"}}),
    )?;
    Ok(())
}

/// Owner store 2026-12-11 (task t_977ec5b7…, revision 10): the `evidence` worker parked
/// on a checkpoint whose needed result was a repair outside its scope, both decision
/// turns ended without a decision and the runtime asked the owner a stall question.
/// The runtime now hands the checkpoint to its coordinator as a replan instead.
#[test]
fn two_empty_dependency_turns_replan_the_task_through_its_coordinator() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            node(db, "pin_pilot_visuals")?;
            let mut wait = json!({"wait_id":"ww_repair","task_id":"t","revision":1,
                "node_id":"pin_pilot_visuals","kind":"dependency","status":"parked",
                "checkpoint":{"blocker_evidence":"scenarios.rs:411 expected a 52px phone row but observed 53px; native UI is outside this assignment's authorized changes",
                    "needed_result":"Repair the 53px phone row in the native UI, then rerun the identical fixture capture"}});
            lifecycle::waits::change_tx(db, &mut wait)?;
            let prompt = dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
            let snapshot = prompt["decision_snapshot"].as_str().unwrap().to_owned();
            for repair in [false, true] {
                assert!(dependency::pending(db, "t")?.is_some(), "turn (repair={repair}) may start");
                let channel = channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    Principal::DependencyHandoff { wait: "ww_repair", snapshot: &snapshot, repair },
                )?;
                channels::revoke_tx(db, &channel.channel_id)?;
                dependency::unresolved_turn(db, "t", "ww_repair", &snapshot, repair)?;
            }
            assert!(dependency::pending(db, "t")?.is_none(), "no third identical turn");
            assert!(dependency::no_progress_tx(db, "t")?, "the runtime acts on the dead end");
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Recovering);
            let open: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(open, 0, "the owner is not asked while the coordinator can replan");
            let returned: serde_json::Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='RETURNED_TO_COORDINATOR'",
                [],
                |r| r.get::<_, String>(0),
            )?)
            .unwrap();
            assert_eq!(returned["reason"], dependency::REPLAN_REASON);
            assert_eq!(returned["handoff"]["node"], "pin_pilot_visuals");
            assert_eq!(returned["dependency"]["wait_id"], "ww_repair");
            assert_eq!(returned["dependency"]["decision_snapshot"], snapshot.as_str());
            assert!(returned["dependency"]["checkpoint"]["needed_result"]
                .as_str()
                .unwrap()
                .contains("Repair the 53px phone row"));
            let recorded: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='DEPENDENCY_NO_PROGRESS'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(recorded, 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_repeated_dependency_dead_end_after_the_replan_asks_the_owner() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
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
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Executing);
            Ok(())
        })
        .unwrap();
}

#[test]
fn no_owner_question_while_independent_work_is_still_running() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            node(db, "other_worker")?;
            db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref='a_other' WHERE node_id='other_worker'",
                [],
            )?;
            two_empty_turns(db, &owner)?;
            assert!(!dependency::no_progress_tx(db, "t")?, "a sibling worker is still running: no question");
            let open: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(open, 0);
            let recorded: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='DEPENDENCY_NO_PROGRESS'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(recorded, 0, "nothing recorded either, so the later decision stays open");
            Ok(())
        })
        .unwrap();
}

#[test]
fn resume_with_an_empty_decision_asks_instead_of_restarting_the_loop() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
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

/// The fixed option labels of a runtime question are English whatever the task language
/// (the body stays in the task's language); a question already open in an owner store with
/// Russian labels still resolves when answered by one of those labels.
#[test]
fn russian_task_gets_english_option_labels_and_old_russian_labels_still_answer() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":"ru"}}))?;
            replanned_once(db)?;
            two_empty_turns(db, &owner)?;
            assert!(dependency::no_progress_tx(db, "t")?);
            let (text, options): (String, String) = db.query_row(
                "SELECT text,options_json FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert!(text.contains("не продвигается"), "the body stays Russian: {text}");
            let options: serde_json::Value = serde_json::from_str(&options).unwrap();
            let labels: Vec<_> = options
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o["label"].as_str().unwrap())
                .collect();
            assert_eq!(
                labels,
                [
                    "Retry now (allow it to try again)",
                    "Replan the step",
                    "Pause the task",
                    "Close as is"
                ]
            );
            let choice = |db: &Transaction<'_>, id: &str| -> CoreResult<String> {
                Ok(db.query_row(
                    "SELECT json_extract(payload_json,'$.choice') FROM runtime_events
                     WHERE task_id='t' AND type='INFRASTRUCTURE_QUESTION_ANSWERED'
                       AND json_extract(payload_json,'$.question_id')=?",
                    [id],
                    |r| r.get(0),
                )?)
            };
            // A question stored by an earlier version carries Russian labels.
            let old = |id: &str| {
                json!({"question_id":id,
                "options":["Повторить сейчас","Перепланировать шаг","Поставить задачу на паузу","Закрыть как есть"],
                "option_ids":["retry_now","replan","pause","close_as_is"],
                "runtime_infra":{"node":"","class":"stall"}})
            };
            infrastructure_answer_tx(db, "t", &old("pq_old"), "Закрыть как есть", None)?;
            assert_eq!(choice(db, "pq_old")?, "close_as_is");
            infrastructure_answer_tx(db, "t", &old("pq_old2"), "Поставить задачу на паузу", None)?;
            assert_eq!(choice(db, "pq_old2")?, "pause");
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_coordinator_turn_without_a_plan_after_the_consultation_asks_the_owner() {
    use lifecycle::automatic::consultation_dead_end_tx;
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
            // Not after a consultation: nothing to guard.
            assert!(!consultation_dead_end_tx(db, "t")?);
            event_tx(db, "t", "AUTOMATIC_RESUMED", json!({"stop_event":1,"evidence":{"strategy":"consult"}}))?;
            // No coordinator turn has ended since the resume.
            assert!(!consultation_dead_end_tx(db, "t")?);
            event_tx(db, "t", "NATIVE_COORDINATOR_CONTINUED", json!({"state":"PLANNING"}))?;
            assert!(consultation_dead_end_tx(db, "t")?, "the owner question opens");
            let (options, ids): (String, String) = db.query_row(
                "SELECT q.options_json,json_extract(e.payload_json,'$.option_ids') FROM pending_questions q,
                 runtime_events e WHERE q.task_id='t' AND q.status='open' AND e.type='USER_QUESTION_REQUESTED'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let options: serde_json::Value = serde_json::from_str(&options).unwrap();
            let labels: Vec<_> = options.as_array().unwrap().iter().map(|o| o["label"].as_str().unwrap()).collect();
            assert_eq!(labels, ["Retry now", "Pause the task", "Close as is"]);
            assert_eq!(options[1]["after"], "pause");
            assert_eq!(options[2]["action"], "close_as_is");
            assert_eq!(ids, r#"["retry_now","pause","close_as_is"]"#);
            // Asked once; the open question keeps the driver ended.
            assert!(consultation_dead_end_tx(db, "t")?);
            let asked: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(asked, 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_plan_after_the_consultation_is_not_a_dead_end() {
    use lifecycle::automatic::consultation_dead_end_tx;
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
            event_tx(db, "t", "AUTOMATIC_RESUMED", json!({"stop_event":1,"evidence":{"strategy":"consult"}}))?;
            event_tx(db, "t", "NATIVE_COORDINATOR_CONTINUED", json!({"state":"PLANNING"}))?;
            event_tx(db, "t", "PLAN_ACCEPTED", json!({}))?;
            assert!(!consultation_dead_end_tx(db, "t")?);
            Ok(())
        })
        .unwrap();
}

fn parked_blocker(db: &Transaction<'_>, id: &str, blocker: &str) -> CoreResult<()> {
    node(db, "pin_pilot_visuals")?;
    let mut wait = json!({"wait_id":id,"task_id":"t","revision":1,
        "node_id":"pin_pilot_visuals","kind":"dependency","status":"parked",
        "checkpoint":{"blocker_evidence":blocker}});
    lifecycle::waits::change_tx(db, &mut wait)
}

#[test]
fn a_blocker_the_runtime_repaired_is_released_without_coordinator_or_owner_question() {
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            parked_blocker(
                db,
                "ww_fixed",
                "outside_command npm run build:node returned shared_file_proposal_only before execution",
            )?;
            assert!(!dependency::no_progress_tx(db, "t")?, "no owner question");
            assert!(dependency::pending(db, "t")?.is_none(), "no coordinator turn");
            let open: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t' AND status='open'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(open, 0);
            assert!(
                dependency::awaiting_decision(db, "t", 1)?.is_empty(),
                "the pending node is no longer held back"
            );
            let released: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                [dependency::RUNTIME_RELEASED_EVENT],
                |r| r.get(0),
            )?;
            assert_eq!(released, 1);
            // Only once per node: the same blocker again takes the normal route.
            let mut again = json!({"wait_id":"ww_again","task_id":"t","revision":1,
                "node_id":"pin_pilot_visuals","kind":"dependency","status":"parked",
                "checkpoint":{"blocker_evidence":"outside_command shared_file_proposal_only"}});
            lifecycle::waits::change_tx(db, &mut again)?;
            assert!(!dependency::release_runtime_fixed_tx(db, "t")?);
            assert!(dependency::pending(db, "t")?.is_some());
            Ok(())
        })
        .unwrap();
}

#[test]
fn an_unrelated_blocker_is_not_released_by_the_runtime() {
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            parked_blocker(db, "ww_other", "needs the producer's design report")?;
            assert!(!dependency::release_runtime_fixed_tx(db, "t")?);
            assert!(dependency::pending(db, "t")?.is_some());
            Ok(())
        })
        .unwrap();
}
