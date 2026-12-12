//! Dead ends never loop silently: two coordinator turns that ended without a decision on
//! one wait snapshot start no third turn and return the task to its coordinator for a
//! replan; a second such dead end of the same node pauses the task with the runtime's
//! report; a task with no next action is found by the stall watchdog, handed to the
//! technical stop once and then paused; a resume never restarts the same loop. None of
//! these requires owner input. An exhausted coordinator planning attempt opens a question.
mod support;
use cortex_core::{
    channels::{self, Principal},
    lifecycle::{self, domain, event_tx, stall, waits::dependency, TaskMachine},
    ownership::OwnerEpoch,
    scheduler::retry::infrastructure_answer_tx,
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::*;

fn open_questions(db: &Transaction<'_>) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM pending_questions WHERE task_id='t' AND status='open'",
        [],
        |r| r.get(0),
    )?)
}
fn reports(db: &Transaction<'_>) -> CoreResult<Vec<Value>> {
    let rows = db
        .prepare("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id")?
        .query_map([lifecycle::runtime_pause::EVENT], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.iter().map(|r| serde_json::from_str(r).unwrap()).collect())
}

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
/// The runtime hands the checkpoint to its coordinator as a replan; a repeat after that
/// replan pauses the task with the runtime's report, and Resume allows a fresh replan.
#[test]
fn a_repeated_dependency_dead_end_after_the_replan_is_paused_by_the_runtime() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
            let snapshot = two_empty_turns(db, &owner)?;
            assert!(dependency::pending(db, "t")?.is_none(), "no third turn, even hours later");
            assert!(dependency::no_progress_tx(db, "t")?, "the runtime pauses the task");
            assert!(!dependency::no_progress_tx(db, "t")?, "paused once");
            let events: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='DEPENDENCY_NO_PROGRESS'
                 AND json_extract(payload_json,'$.decision_snapshot')=?",
                [&snapshot],
                |r| r.get(0),
            )?;
            assert_eq!(events, 1);
            assert_eq!(open_questions(db)?, 0, "no owner question");
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Paused);
            let report = reports(db)?;
            assert_eq!(report.len(), 1);
            assert_eq!(report[0]["situation"], "dependency_no_progress");
            assert_eq!(report[0]["node"], "pin_pilot_visuals");
            assert_eq!(report[0]["tried"].as_array().unwrap().len(), 2);
            assert!(report[0]["message"].as_str().unwrap().contains("waits on a dependency"));
            // The owner's Resume is new input: the runtime replans the step again.
            let version = domain::pause_version_tx(db, "t")?;
            domain::owner_pause_tx(db, "t", &owner, "resume-1", true, version)?;
            let returned: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='RETURNED_TO_COORDINATOR'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(returned, 2, "a fresh replan after Resume");
            assert_ne!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Paused);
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
fn resume_with_an_empty_decision_pauses_instead_of_restarting_the_loop() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
            two_empty_turns(db, &owner)?;
            domain::owner_pause_tx(db, "t", &owner, "pause-1", false, 0)?;
            let version = domain::pause_version_tx(db, "t")?;
            domain::owner_pause_tx(db, "t", &owner, "resume-1", true, version)?;
            assert!(dependency::pending(db, "t")?.is_none(), "resume starts no identical turn");
            assert_eq!(open_questions(db)?, 0);
            assert_eq!(
                domain::task_tx(db, "t")?.0,
                cortex_core::TaskState::Paused,
                "the resumed task is paused again by the runtime with its report"
            );
            assert_eq!(reports(db)?.len(), 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_task_with_no_next_action_is_stopped_then_paused_by_the_stall_watchdog() {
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
            assert_eq!(open_questions(db)?, 0, "no owner question");
            let action: String = db.query_row(
                "SELECT json_extract(payload_json,'$.action') FROM runtime_events WHERE task_id='t' AND type='STALL_DETECTED'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(action, "technical_stop", "the runtime's next strategy first");
            assert_ne!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Paused);
            // The continuation ran and the task is idle again: the runtime pauses it.
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',blocker=NULL WHERE task_id='t'", [])?;
            let again = later + stall::STALL_SECS + 60;
            assert!(stall::detect_tx(db, "t", again, stall::STALL_SECS)?);
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Paused);
            let report = reports(db)?;
            assert_eq!(report.len(), 1);
            assert_eq!(report[0]["situation"], "stall");
            assert_eq!(open_questions(db)?, 0);
            // The paused task is itself the recorded state: nothing repeats.
            assert!(!stall::stalled(db, "t", again + 3600, stall::STALL_SECS)?);
            assert!(!stall::detect_tx(db, "t", again + 3600, stall::STALL_SECS)?);
            Ok(())
        })
        .unwrap();
}

/// The runtime's pause report is written in the task's language; a runtime question an
/// earlier version left open in an owner store with Russian labels still resolves when
/// answered by one of those labels.
#[test]
fn russian_task_gets_a_russian_report_and_old_russian_labels_still_answer() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":"ru"}}))?;
            replanned_once(db)?;
            two_empty_turns(db, &owner)?;
            assert!(dependency::no_progress_tx(db, "t")?);
            let report = reports(db)?.pop().unwrap();
            let text = report["message"].as_str().unwrap();
            assert!(text.contains("ждёт зависимость") && text.contains("приостановил"), "the report is Russian: {text}");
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
fn a_coordinator_turn_without_a_plan_after_consultation_asks_how_to_continue() {
    use lifecycle::automatic::{self, consultation_dead_end_tx, mediate_legacy_stop_tx, owed, resume_tx, ConsultationAdmission, ConsultationDecision};
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
            assert!(!consultation_dead_end_tx(db, "t")?);
            event_tx(db, "t", "AUTOMATIC_RESUMED", json!({"stop_event":1,"evidence":{"strategy":"consult"}}))?;
            assert!(!consultation_dead_end_tx(db, "t")?);
            event_tx(db, "t", "NATIVE_COORDINATOR_CONTINUED", json!({"state":"PLANNING"}))?;

            assert!(consultation_dead_end_tx(db, "t")?);
            assert_eq!(open_questions(db)?, 0);
            let request = owed(db, "t")?.unwrap();
            assert!(automatic::consultation_requires_question(&request.evidence));
            for attempt in 0..=automatic::CONSULTATION_ATTEMPT_LIMIT {
                let ConsultationAdmission::Run(admission) = automatic::admit_consultation_tx(db, "t", request.event)? else {
                    panic!("expected an authenticated recovery admission");
                };
                assert!(automatic::owner_decision_required(db, "t", &format!("stop:{}:{admission}", request.event))?);
                let outcome = if attempt == 0 {
                    ConsultationDecision::AskOwner  // Reported without an authenticated tool receipt.
                } else {
                    ConsultationDecision::Unavailable("consultation_no_decision")
                };
                automatic::finish_consultation_tx(db, "t", request.event, outcome)?;
                assert!(matches!(automatic::admit_consultation_tx(db, "t", request.event)?, ConsultationAdmission::Waiting));
                assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Recovering);
                assert_eq!(open_questions(db)?, 0);
                db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                    WHERE task_id='t' AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'", [])?;
            }
            assert_eq!(support::coordinator_asks_for_recovery(db, "t")?, cortex_core::TaskState::WaitingUser);
            assert_eq!(open_questions(db)?, 1);
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::WaitingUser);
            assert!(reports(db)?.is_empty());
            let raw: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='USER_QUESTION_REQUESTED'",
                [], |row| row.get(0),
            )?;
            let card: Value = serde_json::from_str(&raw)?;
            assert!(card["question"].as_str().unwrap().contains("without an accepted plan"));
            assert_eq!(card["description"], "The retained technical evidence requires an owner decision.");
            assert_eq!(card["asked_by"], "coordinator");
            assert!(card["consultation_request"].as_str().unwrap().starts_with("stop:"));
            assert_eq!(card["option_ids"], json!(["retry_now","other_approach","retry_later"]));
            assert_eq!(card["recommended"], 1);
            let id = card["question_id"].as_str().unwrap();
            assert!(!consultation_dead_end_tx(db, "t")?);
            assert!(!mediate_legacy_stop_tx(db, "t")?);
            assert_eq!(open_questions(db)?, 1);

            assert!(lifecycle::waits::answer_tx(db, "t", id, "other_approach", "text", None)?);
            assert_eq!(open_questions(db)?, 0);
            let next = owed(db, "t")?.unwrap();
            assert_eq!(next.evidence["owner_choice"], "other_approach");
            assert!(resume_tx(db, "t", next.event)?.is_some());
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Planning);
            assert!(!consultation_dead_end_tx(db, "t")?);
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
