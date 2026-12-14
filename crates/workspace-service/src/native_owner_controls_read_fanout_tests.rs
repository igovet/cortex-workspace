//! Unit scale regression for the production `worker_rows_sql` projection.
//! This is included only by `native_owner_controls` tests and calls the real
//! private SQL builder rather than duplicating a query in an integration test.

use super::worker_rows_sql;
use rusqlite::{Connection, params};

const ATTEMPTS: usize = 247;
const UPDATES: usize = 100_000;

#[test]
fn worker_projection_filters_progress_updates_before_fanout() {
    let db = Connection::open_in_memory().expect("sqlite");
    db.execute_batch(
        "
        CREATE TABLE runtime_events(
            id INTEGER PRIMARY KEY AUTOINCREMENT, task_id TEXT NOT NULL,
            type TEXT NOT NULL, actor TEXT NOT NULL, payload_json TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE TABLE runtime_nodes(
            task_id TEXT NOT NULL, revision INTEGER NOT NULL, node_id TEXT NOT NULL,
            role TEXT NOT NULL, objective TEXT NOT NULL, dependencies_json TEXT NOT NULL,
            scope_json TEXT NOT NULL, stage TEXT NOT NULL, status TEXT NOT NULL,
            assignment_ref TEXT UNIQUE, result_json TEXT
        );
        CREATE TABLE delegation_provisioning(
            idempotency_key TEXT PRIMARY KEY, task_id TEXT NOT NULL, attempt_id TEXT,
            role_id TEXT NOT NULL, status TEXT NOT NULL, instruction_delivery TEXT,
            created_at TEXT NOT NULL, updated_at TEXT NOT NULL
        );
        CREATE INDEX runtime_events_task ON runtime_events(task_id,id);
        CREATE INDEX runtime_events_worker_outcome ON runtime_events(
            task_id,json_extract(payload_json,'$.attempt_id'),
            json_extract(payload_json,'$.assignment_ref'),type
        ) WHERE type IN ('WORKER_FAILED','WORKER_COMPLETED') AND actor='runtime';
        ",
    )
    .expect("schema");

    let mut node = db
        .prepare("INSERT INTO runtime_nodes VALUES(?1,1,?2,'worker-general','objective','[]','[]','execution','completed',?3,'{}')")
        .expect("node insert");
    let mut provisioning = db
        .prepare("INSERT INTO delegation_provisioning VALUES(?1,'runtime-task',?2,'worker-general','completed','delivered','2026-01-01','2026-01-01')")
        .expect("provisioning insert");
    for i in 0..ATTEMPTS {
        let assignment = format!("assignment-{i:03}");
        let attempt = format!("attempt-{i:03}");
        let node_id = format!("node-{i:03}");
        node.execute(params!["runtime-task", &node_id, &assignment])
            .expect("node");
        provisioning
            .execute(params![&assignment, &attempt])
            .expect("provisioning");
    }
    drop(node);
    drop(provisioning);

    let mut event = db
        .prepare("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES('runtime-task',?1,'runtime',?2,'2026-01-01')")
        .expect("event insert");
    for i in 0..UPDATES {
        event
            .execute(params!["WORKER_PROGRESS", format!(r#"{{"sequence":{i}}}"#)])
            .expect("progress");
    }
    drop(event);

    let sql = worker_rows_sql();
    let count: i64 = db
        .prepare(&format!("SELECT count(*) FROM ({sql})"))
        .expect("worker projection")
        .query_row(
            ("runtime-task", Option::<&str>::None, Option::<&str>::None),
            |row| row.get::<_, i64>(0),
        )
        .expect("worker rows");
    assert_eq!(count as usize, ATTEMPTS);
}
