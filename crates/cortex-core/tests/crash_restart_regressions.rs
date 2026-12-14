//! Crash/restart regressions for the append-only runtime journal.
//!
//! These tests deliberately use a child test process as the crashing writer.  A
//! process exit while a Store transaction is open is the useful boundary here:
//! SQLite must roll that transaction back, while a transaction that returned
//! successfully must remain visible to the next process.  The tests then open
//! the same store again and exercise the normal reconciliation/resume paths.
#[allow(unused_imports)]
mod support;

use cortex_core::{
    lifecycle::{event_tx, TaskMachine},
    session_resume,
    OpenMode, ProjectKey, Store, StoreChannel,
};
use serde_json::json;
use std::{path::Path, process::Command};
use support::Project;

const DB_ENV: &str = "CORTEX_CRASH_REGRESSION_PROJECT";

fn open(path: &Path) -> Store {
    Store::open(
        ProjectKey::new(path, StoreChannel::Dev).unwrap(),
        OpenMode::Initialize,
    )
    .unwrap()
}

fn child(name: &str, path: &Path, expected_exit: i32) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(DB_ENV, path)
        .status()
        .unwrap();
    assert_eq!(
        status.code(),
        Some(expected_exit),
        "crash child did not reach the intended abrupt-exit boundary"
    );
}

fn crash_path() -> Option<std::path::PathBuf> {
    std::env::var_os(DB_ENV).map(std::path::PathBuf::from)
}

/// Helper invoked in a separate process.  Do not run this body in the parent
/// test process: the non-zero exit is the simulated abrupt service death.
#[test]
fn crash_child_before_commit() {
    let Some(path) = crash_path() else { return };
    let store = open(&path);
    store
        .write(|db| -> cortex_core::CoreResult<()> {
            event_tx(
                db,
                "t",
                "NATIVE_COMMAND_STARTED",
                json!({"channel_id":"crash-channel","ref":"rolled-back","argv":["check"]}),
            )?;
            // Deliberately not Rust's panic exit code: the parent must know
            // this was the intended abrupt boundary, not an assertion failure.
            std::process::exit(77);
        })
        .unwrap();
}

/// Helper invoked in a separate process after the transaction has committed.
#[test]
fn crash_child_after_commit() {
    let Some(path) = crash_path() else { return };
    let store = open(&path);
    store
        .write(|db| {
            event_tx(
                db,
                "t",
                "NATIVE_COMMAND_STARTED",
                json!({"channel_id":"crash-channel","ref":"committed","argv":["check"]}),
            )?;
            Ok::<_, cortex_core::CoreError>(())
        })
        .unwrap();
    // Exit without dropping the Store first.  The committed transaction must
    // still be visible to the next process.
    std::process::exit(78);
}

#[test]
fn abrupt_exit_before_commit_rolls_back_but_preserves_prior_independent_work() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store).create("t", "goal", "owner").unwrap();
    store
        .write(|db| {
            event_tx(
                db,
                "t",
                "WORKER_RESULT_ACCEPTED",
                json!({"assignment_ref":"independent-success","report_ref":"r1"}),
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);

    child("crash_child_before_commit", &project.0, 77);

    let reopened = project.open();
    reopened
        .read(|db| {
            let accepted: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='WORKER_RESULT_ACCEPTED'",
                [],
                |r| r.get(0),
            )?;
            let rolled_back: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.ref')='rolled-back'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(accepted, 1);
            assert_eq!(rolled_back, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn abrupt_exit_after_commit_is_recovered_once_and_uncertain_command_is_settled() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store).create("t", "goal", "owner").unwrap();
    drop(store);

    child("crash_child_after_commit", &project.0, 78);

    let store = project.open();
    let start_id: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.ref')='committed'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        store
            .read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_open_commands WHERE task_id='t' AND command_ref='committed'",
                [],
                |r| r.get::<_, i64>(0),
            )?))
            .unwrap(),
        1
    );

    // Reconciliation records the outcome once.  Reopening and reconciling
    // again must not resurrect the command or schedule a second run.
    store
        .write(|db| {
            event_tx(
                db,
                "t",
                "NATIVE_COMMAND_RECOVERED",
                json!({"ref":"committed","start_id":start_id,"handle_state":"unknown","reason":"service_restart"}),
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    let reopened = project.open();
    reopened
        .read(|db| {
            let open: i64 = db.query_row(
                "SELECT count(*) FROM runtime_open_commands WHERE task_id='t' AND command_ref='committed'",
                [],
                |r| r.get(0),
            )?;
            let starts: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.ref')='committed'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(open, 0);
            assert_eq!(starts, 1);
            Ok(())
        })
        .unwrap();
}

#[test]
fn session_resumption_is_bounded_and_claim_survives_restart_without_repeat() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store).create("t", "goal", "owner").unwrap();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref) VALUES ('t',1,'n','worker-backend-dev','work','[]','[\"src\"]','execution','failed','a1')", [])?;
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at) VALUES ('c-a1','fixture','t','thread','worker','a1','x-a1',1,'now','now')", [])?;
            event_tx(db, "t", "NATIVE_SESSION_CONFIGURED", json!({"channel_id":"c-a1","session":"S1","assignment":"a1","engine":"codex-acp","model":"m","parameters":{},"cwd":"/w","profile":"backend"}))?;
            event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({"node":"n","revision":1,"previous_assignment":"a1","failure_class":"runtime_restart"}))?;
            db.execute("UPDATE runtime_nodes SET assignment_ref='a2',status='running' WHERE task_id='t' AND node_id='n'", [])?;
            Ok(())
        })
        .unwrap();
    drop(store);

    let store = project.open();
    let candidate = store
        .read(|db| Ok(session_resume::find_tx(db, "t", "a2")?))
        .unwrap()
        .candidate
        .expect("restart should retain the prior checkpoint");
    assert_eq!(candidate.session, "S1");
    assert!(store
        .write(|db| session_resume::claim_tx(db, "t", "a2", &candidate))
        .unwrap());
    drop(store);

    let reopened = project.open();
    let again = reopened
        .read(|db| Ok(session_resume::find_tx(db, "t", "a2")?))
        .unwrap();
    assert!(again.candidate.is_none());
    assert_eq!(again.skipped, Some("session_already_continued"));
}
