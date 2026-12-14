//! Deterministic scale regression for the production task-options read path.
//!
//! This exercises `workspace_task_options::read_hot`, which is the production
//! board/list hot projection. The fixture mirrors the observed 284-task read
//! with roughly 60 MiB of attachments. It intentionally does not benchmark
//! wall-clock time or open an owner database.

use cortex_core::workspace_task_options;
use rusqlite::Connection;
use serde_json::json;
use std::time::Instant;

const TASKS: usize = 284;
const ATTACHMENT_BYTES_PER_TASK: usize = 220_000;

#[test]
fn hot_options_read_never_materializes_cold_attachments() {
    let db = Connection::open_in_memory().expect("sqlite");
    db.execute_batch(
        "
        CREATE TABLE workspace_tasks(task_id TEXT PRIMARY KEY);
        CREATE TABLE workspace_task_options(task_id TEXT PRIMARY KEY, options_json TEXT NOT NULL);
        ",
    )
    .expect("schema");

    let attachment = "x".repeat(ATTACHMENT_BYTES_PER_TASK);
    let full =
        json!({"attachments": [attachment], "settings": {"mode": "auto", "language": "auto"}});
    let mut insert_task = db
        .prepare("INSERT INTO workspace_tasks(task_id) VALUES(?1)")
        .expect("task insert");
    let mut insert = db
        .prepare("INSERT INTO workspace_task_options(task_id,options_json) VALUES(?1,?2)")
        .expect("options insert");
    for i in 0..TASKS {
        let task = format!("task-{i:03}");
        insert_task.execute([&task]).expect("task");
        insert
            .execute((&task, full.to_string()))
            .expect("full options");
    }
    drop(insert);
    drop(insert_task);
    workspace_task_options::install(&db).expect("split options");

    let mut full_read_ns = Vec::with_capacity(TASKS);
    let mut hot_read_ns = Vec::with_capacity(TASKS);
    for i in 0..TASKS {
        let task = format!("task-{i:03}");
        let started = Instant::now();
        let full_value = workspace_task_options::read(&db, &task)
            .expect("full read")
            .expect("full options");
        full_read_ns.push(started.elapsed().as_nanos());
        assert!(full_value.get("attachments").is_some());

        let started = Instant::now();
        let value = workspace_task_options::read_hot(&db, &task)
            .expect("hot read")
            .expect("task options");
        assert_eq!(value["settings"]["mode"], "auto");
        assert!(value.get("attachments").is_none());
        assert!(value.to_string().len() < 1024);
        hot_read_ns.push(started.elapsed().as_nanos());
    }
    full_read_ns.sort_unstable();
    hot_read_ns.sort_unstable();
    let p50 = |values: &[u128]| values[values.len() / 2];
    let p95 = |values: &[u128]| values[(values.len() * 95 / 100).min(values.len() - 1)];
    println!(
        "read_fanout_scale: full p50={}ns p95={}ns; hot p50={}ns p95={}ns",
        p50(&full_read_ns),
        p95(&full_read_ns),
        p50(&hot_read_ns),
        p95(&hot_read_ns)
    );
}
