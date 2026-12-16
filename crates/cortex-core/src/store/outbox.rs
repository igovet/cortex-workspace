//! SQLite UDF adapter. This is the ONLY raw/reentrant SQLite code in Core.
//! The callback never constructs/borrows a rusqlite Connection. Each nested statement
//! is prepared/bound/stepped/finalized via SQLite's documented same-connection UDF API.
//! No commit, rollback, hooked-table write, global pointer or escaped SQLite buffer.
//! SQLite owns callback lifetime; Store serializes its connection on a blocking executor.
use crate::{error::refuse, CoreResult};
use rusqlite::{ffi, functions::FunctionFlags, Connection};
use std::{
    ffi::CString,
    ptr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

pub(super) const RETENTION: i64 = 10_000;

pub(super) fn retention_floor(sequence: i64) -> i64 {
    (sequence - RETENTION).max(0)
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().count() <= 128
}

pub(super) fn validate_explicit(kind: &str, version: i64) -> CoreResult<()> {
    if !["task", "execution", "decision", "result", "unknown"].contains(&kind) || version <= 0 {
        return refuse("invalid_outbox_metadata");
    }
    Ok(())
}

pub(super) fn metadata(
    project: &str,
    entity: &str,
    kind: &str,
    version: i64,
    history: Option<(&str, &str)>,
) -> CoreResult<(String, String, String)> {
    let payload = serde_json::json!({"projectId":project,"entityId":entity,"kind":kind,"entityVersion":version.to_string(),
        "type":"invalidated","schemaVersion":"1.0","mappingVersion":"1"});
    let digest = crate::digest(&serde_json::to_vec(&payload)?);
    let (event, at) = if let Some((seed, at)) = history {
        let id = crate::digest(&serde_json::to_vec(&(seed, entity, kind))?);
        (format!("wev_{}", &id[..32]), at.to_owned())
    } else {
        (
            format!("wev_{}", uuid::Uuid::new_v4().simple()),
            crate::now(),
        )
    };
    Ok((event, at, digest))
}

const WRITERS: &[(&str, &str, &str)] = &[
    ("tasks", "runtime", "id"),
    ("runtime_tasks", "runtime", "task_id"),
    ("runtime_nodes", "runtime", "task_id"),
    ("runtime_events", "runtime", "task_id"),
    ("task_events", "runtime", "task_id"),
    ("task_orchestration", "runtime", "task_id"),
    ("task_owners", "runtime", "task_id"),
    ("pending_questions", "runtime", "task_id"),
    ("pending_question_late_answers", "runtime", "task_id"),
    ("task_language", "runtime", "task_id"),
    ("task_stopped", "runtime", "task_id"),
    // A settled (or unconfirmed) process changes what the task projection can say
    // about it; nothing else is written when a session's shutdown is observed.
    ("capacity_reservations", "runtime", "task_id"),
    ("delegation_provisioning", "runtime", "task_id"),
    ("trusted_channels", "runtime", "task_id"),
    ("acp_host_sessions", "session", "session_id"),
    ("acp_session_access_defaults", "session", "session_id"),
    ("host_transcript", "history", "session_id"),
    ("host_updates", "history", "session_id"),
];
pub fn install(db: &mut Connection) -> CoreResult<()> {
    let tables = super::schema::tables(db)?;
    let required = [
        "workspace_projects",
        "workspace_tasks",
        "workspace_executions",
        "workspace_requests",
        "workspace_starts",
        "workspace_outbox",
        "workspace_outbox_state",
    ];
    if !required.iter().all(|s| tables.contains(*s)) {
        return Ok(());
    }
    // Coalescing: one invalidation per (scope, identity) per transaction. `epoch` advances at every
    // commit and rollback of this connection; a temp row stamped with the current epoch means this
    // transaction already bumped the versions and appended the metadata for that identity. The row
    // is written in the same transaction, so a statement or savepoint rollback also forgets it.
    let epoch = Arc::new(AtomicU64::new(1));
    let (on_commit, on_rollback) = (epoch.clone(), epoch.clone());
    db.commit_hook(Some(move || {
        // Durable history bytes must reach disk before their roots commit.
        if super::history_files::sync_all().is_err() {
            return true;
        }
        on_commit.fetch_add(1, Ordering::AcqRel);
        false
    }))?;
    db.rollback_hook(Some(move || {
        on_rollback.fetch_add(1, Ordering::AcqRel);
    }))?;
    let current = epoch.clone();
    db.create_scalar_function(
        "cortex_workspace_epoch",
        0,
        FunctionFlags::SQLITE_UTF8,
        move |_| Ok(current.load(Ordering::Acquire) as i64),
    )?;
    db.execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS workspace_outbox_seen(scope TEXT NOT NULL, identity TEXT NOT NULL,
         epoch INTEGER NOT NULL, PRIMARY KEY(scope,identity)) WITHOUT ROWID;",
    )?;
    // SAFETY: handle stays valid until Connection destroys its registered UDF. The
    // closure is never called independently of SQLite, and owns no Connection ref.
    let handle = unsafe { db.handle() } as usize;
    let stamp = epoch.clone();
    db.create_scalar_function(
        "cortex_workspace_invalidate",
        2,
        FunctionFlags::SQLITE_UTF8,
        move |ctx| {
            if super::file_state::replaying() {
                return Ok(0);
            }
            let scope = ctx.get::<String>(0)?;
            let identity = ctx.get::<String>(1)?;
            // SAFETY: invoked synchronously by this exact live SQLite connection.
            unsafe {
                invalidate(
                    handle as *mut ffi::sqlite3,
                    &scope,
                    &identity,
                    stamp.load(Ordering::Acquire),
                    None,
                )
            }
            .map_err(|_| {
                rusqlite::Error::UserFunctionError(Box::new(std::io::Error::other(
                    "outbox_append_failed",
                )))
            })?;
            Ok(0)
        },
    )?;
    let existing=db.prepare("SELECT name FROM main.sqlite_master WHERE type='trigger' AND name LIKE 'workspace_outbox_%'")?
        .query_map([],|r|r.get::<_,String>(0))?.collect::<Result<std::collections::BTreeSet<_>,_>>()?;
    for (table, scope, column) in WRITERS {
        let history_view = *scope == "history" && tables.contains("history_roots");
        if !history_view && !tables.contains(*table) {
            continue;
        }
        // The view's mutation and this notification run in the same statement.
        // Failure of either rolls both back, including the coalescing mark.
        let timing = if history_view { "INSTEAD OF" } else { "AFTER" };
        let binding = if *scope == "runtime" {
            "runtime_task_id"
        } else {
            "acp_session_id"
        };
        for action in ["INSERT", "UPDATE", "DELETE"] {
            let name = format!("workspace_outbox_{table}_{}", action.to_ascii_lowercase());
            if existing.contains(&name) {
                continue;
            }
            let row = if action == "DELETE" { "OLD" } else { "NEW" };
            let scope = match (*table, action) {
                // The first visible answer to a steering message records this
                // exact row identity alongside the native transcript insert.
                // An automatic channel permission records its audit receipt without
                // opening an owner decision. Editing and command permissions can affect
                // checkout facts. Open legacy cards can use the execution version.
                ("runtime_events", "INSERT") => "CASE
                    WHEN NEW.type='NATIVE_STEERING_REPLY_CHUNK' THEN 'runtime_history'
                    WHEN NEW.type='NATIVE_PERMISSION_AUTO_ALLOWED' AND json_valid(NEW.payload_json) THEN
                        CASE WHEN json_extract(NEW.payload_json,'$.rule')='channel_mcp'
                            AND json_extract(NEW.payload_json,'$.kind')='other'
                            AND NOT EXISTS (SELECT 1 FROM pending_questions
                                WHERE task_id=NEW.task_id AND status='open')
                        THEN 'runtime_history' ELSE 'runtime' END
                    ELSE 'runtime' END",
                ("host_transcript" | "host_updates", "UPDATE" | "DELETE") => "'history_reset'",
                _ if *scope == "history" => "'history'",
                _ if *scope == "session" => "'session'",
                _ => "'runtime'",
            };
            let old = if action == "UPDATE" {
                format!("SELECT cortex_workspace_invalidate({scope},OLD.{column}) WHERE NOT EXISTS (SELECT 1 FROM temp.workspace_outbox_seen WHERE scope=({scope}) AND identity=OLD.{column} AND epoch=cortex_workspace_epoch()) AND OLD.{column} IS NOT NEW.{column}
                    AND EXISTS (SELECT 1 FROM workspace_executions WHERE {binding}=OLD.{column});")
            } else {
                String::new()
            };
            // A view's TEMP notification can run before its main mutation.
            // Enlist TEMP in the statement journal before the reentrant UDF
            // writes a coalescing mark. Otherwise a rejected row can leave
            // that mark behind and suppress the next valid notification.
            let expire = if history_view {
                format!("DELETE FROM workspace_outbox_seen WHERE scope={scope} AND identity={row}.{column}
                         AND epoch<>cortex_workspace_epoch();")
            } else {
                String::new()
            };
            db.execute_batch(&format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS {name} {timing} {action} ON main.{table} BEGIN
                {expire}
                SELECT cortex_workspace_invalidate({scope},{row}.{column}) WHERE NOT EXISTS (SELECT 1 FROM temp.workspace_outbox_seen WHERE scope=({scope}) AND identity={row}.{column} AND epoch=cortex_workspace_epoch()) AND EXISTS
                (SELECT 1 FROM workspace_executions WHERE {binding}={row}.{column}); {old} END;"
            ))?;
        }
    }
    Ok(())
}

/// Marks `identity` as already invalidated for the current transaction, so maintenance that removes
/// rows nobody can observe (closed-task activity compaction) publishes nothing. A connection without
/// the Workspace hooks has no mark table and nothing to suppress.
pub(crate) fn suppress_for_transaction(
    db: &Connection,
    scope: &str,
    identity: &str,
) -> CoreResult<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master WHERE type='table' AND name='workspace_outbox_seen')",
        [],
        |r| r.get(0),
    )?;
    if installed {
        db.execute(
            "INSERT OR REPLACE INTO temp.workspace_outbox_seen(scope,identity,epoch) VALUES (?,?,cortex_workspace_epoch())",
            (scope, identity),
        )?;
    }
    Ok(())
}
/// Raw statement owns exactly one sqlite3_stmt; column buffers are copied before step/finalize.
struct Statement(*mut ffi::sqlite3_stmt);
impl Drop for Statement {
    fn drop(&mut self) {
        unsafe {
            ffi::sqlite3_finalize(self.0);
        }
    }
}
impl Statement {
    unsafe fn new(db: *mut ffi::sqlite3, sql: &str, args: &[&str]) -> Result<Self, ()> {
        let sql = CString::new(sql).map_err(|_| ())?;
        let mut stmt = ptr::null_mut();
        let code = ffi::sqlite3_prepare_v2(db, sql.as_ptr(), -1, &mut stmt, ptr::null_mut());
        let value = Self(stmt);
        if code != ffi::SQLITE_OK {
            return Err(());
        }
        for (i, arg) in args.iter().enumerate() {
            let len = i32::try_from(arg.len()).map_err(|_| ())?;
            if ffi::sqlite3_bind_text(
                value.0,
                i as i32 + 1,
                arg.as_ptr().cast(),
                len,
                ffi::SQLITE_TRANSIENT(),
            ) != ffi::SQLITE_OK
            {
                return Err(());
            }
        }
        Ok(value)
    }
    unsafe fn text(&self, index: i32) -> Result<String, ()> {
        let value = ffi::sqlite3_column_text(self.0, index);
        if value.is_null() {
            return Err(());
        }
        // SQLite text is copied while this statement is still on its current row.
        let count = ffi::sqlite3_column_bytes(self.0, index) as usize;
        std::str::from_utf8(std::slice::from_raw_parts(value, count))
            .map(str::to_owned)
            .map_err(|_| ())
    }
}
unsafe fn exec(db: *mut ffi::sqlite3, sql: &str, args: &[&str]) -> Result<(), ()> {
    let s = Statement::new(db, sql, args)?;
    if ffi::sqlite3_step(s.0) != ffi::SQLITE_DONE {
        return Err(());
    }
    Ok(())
}
unsafe fn scalar(db: *mut ffi::sqlite3, sql: &str, args: &[&str]) -> Result<i64, ()> {
    let s = Statement::new(db, sql, args)?;
    if ffi::sqlite3_step(s.0) != ffi::SQLITE_ROW {
        return Err(());
    }
    Ok(ffi::sqlite3_column_int64(s.0, 0))
}
unsafe fn invalidate(
    db: *mut ffi::sqlite3,
    scope: &str,
    identity: &str,
    epoch: u64,
    history: Option<(&str, &str)>,
) -> Result<(), ()> {
    let binding = match scope {
        "runtime" | "runtime_history" => "runtime_task_id",
        "session" | "history" | "history_reset" => "acp_session_id",
        _ => return Err(()),
    };
    let mut rows = Vec::new();
    {
        let stmt = Statement::new(
            db,
            &format!(
                "SELECT e.execution_id,e.version,t.task_id,t.version,t.project_id
            FROM workspace_executions e JOIN workspace_tasks t USING(task_id) WHERE e.{binding}=?"
            ),
            &[identity],
        )?;
        loop {
            match ffi::sqlite3_step(stmt.0) {
                ffi::SQLITE_DONE => break,
                ffi::SQLITE_ROW => rows.push((
                    stmt.text(0)?,
                    ffi::sqlite3_column_int64(stmt.0, 1),
                    stmt.text(2)?,
                    ffi::sqlite3_column_int64(stmt.0, 3),
                    stmt.text(4)?,
                )),
                _ => return Err(()),
            }
        }
    }
    for (execution, ev, task, tv, project) in rows {
        let ev = ev.checked_add(1).ok_or(())?;
        let tv = tv.checked_add(1).ok_or(())?;
        exec(
            db,
            "UPDATE workspace_executions SET version=version+1 WHERE execution_id=?",
            &[&execution],
        )?;
        exec(
            db,
            "UPDATE workspace_tasks SET version=version+1 WHERE task_id=?",
            &[&task],
        )?;
        exec(
            db,
            "UPDATE workspace_projects SET version=version+1 WHERE project_id=?",
            &[&project],
        )?;
        append(db, &project, &task, "task", tv, history)?;
        let kind = match scope {
            "history" | "runtime_history" => "execution_history",
            "history_reset" => "execution_history_reset",
            _ => "execution",
        };
        append(db, &project, &execution, kind, ev, history)?;
    }
    if history.is_some() {
        return Ok(());
    }
    exec(
        db,
        "INSERT OR REPLACE INTO temp.workspace_outbox_seen(scope,identity,epoch) VALUES (?,?,?)",
        &[scope, identity, &epoch.to_string()],
    )?;
    Ok(())
}
/// The typed history record carries a unique seed and commit timestamp.
/// Replay must allocate the same two event identities in every projection.
pub(super) fn activity(db: &Connection, session: &str, seed: &str, at: &str) -> CoreResult<()> {
    // SAFETY: the caller holds this connection's projection transaction and
    // no statements escape invalidate. No connection is constructed here.
    unsafe { invalidate(db.handle(), "history", session, 0, Some((seed, at))) }
        .map_err(|_| crate::CoreError::Refused("outbox_append_failed"))
}
unsafe fn append(
    db: *mut ffi::sqlite3,
    project: &str,
    entity: &str,
    kind: &str,
    version: i64,
    history: Option<(&str, &str)>,
) -> Result<(), ()> {
    if version <= 0 || !valid_id(project) || !valid_id(entity) {
        return Err(());
    }
    exec(
        db,
        "INSERT OR IGNORE INTO workspace_outbox_state(project_id) VALUES (?)",
        &[project],
    )?;
    exec(
        db,
        "UPDATE workspace_outbox_state SET high_watermark=high_watermark+1 WHERE project_id=?",
        &[project],
    )?;
    let seq = scalar(
        db,
        "SELECT high_watermark FROM workspace_outbox_state WHERE project_id=?",
        &[project],
    )?;
    if seq <= 0 {
        return Err(());
    }
    let (event, at, digest) = metadata(project, entity, kind, version, history).map_err(|_| ())?;
    exec(
        db,
        "INSERT INTO workspace_outbox VALUES (?,?,?,?,?,?,?,?)",
        &[
            project,
            &seq.to_string(),
            &event,
            entity,
            kind,
            &version.to_string(),
            &at,
            &digest,
        ],
    )?;
    let floor = retention_floor(seq).to_string();
    exec(
        db,
        "DELETE FROM workspace_outbox WHERE project_id=? AND sequence<=?",
        &[project, &floor],
    )?;
    exec(
        db,
        "UPDATE workspace_outbox_state SET retained_floor=max(retained_floor,?) WHERE project_id=?",
        &[&floor, project],
    )?;
    Ok(())
}
/// Public explicit append requires an explicit transaction; only metadata is persisted.
pub fn append_tx(
    db: &rusqlite::Transaction<'_>,
    project: &str,
    entity: &str,
    kind: &str,
    version: i64,
) -> CoreResult<()> {
    validate_explicit(kind, version)?;
    // SAFETY: transaction holds Connection exclusively for the call. No rusqlite
    // statement/borrow is live while this raw statement adapter executes.
    unsafe { append(db.handle(), project, entity, kind, version, None) }
        .map_err(|_| crate::CoreError::Refused("outbox_append_failed"))
}
#[cfg(test)]
mod tests {
    use super::*;
    fn bound() -> Connection {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch(super::super::schema::SQL).unwrap();
        db.pragma_update(None, "foreign_keys", "ON").unwrap();
        install(&mut db).unwrap();
        db.execute_batch("INSERT INTO tasks VALUES ('runtime','/fixture','now');
            INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at) VALUES ('runtime','CREATED','goal','now','now');
            INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
            INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES ('task','p','description','now');
            INSERT INTO workspace_executions VALUES ('execution','task','runtime','session',1,1,'now');").unwrap();
        db
    }
    #[test]
    fn reentrant_callback_works_in_autocommit_and_aborts_entire_statement_on_error() {
        let db = bound();
        assert!(db.is_autocommit());
        db.execute("UPDATE runtime_tasks SET goal='committed'", [])
            .unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM workspace_outbox", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        db.execute_batch(
            "CREATE TRIGGER fail_second BEFORE INSERT ON workspace_outbox WHEN NEW.sequence%2=0
            BEGIN SELECT RAISE(ABORT,'injected'); END;",
        )
        .unwrap();
        assert!(db
            .execute("UPDATE runtime_tasks SET goal='must-rollback'", [])
            .is_err());
        assert!(db.is_autocommit());
        assert_eq!(
            db.query_row("SELECT goal FROM runtime_tasks", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "committed"
        );
        assert_eq!(
            db.query_row(
                "SELECT high_watermark FROM workspace_outbox_state",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            2
        );
        assert_eq!(
            db.query_row("SELECT version FROM workspace_executions", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
    }
    #[test]
    fn updates_moving_binding_invalidate_both_old_and_new_targets() {
        let db = bound();
        db.execute_batch("INSERT INTO tasks VALUES ('other','/fixture','now');
            INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at) VALUES ('other','CREATED','goal','now','now');
            INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES ('other-task','p','description','now');
            INSERT INTO workspace_executions VALUES ('other-execution','other-task','other','other-session',1,1,'now');").unwrap();
        // Move a private session's binding column; use task_language's task_id
        // because it can move without breaking runtime_tasks' foreign keys.
        db.execute("INSERT INTO task_language VALUES ('runtime','en')", [])
            .unwrap();
        db.execute("UPDATE task_language SET task_id='other'", [])
            .unwrap();
        assert_eq!(
            db.query_row("SELECT count(*) FROM workspace_outbox", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            6
        );
    }
    #[test]
    fn callback_registered_per_connection_cannot_publish_on_independent_writer() {
        let db = bound();
        let hooks:i64=db.query_row("SELECT count(*) FROM sqlite_master WHERE type='trigger' AND name LIKE 'workspace_outbox_%'",[],|r|r.get(0)).unwrap();
        assert_eq!(hooks, 0);
    }
}
