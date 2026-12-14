//! A replacement after an infrastructure interruption continues the same work: it
//! receives the runtime-built checkpoint and no recorded command is run again. Pause
//! and resume events say who caused them.
mod support;
use cortex_core::{
    lifecycle::{
        domain::{owner_pause_as_tx, owner_pause_tx, pause_version_tx, PauseInitiator},
        event_tx, TaskMachine,
    },
    ports::ProcessObservation,
    scheduler::retry::*,
    worker_checkpoint, CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::*;

fn setup() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        Ok(())
    })
    .unwrap();
    (p, s)
}
fn running(
    db: &Transaction<'_>,
    node: &str,
    assignment: &str,
    attempt: &str,
    channel: &str,
) -> CoreResult<()> {
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
        VALUES ('t',1,?,'worker-backend-dev','work','[]','[\".\"]','execution','running',?)",(node,assignment))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,'t',?,'worker-backend-dev','ready','terminated',?,?,1,'now','now')",(assignment,attempt,channel,format!("es-{attempt}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture','t','thread','worker',?,?,1,'now')",(channel,assignment,attempt))?;
    event_tx(
        db,
        "t",
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":assignment,"node":node,"revision":1}),
    )?;
    Ok(())
}
fn receipt(
    db: &Transaction<'_>,
    channel: &str,
    key: &str,
    op: &str,
    body: Value,
) -> CoreResult<()> {
    db.execute(
        "INSERT INTO runtime_requests VALUES ('t',?,?,?,'d',?)",
        (key, channel, op, body.to_string()),
    )?;
    Ok(())
}
fn lose(s: &Store, assignment: &str, attempt: &str, cause: &str, class: &str, ending: Value) {
    s.write(|db| {
        record_attempt_ending_tx(db, "t", assignment, attempt, cause, class, &ending)?;
        retry_lost_tx(
            db,
            "t",
            &RetryObservation {
                assignment,
                attempt: Some(attempt),
                process: ProcessObservation::ConfirmedExited,
                now: 100.0,
                window: RetryWindow::default(),
            },
        )
    })
    .unwrap();
}

#[test]
fn an_interrupted_workers_replacement_receives_its_checkpoint_and_recorded_commands() {
    let (_p, s) = setup();
    s.write(|db| {
        running(db, "n", "a1", "x1", "c1")?;
        receipt(db, "c1", "k1", "command_run", json!({"argv":["cargo","test","-p","core"],"cwd":"/w","complete":true,"exit_code":101,"failure":null,"output":"SECRET OUTPUT"}))?;
        receipt(db, "c1", "k2", "command_run", json!({"argv":["cargo","fmt"],"complete":true,"exit_code":0}))?;
        receipt(db, "c1", "k3", "command_run", json!({"argv":["sleep","99"],"complete":false,"settled":true,"settled_by":"runtime_reverify"}))?;
        receipt(db, "c1", "k4", "project_edit", json!({"complete":true,"revision":"r"}))?;
        receipt(db, "c1", "k5", "project_write", json!({"complete":true}))?;
        event_tx(db, "t", "REPORT_PAGE_READ", json!({"assignment_ref":"a1","channel_id":"c1","attempt":"x1","report_id":"r_1","sha256":"abcdef0123456789","start_character":0,"end_character":500,"total_characters":500}))?;
        event_tx(db, "t", worker_checkpoint::RECORDED, json!({"assignment_ref":"a1","node":"n","revision":1,"reason":"service_stop",
            "changes":{"available":true,"summary":{"changed_files":1,"files":[{"path":"src/lib.rs","status":"M","added":"3","removed":"1"}],"clipped":false}}}))?;
        Ok(())
    })
    .unwrap();
    // A restart marker alone cannot establish that the interrupted command
    // ended. Require a real settlement before allowing a replacement.
    assert_eq!(
        s.write(|db| {
            record_attempt_ending_tx(
                db,
                "t",
                "a1",
                "x1",
                "native_service_stopped",
                "runtime_restart",
                &json!({}),
            )?;
            retry_lost_tx(
                db,
                "t",
                &RetryObservation {
                    assignment: "a1",
                    attempt: Some("x1"),
                    process: ProcessObservation::ConfirmedExited,
                    now: 100.0,
                    window: RetryWindow::default(),
                },
            )
        })
        .unwrap_err()
        .code(),
        "lost_worker_action_outcome_unknown"
    );
    s.write(|db| {
        db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND actor='c1' AND request_key='k3'",
            [json!({"argv":["sleep","99"],"complete":false,"settled":true,
                "failure":"command_not_started","launched":false,"outcome":"not_started","settlement_evidence":"no_supervisor_bound"}).to_string()])?;
        Ok(())
    }).unwrap();
    lose(
        &s,
        "a1",
        "x1",
        "native_service_stopped",
        "runtime_restart",
        json!({"cause":"native_service_stopped","exit":"signal:15","transport_close":"host_shutdown"}),
    );
    let checkpoint = s
        .read(|db| worker_checkpoint::continuation(db, "t", 1, "n"))
        .unwrap()
        .unwrap();
    assert_eq!(checkpoint["resumes_assignment"], "a1");
    assert_eq!(checkpoint["interruption"]["class"], "runtime_restart");
    let done = checkpoint["completed_commands"].as_array().unwrap();
    assert_eq!(done.len(), 2);
    assert_eq!(done[0]["command"], "cargo test -p core");
    assert_eq!(done[0]["exit_code"], 101);
    assert_eq!(done[1]["command"], "cargo fmt");
    assert!(
        !checkpoint.to_string().contains("SECRET OUTPUT"),
        "output is never copied"
    );
    assert_eq!(checkpoint["unsettled_commands"][0]["command"], "sleep 99");
    assert_eq!(checkpoint["file_operations_recorded"], 2);
    assert_eq!(checkpoint["reports_already_read"][0]["report_id"], "r_1");
    assert_eq!(
        checkpoint["changes_in_your_copy"]["summary"]["files"][0]["path"],
        "src/lib.rs"
    );
    assert!(checkpoint["rules"]
        .as_str()
        .unwrap()
        .contains("Do not rerun a command listed under completed_commands"));
    // Restart recovery states the same receipt eligibility as a dependency continuation.
    let rules = checkpoint["rules"].as_str().unwrap();
    assert!(
        rules.contains("needs a receipt from this attempt"),
        "{rules}"
    );
    assert!(rules.contains("evidence_gap foreign_attempt"));

    // A second interruption keeps the first attempt's commands.
    s.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='running',assignment_ref='a2' WHERE node_id='n'", [])?;
        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
            VALUES ('a2','t','x2','worker-backend-dev','ready','terminated','c2','es-x2',1,'now','now')", [])?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
            VALUES ('c2','fixture','t','thread','worker','a2','x2',1,'now')", [])?;
        receipt(db, "c2", "k6", "command_run", json!({"argv":["cargo","clippy"],"complete":true,"exit_code":0}))?;
        Ok(())
    })
    .unwrap();
    lose(
        &s,
        "a2",
        "x2",
        "native_task_interrupted",
        "owner_paused",
        json!({"cause":"native_task_interrupted","owner_paused":true}),
    );
    let again = s
        .read(|db| worker_checkpoint::continuation(db, "t", 1, "n"))
        .unwrap()
        .unwrap();
    let commands: Vec<_> = again["completed_commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["command"].as_str().unwrap())
        .collect();
    assert_eq!(
        commands,
        ["cargo test -p core", "cargo fmt", "cargo clippy"]
    );
    assert_eq!(again["resumes_assignment"], "a2");
}

#[test]
fn a_quality_failure_carries_no_checkpoint() {
    let (_p, s) = setup();
    s.write(|db| {
        running(db, "n", "a1", "x1", "c1")?;
        receipt(
            db,
            "c1",
            "k1",
            "command_run",
            json!({"argv":["true"],"complete":true,"exit_code":0}),
        )
    })
    .unwrap();
    lose(
        &s,
        "a1",
        "x1",
        "turn_ended",
        "result_refused",
        json!({"cause":"turn_ended","refused_results":2}),
    );
    assert!(s
        .read(|db| worker_checkpoint::continuation(db, "t", 1, "n"))
        .unwrap()
        .is_none());
}

#[test]
fn pause_and_resume_record_who_caused_them() {
    let p = Project::new();
    let s = p.open();
    let owner = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        Ok(())
    })
    .unwrap();
    let initiators = |s: &Store, kind: &str| -> Vec<Value> {
        s.read(|db| {
            Ok(db.prepare("SELECT json_extract(payload_json,'$.initiator') FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id")?
                .query_map([kind], |r| r.get::<_, Option<String>>(0))?.collect::<Result<Vec<_>, _>>()?)
        }).unwrap().into_iter().map(|v| json!(v)).collect()
    };
    s.write(|db| owner_pause_tx(db, "t", &owner, "desktop:one", false, 0))
        .unwrap();
    let v = s.write(|db| pause_version_tx(db, "t")).unwrap();
    s.write(|db| owner_pause_tx(db, "t", &owner, "desktop:two", true, v))
        .unwrap();
    s.write(|db| owner_pause_tx(db, "t", &owner, "owner-upgrade-pause-20261209-v1", false, 0))
        .unwrap();
    let v = s.write(|db| pause_version_tx(db, "t")).unwrap();
    s.write(|db| {
        owner_pause_as_tx(
            db,
            "t",
            &owner,
            "resolver",
            true,
            v,
            PauseInitiator::Runtime,
        )
    })
    .unwrap();
    assert_eq!(
        initiators(&s, "OWNER_TASK_PAUSED"),
        [json!("owner"), json!("service_stop")]
    );
    assert_eq!(
        initiators(&s, "OWNER_TASK_RESUMED"),
        [json!("owner"), json!("runtime")]
    );
}
