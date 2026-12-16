use crate::{error::refuse, CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeSet;
pub const APPLICATION_ID: i64 = 1129467218;
pub const FORMAT: i64 = 12;
/// Format 14: one durable database with the history rows in a durable,
/// append-only `history.index` file (see `history_files`).
pub const DURABLE: i64 = 14;
pub const SQL: &str = include_str!("schema.sql");
// A native task may have a verified linked checkout as its project_root.
// This is store membership, not Workspace registration or actor authority.
const CHECKOUT_ROOTS: &str = "CREATE TABLE IF NOT EXISTS workspace_checkout_roots (
 checkout_root TEXT PRIMARY KEY NOT NULL,
 logical_root TEXT NOT NULL CHECK(checkout_root <> logical_root)
);";
/// Read-path indexes of format 12, created by `install` after every column they cover exists (a
/// format-11 `host_transcript` gains `message_id` only there). They are additive: each initializing
/// open creates a missing one inside its install transaction, so an existing store gains it on its next
/// open without a format change, and an older build reading a store that has it sees one more index.
/// - `host_transcript_by_message`: one worker's narration (`{attempt}:` message identities) of a session.
pub const READ_INDEXES: &str = "CREATE INDEX IF NOT EXISTS host_transcript_by_message ON host_transcript(session_id, kind, message_id);
CREATE INDEX IF NOT EXISTS trusted_channels_by_worker_attempt ON trusted_channels(task_id,attempt_id,assignment_id,role,channel_id);
CREATE INDEX IF NOT EXISTS runtime_events_configured_channel ON runtime_events(task_id,json_extract(payload_json,'$.channel_id'),id) WHERE type='NATIVE_SESSION_CONFIGURED' AND json_valid(payload_json);
CREATE INDEX IF NOT EXISTS runtime_events_code_mode ON runtime_events(task_id,json_extract(payload_json,'$.channel_id'),created_at)
 WHERE type IN ('NATIVE_COMMAND_STARTED','REPORT_PAGE_READ','NATIVE_PROJECT_WRITTEN') AND json_valid(payload_json);
CREATE INDEX IF NOT EXISTS runtime_events_worker_outcome ON runtime_events(task_id,json_extract(payload_json,'$.attempt_id'),json_extract(payload_json,'$.assignment_ref'),type)
 WHERE type IN ('WORKER_FAILED','WORKER_COMPLETED') AND actor='runtime' AND json_valid(payload_json);";
// Optional format-12 data for native output persisted by newer services.
pub const LARGE_OUTPUT_BLOCKS: &str = "CREATE TABLE IF NOT EXISTS large_output_blocks (
 output_id TEXT NOT NULL REFERENCES large_outputs(id) ON DELETE CASCADE,
 block_index INTEGER NOT NULL CHECK(block_index >= -1),
 digest BLOB NOT NULL CHECK(length(digest) = CASE WHEN block_index = -1 THEN 64 ELSE 32 END),
 PRIMARY KEY(output_id, block_index)
) WITHOUT ROWID;";
pub fn tables(db: &Connection) -> CoreResult<BTreeSet<String>> {
    Ok(db
        // Format 14's file-backed history views stand in for those tables.
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table'
             OR (type='view' AND name IN ('host_transcript','host_updates'))",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}
/// Stores whose table groups and columns this process already validated, by file identity and
/// SQLite schema cookie (which every schema change increments). A reopen of an unchanged schema
/// skips the per-table column checks; any change of the cookie or of the file runs them again.
static SHAPE_VALIDATED: std::sync::Mutex<BTreeSet<(String, u64, u64, i64)>> =
    std::sync::Mutex::new(BTreeSet::new());

pub fn validate_groups(db: &Connection) -> CoreResult<()> {
    use std::os::unix::fs::MetadataExt;
    let fingerprint = db.path().filter(|p| !p.is_empty()).and_then(|path| {
        let meta = std::fs::metadata(path).ok()?;
        let cookie = db
            .pragma_query_value(None, "schema_version", |r| r.get::<_, i64>(0))
            .ok()?;
        Some((path.to_owned(), meta.dev(), meta.ino(), cookie))
    });
    if let Some(known) = &fingerprint {
        if SHAPE_VALIDATED.lock().is_ok_and(|set| set.contains(known)) {
            return Ok(());
        }
    }
    validate_shape(db, false)?;
    if let (Some(known), Ok(mut set)) = (fingerprint, SHAPE_VALIDATED.lock()) {
        if set.len() >= 256 {
            set.clear();
        }
        set.insert(known);
    }
    Ok(())
}

/// Unlike inspection, an upgrade has just installed every known group.
pub(super) fn validate_installed(db: &Connection) -> CoreResult<()> {
    validate_shape(db, true)
}

fn validate_shape(db: &Connection, installed: bool) -> CoreResult<()> {
    let names = tables(db)?;
    let groups: Vec<Vec<String>> = serde_json::from_str(include_str!("groups.json"))?;
    for group in groups {
        let n = group.iter().filter(|s| names.contains(*s)).count();
        if (installed || n != 0) && n != group.len() {
            return refuse("partial_storage_schema");
        }
    }
    if !names.contains("tasks") {
        return refuse("unsupported_storage");
    }
    let columns: std::collections::BTreeMap<String, Vec<String>> =
        serde_json::from_str(include_str!("columns.json"))?;
    for (table, expected) in columns {
        if !names.contains(&table) {
            if installed {
                return refuse("partial_storage_schema");
            }
            continue;
        }
        let actual = db
            .prepare(&format!("PRAGMA table_info({table})"))?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        if expected.iter().any(|c| !actual.contains(c)) {
            return refuse("incomplete_storage_schema");
        }
    }
    Ok(())
}
pub fn validate_header(db: &Connection, initialize: bool) -> CoreResult<i64> {
    let app: i64 = db.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if initialize && app == 0 && version == 0 && tables(db)?.is_empty() {
        return Ok(0);
    }
    if app != APPLICATION_ID {
        return refuse("unsupported_storage");
    }
    if version == 10 {
        return Err(CoreError::UnsupportedStorageFormat10);
    }
    match version {
        super::file_state::VERSION => validate_selector(db)?,
        // A damaged version field must never cause the legacy installer to
        // create empty domain tables beside a committed file generation.
        11 | FORMAT if !db.table_exists(Some("main"), "file_state_marker")? => (),
        DURABLE
            if !db.table_exists(Some("main"), "file_state_marker")?
                && db.table_exists(Some("main"), "history_roots")? => {}
        _ => return refuse("unsupported_storage"),
    }
    Ok(version)
}

/// Format 13 has exactly one authority for domain rows. Reject a mixed
/// catalogue before any reader can mistake leftover tables for live data.
fn validate_selector(db: &Connection) -> CoreResult<()> {
    let mut objects = db.prepare(
        "SELECT name,type FROM pragma_table_list WHERE schema='main' AND name NOT GLOB 'sqlite_*'",
    )?;
    let mut rows = objects.query([])?;
    let mut marker = false;
    let mut history = false;
    while let Some(row) = rows.next()? {
        let name: String = row.get(0)?;
        let expected: &[&str] = match name.as_str() {
            "file_state_marker" => {
                marker = true;
                &["singleton", "generation"]
            }
            "format_history" => {
                history = true;
                &[
                    "sequence",
                    "action",
                    "from_version",
                    "to_version",
                    "backup_path",
                    "backup_digest",
                    "at",
                ]
            }
            "store_location" => &["singleton", "binding_json"],
            _ => return refuse("unsupported_storage"),
        };
        if row.get::<_, String>(1)? != "table" {
            return refuse("unsupported_storage");
        }
        let columns = db
            .prepare("SELECT name FROM pragma_table_xinfo(?,'main')")?
            .query_map([&name], |r| r.get::<_, String>(0))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        if columns.len() != expected.len() || expected.iter().any(|c| !columns.contains(*c)) {
            return refuse("unsupported_storage");
        }
    }
    if !marker || !history || db.prepare(
        "SELECT 1 FROM main.sqlite_schema WHERE type IN ('trigger','index') AND name NOT GLOB 'sqlite_*'",
    )?.exists([])? {
        return refuse("unsupported_storage");
    }
    let valid: bool = db.query_row(
        "SELECT count(*)=1 AND count(*) FILTER (
             WHERE typeof(singleton)='integer' AND singleton=1
               AND typeof(generation)='text' AND length(generation)=32
               AND instr(generation,char(0))=0 AND generation NOT GLOB '*[^0-9a-f]*'
         )=1 FROM main.file_state_marker",
        [],
        |r| r.get(0),
    )?;
    if !valid {
        return refuse("unsupported_storage");
    }
    Ok(())
}
/// An already initialized store is empty only if it has the expected shape and
/// none of its tables contain records (including settings, history or upgrades).
pub(super) fn is_empty_store(db: &Connection) -> CoreResult<bool> {
    // The common populated case does not need to enumerate SQLite's schema.
    if !tables(db)?.contains("tasks")
        || db
            .query_row("SELECT 1 FROM tasks LIMIT 1", [], |_| Ok(()))
            .optional()?
            .is_some()
    {
        return Ok(false);
    }
    let mut statement = db.prepare(
        "SELECT name,type FROM pragma_table_list
         WHERE schema='main' AND name NOT GLOB 'sqlite_*' AND name NOT IN ('tasks','history_jsonl_progress')",
    )?;
    for table in statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (name, kind) = table?;
        // Format 14's file-backed history: empty exactly when every root is 0.
        if kind == "view" && matches!(name.as_str(), "host_transcript" | "host_updates") {
            continue;
        }
        if name == "history_roots" {
            if db
                .query_row("SELECT 1 FROM history_roots WHERE root<>0 LIMIT 1", [], |_| Ok(()))
                .optional()?
                .is_some()
            {
                return Ok(false);
            }
            continue;
        }
        // Do not execute views or virtual tables just to classify an empty store.
        if kind != "table" {
            return Ok(false);
        }
        let identifier = name.replace('"', "\"\"");
        if db
            .query_row(
                &format!("SELECT 1 FROM main.\"{identifier}\" LIMIT 1"),
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some()
        {
            return Ok(false);
        }
    }
    validate_groups(db)?;
    Ok(true)
}
pub fn validate_project(db: &Connection, root: &str) -> CoreResult<()> {
    validate_project_has_tasks(db, root).map(|_| ())
}

/// Validate path binding and tell the opener if the project already has tasks.
pub(super) fn validate_project_has_tasks(db: &Connection, root: &str) -> CoreResult<bool> {
    let tables = tables(db)?;
    if !tables.contains("tasks") {
        return Ok(false);
    }
    let bounds: (Option<String>, Option<String>) = db.query_row(
        "SELECT min(project_root),max(project_root) FROM tasks",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if bounds.0.iter().chain(bounds.1.iter()).any(|s| s != root) {
        if !tables.contains("workspace_checkout_roots") {
            return refuse("project_storage_mismatch");
        }
        // Validate every distinct non-main root, not only the min/max. Retained
        // roots need not still exist: opening another checkout must not move or
        // erase work from a checkout that is temporarily unavailable.
        let foreign: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM (SELECT DISTINCT project_root FROM tasks) t
             LEFT JOIN workspace_checkout_roots c ON c.checkout_root=t.project_root
             WHERE t.project_root<>?1 AND c.logical_root IS NOT ?1)",
            [root],
            |r| r.get(0),
        )?;
        if foreign {
            return refuse("project_storage_mismatch");
        }
    }
    Ok(bounds.0.is_some())
}
fn add(db: &Connection, table: &str, column: &str, decl: &str) -> CoreResult<bool> {
    let exists = db
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|s| s == column);
    if !exists {
        db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl};"))?;
    }
    Ok(!exists)
}
/// Called only under BEGIN IMMEDIATE / exclusive migration. No nested commits.
pub fn install(db: &Connection) -> CoreResult<()> {
    let old_triggers=db.prepare("SELECT name FROM sqlite_master WHERE type='trigger' AND name LIKE 'workspace_outbox_%'")?
        .query_map([],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
    for name in old_triggers {
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return refuse("unsupported_storage");
        }
        db.execute_batch(&format!("DROP TRIGGER {name};"))?;
    }
    // In format 14 the history rows are file-backed views; SQLite cannot
    // index a view, and the file index provides those access paths.
    let durable = db.table_exists(Some("main"), "history_roots")?;
    let history_free = |sql: &str| -> String {
        sql.lines()
            .filter(|line| {
                !(line.trim_start().starts_with("CREATE INDEX")
                    && (line.contains(" ON host_transcript(") || line.contains(" ON host_updates(")))
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    if durable {
        db.execute_batch(&history_free(SQL))?;
    } else {
        db.execute_batch(SQL)?;
    }
    super::open_commands::install(db)?;
    db.execute_batch(CHECKOUT_ROOTS)?;
    db.execute_batch(crate::workspace::worktrees::SCHEMA)?;
    db.execute_batch(crate::workspace::worktrees::assignments::SCHEMA)?;
    db.execute_batch(crate::workspace::worktrees::assignments::review::SCHEMA)?;
    db.execute_batch(super::owner_file_leases::SCHEMA)?;
    db.execute_batch(super::routing_history::SCHEMA)?;
    // Additive hot/cold options split.  The module is deliberately installed
    // here, under the same immediate transaction as the rest of the schema, so
    // backfill and metadata replacement are atomic.
    db.execute_batch(crate::workspace_task_options::SCHEMA)?;
    crate::workspace_task_options::install(db)?;
    for (t, c, d) in [
        (
            "work_requirement_revisions",
            "requirement_type",
            "TEXT NOT NULL DEFAULT 'legacy_unclassified'",
        ),
        (
            "work_assignments",
            "requirement_state",
            "TEXT NOT NULL DEFAULT 'legacy_unclassified'",
        ),
        (
            "work_graph_operations",
            "request_json",
            "TEXT NOT NULL DEFAULT '{}'",
        ),
        ("task_events", "delivered_at", "TEXT"),
        ("task_orchestration", "wait_reason", "TEXT"),
        ("task_orchestration", "wait_detail_json", "TEXT"),
        (
            "task_orchestration",
            "no_progress_count",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "task_orchestration",
            "requirement_revision",
            "INTEGER NOT NULL DEFAULT 0",
        ),
        ("task_orchestration", "stopped_at", "TEXT"),
        ("task_orchestration", "language", "TEXT"),
        ("source_events", "meta_json", "TEXT"),
        ("attempt_revisions", "manifest_json", "TEXT"),
        // Python format 11 did not record a message identity. Preserve NULL
        // for those rows rather than grouping distinct chunks under a made-up ID.
        ("host_transcript", "message_id", "TEXT"),
    ] {
        add(db, t, c, d)?;
    }
    if add(db, "source_events", "ledger_state", "TEXT")? {
        db.execute(
            "UPDATE source_events SET ledger_state='legacy_recorded' WHERE ledger_state IS NULL",
            [],
        )?;
    }
    db.execute("UPDATE attempt_revisions SET manifest_json=NULL WHERE manifest_json IS NOT NULL AND
        (phase LIKE 'worker_publish:%' OR (phase LIKE 'worker_start:%' AND attempt_id IN
        (SELECT attempt_id FROM attempt_process_registry WHERE terminated_at IS NOT NULL AND termination_reason IS NOT 'timeout_alive')))",[])?;
    legacy_requirements(db)?;
    if durable {
        db.execute_batch(&history_free(READ_INDEXES))?;
    } else {
        db.execute_batch(READ_INDEXES)?;
    }
    // Rebuildable read-side projections. They are never authority and are
    // intentionally absent from immutable/read-only opens.
    db.execute_batch(crate::read_model::SQL)?;
    crate::read_model::backfill_once(db)?;
    db.execute_batch(LARGE_OUTPUT_BLOCKS)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS history_jsonl_progress(
        kind TEXT PRIMARY KEY, session_id TEXT NOT NULL, seq INTEGER NOT NULL,
        complete INTEGER NOT NULL) WITHOUT ROWID;",
    )?;
    // Setting a pragma rewrites the database header even to the same value, which turns every
    // initializing open of an installed store into a synced write transaction: write only a change.
    let current = |name: &str| db.pragma_query_value(None, name, |r| r.get::<_, i64>(0));
    if current("application_id")? != APPLICATION_ID {
        db.pragma_update(None, "application_id", APPLICATION_ID)?;
    }
    let format = if durable { DURABLE } else { FORMAT };
    if current("user_version")? != format {
        db.pragma_update(None, "user_version", format)?;
    }
    Ok(())
}
fn legacy_requirements(db: &Connection) -> CoreResult<()> {
    let key = "__migration__:legacy-requirement-state:v1";
    let tasks=db.prepare("SELECT id FROM tasks WHERE id NOT IN (SELECT task_id FROM work_graph_operations WHERE idempotency_key=?)")?
        .query_map([key],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
    for task in tasks {
        let events=db.prepare("SELECT assignment_ref,payload_json,created_at FROM task_events WHERE task_id=? AND event_type='delegation_requested' AND superseded=0 AND assignment_ref IS NOT NULL")?
            .query_map([&task],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?.collect::<Result<Vec<_>,_>>()?;
        for (assignment, payload, at) in events {
            let value: serde_json::Value = serde_json::from_str(&payload).unwrap_or_default();
            if value["structured_requirement_state"] == "structured" {
                continue;
            }
            let old:Option<String>=db.query_row("SELECT requirement_state FROM work_assignments WHERE task_id=? AND assignment_id=?",(&task,&assignment),|r|r.get(0)).optional()?;
            if old.is_some() {
                db.execute("UPDATE work_assignments SET requirement_state='legacy_unclassified' WHERE task_id=? AND assignment_id=? AND requirement_state='structured'",(&task,&assignment))?;
            } else {
                db.execute("INSERT INTO work_assignments(assignment_id,task_id,node_key,requirement_bindings_json,candidate_ref,status,requirement_state,idempotency_key,created_at) VALUES (?,?,?,'{}',NULL,'planned','legacy_unclassified',?,?)",
                    (&assignment,&task,format!("legacy:{assignment}"),format!("legacy-assignment:{assignment}"),&at))?;
            }
        }
        db.execute("INSERT INTO work_graph_operations(task_id,idempotency_key,operation,request_json,response_json,created_at) VALUES (?,?,'legacy_requirement_state_migration','{}','{}',?)",(&task,key,crate::now()))?;
    }
    Ok(())
}
