#![cfg(target_os = "linux")]

mod support;

use cortex_core::{
    store::{executor::StoreExecutor, journal},
    CoreError, CoreResult, OpenMode, ProjectKey, Store, StoreChannel,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::process::Command;
use support::Project;

const REOPEN_ROOT: &str = "CORTEX_FILE_HISTORY_VIEWS_REOPEN_ROOT";
const CALL: &str = "attempt:read";
const MESSAGE: &str = "Visible owner message";

fn tool() -> serde_json::Value {
    json!({"sessionUpdate":"tool_call_update", "toolCallId":CALL,
           "status":"completed", "rawOutput":"Visible worker result"})
}

fn no_history_tables(db: &Connection) -> CoreResult<()> {
    for schema in ["main", "temp"] {
        let objects = db
            .prepare(&format!(
                "SELECT name FROM {schema}.sqlite_schema
             WHERE type IN ('table','index') AND
              (tbl_name IN ('host_transcript','host_updates')
               OR name LIKE '%host_transcript%' OR name LIKE '%host_updates%')"
            ))?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            objects.is_empty(),
            "{schema} still stores history: {objects:?}"
        );
    }
    Ok(())
}

fn visible(db: &Connection) -> CoreResult<()> {
    let views: i64 = db.query_row(
        "SELECT count(*) FROM main.sqlite_schema
         WHERE type='view' AND name IN ('host_transcript','host_updates')",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(views, 2);
    let text: String = db.query_row(
        "SELECT text FROM host_transcript WHERE session_id='s' AND seq=1",
        [],
        |r| r.get(0),
    )?;
    assert!(journal::is_reference("text", &text));
    assert_eq!(journal::resolve(db, "s", 1, "text", text)?, MESSAGE);
    let mut query = db.prepare(&journal::call_updates_sql(db, false)?)?;
    let mut rows = query.query(("s", 10, CALL))?;
    let row = rows.next()?.expect("missing worker tool update");
    assert_eq!(row.get::<_, i64>(0)?, 2);
    let update: String = row.get(1)?;
    assert!(journal::is_reference("update", &update));
    assert_eq!(
        journal::resolve(db, "s", 2, "update", update)?,
        tool().to_string()
    );
    assert!(rows.next()?.is_none());
    no_history_tables(db)
}

#[test]
fn history_views_survive_executor_rollback_and_cold_reopen() -> CoreResult<()> {
    if let Some(root) = std::env::var_os(REOPEN_ROOT) {
        // A fresh process cannot reuse the writer's file index or journal cache.
        let key = ProjectKey::new(root, StoreChannel::Dev)?;
        {
            let selector = Connection::open_with_flags(
                key.database(),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            assert_eq!(
                selector.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
                14
            );
            no_history_tables(&selector)?;
        }
        Store::open(key, OpenMode::LiveReadOnly)?.read(visible)?;
        println!("cold history verified");
        return Ok(());
    }
    let project = Project::new();
    let executor = StoreExecutor::open_workspace(project.key())?;
    let root = project.0.clone();
    executor
        .write(move |db| {
            db.execute(
                "INSERT INTO tasks VALUES ('runtime',?,'now')",
                [root.to_str()],
            )?;
            db.execute(
                "INSERT INTO acp_host_sessions VALUES ('s',?,'runtime','{}','{}','[]','now',NULL)",
                [root.to_str()],
            )?;
            let text = journal::store_body(db, "s", 1, "text", MESSAGE)?;
            db.execute(
                "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                    VALUES ('s',1,'user_message',?,'now')",
                [text],
            )?;
            let update =
                journal::DisplayUpdate::new(&tool()).store_worker(db, "s", 2, "attempt")?;
            db.execute("INSERT INTO host_updates VALUES ('s',2,?,'now')", [update])?;
            no_history_tables(db)
        })?
        .blocking_recv()
        .unwrap()?;
    executor.read(visible)?.blocking_recv().unwrap()?;

    let rolled_back = executor
        .write::<()>(|db| {
            db.execute_batch(
                "UPDATE host_transcript SET text='discard' WHERE session_id='s' AND seq=1;
             DELETE FROM host_updates WHERE session_id='s' AND seq=2;",
            )?;
            assert!(db
                .prepare("SELECT 1 FROM host_transcript WHERE text='discard'")?
                .exists([])?);
            assert!(!db.prepare("SELECT 1 FROM host_updates")?.exists([])?);
            Err(CoreError::Refused("rollback_history_test"))
        })?
        .blocking_recv()
        .unwrap();
    assert_eq!(rolled_back.unwrap_err().code(), "rollback_history_test");
    executor.write(|db| visible(db))?.blocking_recv().unwrap()?;
    for _ in 0..4 {
        executor.read(visible)?.blocking_recv().unwrap()?;
    }
    drop(executor);

    let result = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "history_views_survive_executor_rollback_and_cold_reopen",
            "--nocapture",
        ])
        .env(REOPEN_ROOT, &project.0)
        .output()?;
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && output.contains("cold history verified"),
        "{output}{}",
        String::from_utf8_lossy(&result.stderr)
    );
    Ok(())
}
