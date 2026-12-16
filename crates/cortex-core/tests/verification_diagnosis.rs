//! A scenario that fails runtime verification a second time owes a diagnosis before another
//! fix is planned. Failure shapes copy a real cortex store (cargo test-fast failures with a
//! panic message and a process id), on the production SQLite writer.
mod support;
use cortex_core::{
    lifecycle::{self, diagnosis, domain, plan},
    workspace::{self, NativeExecutionPolicy},
    Store,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::Project;

fn start() -> (Project, Store, String) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let draft = workspace::create_draft(
        &s,
        "p",
        "owner",
        &json!({
            "protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"p","actorId":"owner",
            "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Implement the change","checkout":{"kind":"main"}}
        }),
    )
    .unwrap()
    .receipt;
    let start = json!({
        "protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],
        "ownerEpoch":null,"payload":{}
    });
    let receipt = workspace::start_native_input_with_policy(
        &s,
        "p",
        "owner",
        &start,
        None,
        None,
        Some(NativeExecutionPolicy::AutomaticContinuation),
    )
    .unwrap();
    let task = receipt["task"].as_str().unwrap().to_owned();
    (p, s, task)
}

fn test_plan() -> Value {
    json!({"tasks":[{"id":"work","role":"backend-dev","objective":"Correct the implementation",
        "dependencies":[],"scope":["src"]}],"verification":[["scripts/cortex-xtask.sh","test-fast","--only","cargo"]]})
}

/// The cargo output of one failing test: only the process id, the duration and the
/// temporary path differ between two failures of the same scenario.
fn cargo_output(test: &str, pid: u32, secs: &str) -> String {
    format!(
        "test other::fine ... ok\ntest {test} ... FAILED\nfailures:\nthread '{test}' ({pid}) panicked at crates/x/src/lib.rs:{pid}:5:\nassertion `left == right` failed: worker {pid} left in /tmp/cortex-run-{pid}-deadbeef01\nfailures:\nStep 1: exit=101, {secs}s\ntest-fast: step=1 stage=cargo exit=101\n"
    )
}

/// A recorded failed verification whose scenario records come from the same extraction
/// the runtime applies to the retained command output.
fn failed(db: &Transaction<'_>, task: &str, output: &str) -> i64 {
    let argv = json!(["scripts/cortex-xtask.sh", "test-fast", "--only", "cargo"]);
    let scenarios: Vec<Value> = diagnosis::scenarios(output)
        .into_iter()
        .map(|s| json!({"argv":argv,"exit_code":1,"scenario":s}))
        .collect();
    lifecycle::event_tx(
        db,
        task,
        "VERIFICATION_FAILED",
        json!({"checks":[{"argv":argv,"complete":true,"exit_code":1,"failure":null,
            "receipt_ref":"native-command:abc"}],"failure_scenarios":scenarios}),
    )
    .unwrap()
}

fn count(s: &Store, task: &str, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
            (task, kind),
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

#[test]
fn repeated_failure_is_bound_to_coordinator_plan_without_inserting_a_worker() {
    let (_p, store, task) = start();
    store
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "plan-0",
                &support::with_goal(&test_plan()),
            )?;
            // First failure of the scenario: no diagnosis yet.
            let first = failed(
                db,
                &task,
                &cargo_output("native::restart_recovers", 3829438, "231.17"),
            );
            assert_eq!(diagnosis::record_required_tx(db, &task, 1, first)?, None);
            // The same scenario with another process id and duration: diagnosis required.
            let second = failed(
                db,
                &task,
                &cargo_output("native::restart_recovers", 1177, "313.69"),
            );
            assert!(diagnosis::record_required_tx(db, &task, 1, second)?.is_some());
            Ok(())
        })
        .unwrap();
    assert_eq!(count(&store, &task, diagnosis::REQUIRED), 1);
    store
        .write(|db| {
            let input = diagnosis::open(db, &task)?.unwrap();
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                [&task],
            )?;
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "plan-1",
                &support::with_goal(&test_plan()),
            )?;
            let revision = domain::task_tx(db, &task)?.1;
            let stored: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [&task],
                |r| r.get(0),
            )?;
            let stored: Value = serde_json::from_str(&stored).unwrap();
            let tasks = stored["tasks"].as_array().unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0]["id"], "work");
            assert_eq!(tasks[0]["dependencies"], json!([]));
            let nodes: i64 = db.query_row(
                "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                (&task, revision, diagnosis::NODE),
                |r| r.get(0),
            )?;
            assert_eq!(nodes, 0);
            let binding: String = db.query_row(
                "SELECT json_extract(payload_json,'$.repeated_verification_failure_events')
                 FROM runtime_events WHERE task_id=? AND type='PLAN_ACCEPTED' ORDER BY id DESC LIMIT 1",
                [&task],
                |r| r.get(0),
            )?;
            assert_eq!(serde_json::from_str::<Value>(&binding)?, input["events"]);
            assert!(diagnosis::open(db, &task)?.is_none());
            let third = failed(
                db,
                &task,
                &cargo_output("native::restart_recovers", 42, "9.9"),
            );
            assert_eq!(
                diagnosis::record_required_tx(db, &task, revision, third)?,
                None
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(count(&store, &task, "VERIFICATION_DIAGNOSIS_ASSIGNED"), 0);
}

#[test]
fn a_different_test_of_the_same_command_is_tracked_separately() {
    let (_p, store, task) = start();
    store
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "plan-0",
                &support::with_goal(&test_plan()),
            )?;
            let a = failed(
                db,
                &task,
                &cargo_output("native::restart_recovers", 1, "1.0"),
            );
            assert_eq!(diagnosis::record_required_tx(db, &task, 1, a)?, None);
            // Another test fails in the same command: it has no history of its own.
            let b = failed(db, &task, &cargo_output("auto::journey_reroutes", 2, "1.0"));
            assert_eq!(diagnosis::record_required_tx(db, &task, 1, b)?, None);
            // The stop fingerprint differs between the two tests as well.
            let first: Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE id=?",
                [a],
                |r| r.get::<_, String>(0),
            )?)
            .unwrap();
            let second: Value = serde_json::from_str(&db.query_row(
                "SELECT payload_json FROM runtime_events WHERE id=?",
                [b],
                |r| r.get::<_, String>(0),
            )?)
            .unwrap();
            assert_ne!(
                diagnosis::failure_items(&first),
                diagnosis::failure_items(&second)
            );
            // Only when the second test fails again does it owe its own diagnosis.
            let b2 = failed(db, &task, &cargo_output("auto::journey_reroutes", 3, "2.0"));
            assert!(diagnosis::record_required_tx(db, &task, 1, b2)?.is_some());
            let open = diagnosis::open(db, &task)?.unwrap();
            let scenarios = open["scenarios"].as_array().unwrap();
            assert_eq!(scenarios.len(), 1);
            assert!(scenarios[0]
                .as_str()
                .unwrap()
                .contains("auto::journey_reroutes"));
            Ok(())
        })
        .unwrap();
}
