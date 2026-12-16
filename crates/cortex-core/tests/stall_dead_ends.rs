//! Dead ends never loop silently: two coordinator turns that ended without a decision on
//! one wait snapshot start no third turn and return the task to its coordinator for a
//! replan. A repeated dead end routes one delivery decision after settlement.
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
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id",
        )?
        .query_map([lifecycle::runtime_pause::EVENT], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .iter()
        .map(|r| serde_json::from_str(r).unwrap())
        .collect())
}
fn delivery(db: &Transaction<'_>) -> CoreResult<Value> {
    assert_eq!(
        domain::task_tx(db, "t")?.0,
        cortex_core::TaskState::WaitingUser
    );
    assert!(lifecycle::question_routing::pending(db, "t")?);
    assert_eq!(open_questions(db)?, 0);
    assert!(reports(db)?.is_empty());
    let (count, raw): (i64, String) = db.query_row(
        "SELECT count(*),json_extract(payload_json,'$.facts')
        FROM runtime_events WHERE task_id='t' AND type='OWNER_ROUTING_QUESTION_REQUESTED'
        AND json_extract(payload_json,'$.kind')='technical_delivery_scope'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    assert_eq!(count, 1);
    Ok(serde_json::from_str(&raw)?)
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
    exhaust_current(db, owner, "ww_zero")
}

fn exhaust_current(db: &Transaction<'_>, owner: &OwnerEpoch, id: &str) -> CoreResult<String> {
    let snapshot = exhaust_turn(db, owner, id, false)?;
    assert_eq!(exhaust_turn(db, owner, id, true)?, snapshot);
    Ok(snapshot)
}

fn exhaust_turn(
    db: &Transaction<'_>,
    owner: &OwnerEpoch,
    id: &str,
    repair: bool,
) -> CoreResult<String> {
    let pending = dependency::pending(db, "t")?.unwrap();
    assert_eq!(pending["wait_id"], id);
    assert_eq!(pending["repair"] == true, repair);
    let prompt = dependency::prompt(db, "t", pending)?;
    let snapshot = prompt["decision_snapshot"].as_str().unwrap().to_owned();
    let channel = channels::issue_tx(
        db,
        "t",
        owner,
        Principal::DependencyHandoff {
            wait: id,
            snapshot: &snapshot,
            repair,
        },
    )?;
    channels::revoke_tx(db, &channel.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel.channel_id],
    )?;
    dependency::unresolved_turn(db, "t", id, &snapshot, repair)?;
    db.execute(
        "UPDATE runtime_events SET created_at=datetime('now','-2 hours')
             WHERE task_id='t' AND type='DEPENDENCY_COORDINATOR_STARTED'",
        [],
    )?;
    Ok(snapshot)
}

#[test]
fn exhausted_infrastructure_can_reach_its_linked_consumer() {
    let (_project, store, _owner) = setup();
    store.write(|db|{
        node(db,"producer")?;
        node(db,"consumer")?;
        let mut wait=json!({"wait_id":"linked","task_id":"t","revision":1,"node_id":"consumer",
            "kind":"dependency","status":"parked","checkpoint":{"needed_result":"producer output"}});
        lifecycle::waits::change_tx(db,&mut wait)?;
        event_tx(db,"t","ASSIGNMENT_RETRIED",json!({"revision":1,"node":"producer",
            "infrastructure_exhausted":{"reason":"worker_lost","items":["producer"],
                "blocked":"No worker remained","tried":["worker retries"],
                "details":{"key":"failure","node_id":"producer"}}}))?;
        assert!(!cortex_core::scheduler::retry::route_exhausted_tx(db,"t")?);
        wait["decision"]=json!("linked");
        wait["producer"]=json!("producer");
        lifecycle::waits::change_tx(db,&mut wait)?;
        assert!(cortex_core::scheduler::retry::route_exhausted_tx(db,"t")?);
        assert_eq!(delivery(db)?["details"]["node_id"],"producer");
        Ok(())
    }).unwrap();
}

#[test]
fn exhausted_checkpoints_route_together_after_temporary_settlement() {
    for repeated in [false, true] {
        let (_project, store, owner) = setup();
        store.write(|db|{
            if repeated {
                event_tx(db,"t","RETURNED_TO_COORDINATOR",json!({
                    "reason":dependency::REPLAN_REASON,
                    "dependency":{"node":"old"},"dependencies":[{"node":"old"},{"node":"second"}]
                }))?;
            }
            for id in ["first","second","linked"] {
                node(db,id)?;
                let mut wait=json!({"wait_id":id,"task_id":"t","revision":1,"node_id":id,
                    "kind":"dependency","status":"parked","checkpoint":{"needed_result":id}});
                if id=="linked" {
                    wait["decision"]=json!("linked");
                    wait["producer"]=json!("first");
                }
                lifecycle::waits::change_tx(db,&mut wait)?;
            }
            let snapshot=exhaust_turn(db,&owner,"first",false)?;
            assert_eq!(exhaust_turn(db,&owner,"second",false)?,snapshot);
            assert_eq!(exhaust_turn(db,&owner,"first",true)?,snapshot);
            assert!(!dependency::no_progress_tx(db,"t")?,"second still has its repair");
            assert_eq!(exhaust_turn(db,&owner,"second",true)?,snapshot);
            assert!(dependency::pending(db,"t")?.is_none());
            db.execute("UPDATE delegation_provisioning SET status='starting' WHERE task_id='t'",[])?;
            assert!(!dependency::no_progress_tx(db,"t")?);
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE task_id='t'",[])?;
            assert!(dependency::no_progress_tx(db,"t")?);
            assert!(!dependency::no_progress_tx(db,"t")?);
            let details=if repeated {
                let decision=delivery(db)?;
                assert_eq!(decision["details"]["undelivered"].as_array().unwrap().len(),2);
                decision["details"].clone()
            } else {
                assert_eq!(domain::task_tx(db,"t")?.0,cortex_core::TaskState::Recovering);
                let raw:String=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t'
                    AND type='RETURNED_TO_COORDINATOR' ORDER BY id DESC LIMIT 1",[],|row| row.get(0))?;
                serde_json::from_str(&raw)?
            };
            let dependencies=details["dependencies"].as_array().unwrap();
            assert_eq!(dependencies.len(),2);
            for id in ["first","second"] {
                assert!(dependencies.iter().any(|d| d["wait_id"]==id && d["node"]==id
                    && d["decision_snapshot"]==snapshot && d["checkpoint"]["needed_result"]==id && d["turns"]==2));
            }
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='DEPENDENCY_NO_PROGRESS'",[],|r|r.get::<_,i64>(0))?,2);
            Ok(())
        }).unwrap();
    }
}

/// The runtime already replanned this node's dependency dead end once (since the
/// owner's last input): the next one requires a coordinator delivery decision.
fn replanned_once(db: &Transaction<'_>) -> CoreResult<()> {
    event_tx(
        db,
        "t",
        "RETURNED_TO_COORDINATOR",
        json!({"reason":dependency::REPLAN_REASON,"dependency":{"node":"pin_pilot_visuals"}}),
    )?;
    Ok(())
}

#[test]
fn repeated_dependency_does_not_replace_an_active_or_uncertain_action() {
    for blocker in ["session", "command", "cancellation", "question"] {
        let (_project, store, owner) = setup();
        store.write(|db| {
            replanned_once(db)?;
            two_empty_turns(db,&owner)?;
            match blocker {
                "session" => {db.execute("UPDATE delegation_provisioning SET status='starting' WHERE task_id='t'",[])?;}
                "command" => {db.execute("INSERT INTO runtime_requests VALUES ('t','action','old','outside_command','fixture',?)",
                    [json!({"complete":true,"settled":true,"reply":{"structuredContent":{"outcome_unknown":true}}}).to_string()])?;}
                "cancellation" => { event_tx(db,"t","LIVE_ASSIGNMENTS_CANCELLED",json!({"assignment_refs":["a"]}))?; }
                "question" => {
                    let mut wait=json!({"wait_id":"worker","task_id":"t","revision":1,"node_id":"peer","kind":"question","status":"open"});
                    lifecycle::waits::change_tx(db,&mut wait)?;
                }
                _ => unreachable!(),
            }
            assert!(!dependency::no_progress_tx(db,"t")?,"{blocker}");
            assert_eq!(domain::task_tx(db,"t")?.0,cortex_core::TaskState::Executing);
            assert!(!lifecycle::question_routing::pending(db,"t")?);
            assert!(reports(db)?.is_empty());
            Ok(())
        }).unwrap();
    }
}

/// Owner store 2026-12-11 (task t_977ec5b7…, revision 10): the `evidence` worker parked
/// on a checkpoint whose needed result was a repair outside its scope, both decision
/// turns ended without a decision and the runtime asked the owner a stall question.
/// The runtime hands the checkpoint to its coordinator as a replan; a repeat after that
/// replan carries the checkpoint into a delivery decision.
#[test]
fn a_repeated_dependency_dead_end_routes_its_checkpoint_once() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
            let snapshot = two_empty_turns(db, &owner)?;
            assert!(dependency::pending(db, "t")?.is_none(), "no third turn, even hours later");
            assert!(dependency::no_progress_tx(db, "t")?);
            assert!(!dependency::no_progress_tx(db, "t")?, "staged once");
            let events: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='DEPENDENCY_NO_PROGRESS'
                 AND json_extract(payload_json,'$.decision_snapshot')=?",
                [&snapshot],
                |r| r.get(0),
            )?;
            assert_eq!(events, 1);
            let facts=delivery(db)?;
            assert_eq!(facts["reason"],"dependency_no_progress");
            assert_eq!(facts["details"]["dependency"]["decision_snapshot"],snapshot);
            assert_eq!(facts["details"]["dependency"]["wait_id"],"ww_zero");
            assert_eq!(facts["details"]["dependency"]["checkpoint"]["needed_result"],"npm run build:node was refused");
            assert_eq!(facts["details"]["undelivered"][0]["id"],"pin_pilot_visuals");
            assert_eq!(facts["tried"].as_array().unwrap().len(),2);
            assert!(facts["blocked"].as_str().unwrap().contains("waits on a dependency"));
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_legacy_dependency_without_checkpoint_details_reaches_the_coordinator() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
            node(db, "pin_pilot_visuals")?;
            let mut wait = json!({"wait_id":"legacy","task_id":"t","revision":1,
                "node_id":"pin_pilot_visuals","kind":"dependency","status":"parked"});
            lifecycle::waits::change_tx(db, &mut wait)?;
            exhaust_current(db, &owner, "legacy")?;
            assert!(dependency::no_progress_tx(db, "t")?);
            let facts = delivery(db)?;
            assert_eq!(facts["details"]["dependency"]["wait_id"], "legacy");
            assert!(facts["details"]["dependency"]["checkpoint"].is_null());
            assert_eq!(
                facts["details"]["undelivered"][0]["id"],
                "pin_pilot_visuals"
            );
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
fn explicit_pause_wins_until_resume_then_routes_without_an_identical_turn() {
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            replanned_once(db)?;
            two_empty_turns(db, &owner)?;
            domain::owner_pause_tx(db, "t", &owner, "pause-1", false, 0)?;
            assert!(!dependency::no_progress_tx(db, "t")?);
            assert_eq!(domain::task_tx(db, "t")?.0, cortex_core::TaskState::Paused);
            assert!(!lifecycle::question_routing::pending(db, "t")?);
            let version = domain::pause_version_tx(db, "t")?;
            domain::owner_pause_tx(db, "t", &owner, "resume-1", true, version)?;
            assert!(
                dependency::pending(db, "t")?.is_none(),
                "resume starts no identical turn"
            );
            assert_eq!(open_questions(db)?, 0);
            assert_eq!(delivery(db)?["reason"], "dependency_no_progress");
            Ok(())
        })
        .unwrap();
}

#[test]
fn the_stall_watchdog_uses_one_technical_stop_then_routes_the_graph() {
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
            // The continuation ran and the task is idle again.
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',blocker=NULL WHERE task_id='t'", [])?;
            node(db,"second_orphan")?;
            let again = later + stall::STALL_SECS + 60;
            assert!(stall::detect_tx(db, "t", again, stall::STALL_SECS)?);
            let facts=delivery(db)?;
            assert_eq!(facts["reason"],"stall");
            // A technical consultation has no authority to drop the previous
            // unfinished node. Both steps still need the coordinator's decision.
            assert_eq!(facts["details"]["graph"]["ready_unassigned"],json!(["orphan", "second_orphan"]));
            assert_eq!(facts["details"]["undelivered"][0]["statement"],"objective");
            assert_eq!(open_questions(db)?, 0);
            // The delivery decision is itself the recorded state.
            assert!(!stall::stalled(db, "t", again + 3600, stall::STALL_SECS)?);
            assert!(!stall::detect_tx(db, "t", again + 3600, stall::STALL_SECS)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_retry_timer_is_a_waker_even_without_a_driver() {
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            node(db, "delayed")?;
            let later = chrono::Utc::now().timestamp() + stall::STALL_SECS + 60;
            event_tx(
                db,
                "t",
                "ASSIGNMENT_RETRIED",
                json!({"revision":1,"node":"delayed","retry_not_before":later + 60}),
            )?;
            assert!(!stall::stalled(db, "t", later, stall::STALL_SECS)?);
            assert!(!stall::detect_tx(db, "t", later, stall::STALL_SECS)?);
            assert!(lifecycle::liveness::recover_tx(db, "t", later)?.is_none());
            assert!(stall::stalled(db, "t", later + 60, stall::STALL_SECS)?);
            Ok(())
        })
        .unwrap();
}

/// The delivery report is written in the task's language; a runtime question an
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
            let report = delivery(db)?;
            let text = report["blocked"].as_str().unwrap();
            assert!(text.contains("ждёт зависимость"), "the report is Russian: {text}");
            assert_eq!(report["language"],"ru");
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
fn a_coordinator_turn_without_a_plan_recovers_without_repeating_an_owner_question() {
    use lifecycle::automatic::{consultation_dead_end_tx, owed};
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
            assert!(!consultation_dead_end_tx(db, "t")?);
            event_tx(
                db,
                "t",
                "AUTOMATIC_RESUMED",
                json!({"stop_event":1,"evidence":{"strategy":"consult"}}),
            )?;
            assert!(!consultation_dead_end_tx(db, "t")?);
            event_tx(
                db,
                "t",
                "NATIVE_COORDINATOR_CONTINUED",
                json!({"state":"PLANNING"}),
            )?;

            assert!(consultation_dead_end_tx(db, "t")?);
            assert_eq!(open_questions(db)?, 0);
            assert_eq!(
                domain::task_tx(db, "t")?.0,
                cortex_core::TaskState::WaitingUser
            );
            assert!(owed(db, "t")?.is_none());
            assert!(lifecycle::question_routing::pending(db, "t")?);
            assert!(reports(db)?.is_empty());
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
            event_tx(
                db,
                "t",
                "AUTOMATIC_RESUMED",
                json!({"stop_event":1,"evidence":{"strategy":"consult"}}),
            )?;
            event_tx(
                db,
                "t",
                "NATIVE_COORDINATOR_CONTINUED",
                json!({"state":"PLANNING"}),
            )?;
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
fn refusal_in_checkpoint_prose_does_not_authorize_restarting_the_worker() {
    let (_project, store, _owner) = setup();
    store
        .write(|db| {
            parked_blocker(
                db,
                "ww_fixed",
                "outside_command npm run build:node returned shared_file_proposal_only before execution",
            )?;
            assert!(!dependency::no_progress_tx(db, "t")?);
            assert_eq!(dependency::pending(db, "t")?.unwrap()["wait_id"], "ww_fixed");
            assert_eq!(
                dependency::awaiting_decision(db, "t", 1)?,
                vec!["pin_pilot_visuals".to_owned()]
            );
            assert_eq!(open_questions(db)?, 0);
            assert!(reports(db)?.is_empty());
            Ok(())
        })
        .unwrap();
}
