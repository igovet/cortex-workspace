//! Task-scoped format-13 display transactions. Only plain host_updates
//! inserts can enter this path. A private TEMP view captures inserts against
//! a read snapshot; no shared SQL transaction spans the task file sync.
//! The ordered prefix assigns projection rowids and invalidation sequence
//! numbers. Neither is returned from the producer callback.

use super::{log, AccessLock, Store};
use crate::{error::refuse, store::outbox, CoreError, CoreResult, OpenMode};
use rusqlite::{
    hooks::{AuthAction, AuthContext, Authorization},
    Connection, Transaction,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

const INVALID: CoreError = CoreError::Refused("invalid_task_history");
const MAX_ROWS: usize = 64;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Activity {
    task_activity: String,
    seed: String,
    at: String,
    rows: Vec<Update>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    session: String,
    seq: i64,
    body: String,
    created: String,
}

pub(super) fn is_record(bytes: &[u8]) -> bool {
    bytes.starts_with(br#"{"task_activity":"#)
}

pub(super) fn check_key(bytes: &[u8], key: &str) -> CoreResult<()> {
    #[derive(Deserialize)]
    struct Binding {
        task_activity: String,
    }
    let task = serde_json::from_slice::<Binding>(bytes)?.task_activity;
    if crate::digest(task.as_bytes()) != key {
        return Err(INVALID);
    }
    Ok(())
}

pub(super) fn replay(db: &Connection, bytes: &[u8]) -> CoreResult<()> {
    let activity: Activity = serde_json::from_slice(bytes)?;
    activity.apply(db)
}

impl Update {
    fn validate(&self, db: &Connection, task: &str) -> CoreResult<()> {
        // A bound session also produces two outbox events on replay. Reject
        // invalid entity IDs and exhausted versions before publishing bytes.
        let valid: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM main.acp_host_sessions s
               LEFT JOIN main.workspace_executions e ON e.acp_session_id=s.session_id
               LEFT JOIN main.workspace_tasks t ON t.task_id=e.task_id
               WHERE s.session_id=?1 AND s.task_id=?2
                 AND (e.acp_session_id IS NULL OR (
                    e.runtime_task_id=?2
                    AND length(e.execution_id) BETWEEN 1 AND 128
                    AND length(t.task_id) BETWEEN 1 AND 128
                    AND length(t.project_id) BETWEEN 1 AND 128
                    AND e.version < ?5 AND t.version < ?5)))
             AND ?3 = 1 + max(
                coalesce((SELECT max(seq) FROM main.host_updates WHERE session_id=?1),-1),
                coalesce((SELECT max(seq) FROM main.host_transcript WHERE session_id=?1),-1))
             AND json_valid(?4)",
            (&self.session, task, self.seq, &self.body, i64::MAX),
            |r| r.get(0),
        )?;
        if !valid || self.session.is_empty() || self.seq < 0 || self.created.is_empty() {
            return Err(INVALID);
        }
        Ok(())
    }
}

impl Activity {
    // Validate the entire record before staging and again during replay.
    fn preflight(&self, db: &Connection) -> CoreResult<()> {
        if self.rows.is_empty()
            || self.rows.len() > MAX_ROWS
            || self.task_activity.is_empty()
            || self.seed.len() != 32
            || !self.seed.bytes().all(|b| b.is_ascii_hexdigit())
            || self.at.is_empty()
        {
            return Err(INVALID);
        }
        let mut last = std::collections::HashMap::<&str, i64>::new();
        for update in &self.rows {
            if let Some(previous) = last.insert(&update.session, update.seq) {
                if previous.checked_add(1) != Some(update.seq)
                    || update.created.is_empty()
                    || !db.query_row("SELECT json_valid(?)", [&update.body], |row| {
                        row.get::<_, bool>(0)
                    })?
                {
                    return Err(INVALID);
                }
            } else {
                update.validate(db, &self.task_activity)?;
            }
        }
        Ok(())
    }

    fn apply(&self, db: &Connection) -> CoreResult<()> {
        self.preflight(db)?;
        let installed = super::rows::Catalog::begin_replay(db)?;
        let mut seen = HashSet::new();
        // Main triggers are disabled during ordered replay, including
        // the normal view trigger. Allocate exactly its next rowid here.
        let mut insert = db.prepare(
            "UPDATE main.history_roots SET root=cortex_history_mutate(
                 name,root,'INSERT',NULL,cortex_history_next(root,0),?1,?2,?3,?4),
                 touched=NULL,previous=NULL,ambiguous=0 WHERE name='host_updates'",
        )?;
        for update in &self.rows {
            if insert.execute((&update.session, update.seq, &update.body, &update.created))? != 1 {
                return Err(INVALID);
            }
            if seen.insert(&update.session) {
                outbox::activity(db, &update.session, &self.seed, &self.at)?;
            }
        }
        if installed {
            db.execute("UPDATE temp.file_capture SET replaying=0", [])?;
        }
        Ok(())
    }
}

fn capture<T>(
    db: &mut Connection,
    task: &str,
    dedicated: bool,
    body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
) -> CoreResult<(T, Activity)> {
    // Let SQLite initialize the read-only virtual tables before imposing
    // the producer restrictions. xConnect declares the table schema.
    db.prepare("SELECT 1 FROM main.host_updates, main.host_transcript LIMIT 0")?;
    let restricted = Arc::new(AtomicBool::new(false));
    let running = restricted.clone();
    db.authorizer(Some(move |ctx: AuthContext<'_>| {
        if !running.load(Ordering::Relaxed) {
            return Authorization::Allow;
        }
        let allowed = match ctx.action {
            AuthAction::Read { .. } | AuthAction::Select | AuthAction::Recursive => true,
            AuthAction::Function { function_name } => {
                !function_name.eq_ignore_ascii_case("cortex_history_mutate")
                    && !function_name.eq_ignore_ascii_case("cortex_workspace_invalidate")
            }
            AuthAction::Insert { table_name } if ctx.database_name == Some("temp") => {
                table_name == "host_updates"
                    || (table_name == "activity_rows" && ctx.accessor == Some("stage_activity"))
            }
            _ => false,
        };
        if allowed {
            Authorization::Allow
        } else {
            Authorization::Deny
        }
    }))?;
    let result = capture_rows(db, task, dedicated, body, &restricted);
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    result
}

fn install(db: &Connection) -> CoreResult<()> {
    db.execute_batch(
        "CREATE TEMP TABLE activity_rows(session_id TEXT NOT NULL, seq INTEGER NOT NULL,
            update_json TEXT NOT NULL, created_at TEXT NOT NULL, UNIQUE(session_id,seq));
         CREATE TEMP VIEW host_updates AS SELECT * FROM main.host_updates
            UNION ALL SELECT * FROM temp.activity_rows;
         CREATE TEMP TRIGGER stage_activity INSTEAD OF INSERT ON temp.host_updates BEGIN
            SELECT RAISE(ABORT,'history_batch_full') WHERE (SELECT count(*) FROM activity_rows)>=64;
            SELECT RAISE(ABORT,'history_duplicate') WHERE EXISTS(
                SELECT 1 FROM activity_rows WHERE session_id=NEW.session_id AND seq=NEW.seq);
            INSERT INTO activity_rows VALUES(NEW.session_id,NEW.seq,NEW.update_json,NEW.created_at);
         END;",
    )?;
    Ok(())
}

fn capture_rows<T>(
    db: &Connection,
    task: &str,
    dedicated: bool,
    body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    restricted: &AtomicBool,
) -> CoreResult<(T, Activity)> {
    let tx = db.unchecked_transaction()?;
    if !dedicated {
        install(&tx)?;
    }
    struct Reset<'a>(&'a AtomicBool);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }
    restricted.store(true, Ordering::Relaxed);
    let active = Reset(restricted);
    let value = body(&tx);
    drop(active);
    let value = value?;
    let rows = tx
        .prepare(
            "SELECT session_id,seq,update_json,created_at FROM temp.activity_rows ORDER BY rowid",
        )?
        .query_map([], |r| {
            Ok(Update {
                session: r.get(0)?,
                seq: r.get(1)?,
                body: r.get(2)?,
                created: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tx.rollback()?;
    Ok((
        value,
        Activity {
            task_activity: task.to_owned(),
            seed: uuid::Uuid::new_v4().simple().to_string(),
            at: crate::now(),
            rows,
        },
    ))
}

/// Own this connection exclusively. Its TEMP view shadows the ordinary
/// history writer, so never expose the underlying Store to other operations.
/// Rolling back only staged rows avoids reparsing the entire main schema.
pub(in crate::store) struct HistoryStore(Store);

impl HistoryStore {
    pub(in crate::store) fn open(key: crate::store::ProjectKey) -> CoreResult<Self> {
        let mut store = Store::open_waiting(key, OpenMode::RuntimeValidate)?;
        let db = store
            .connection
            .get_mut()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        install(db)?;
        Ok(Self(store))
    }

    pub(in crate::store) fn write_task_history<T>(
        &self,
        task: &str,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.0.task_history(task, true, body)
    }
}

impl Store {
    /// Insert already prepared tool updates for a single task. The callback
    /// runs once against a read snapshot and a private host_updates view.
    /// It must not depend on other tasks or perform external effects.
    /// Ordinary operations continue to use Store::write.
    pub fn write_task_history<T>(
        &self,
        task: &str,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.task_history(task, false, body)
    }

    fn task_history<T>(
        &self,
        task: &str,
        dedicated: bool,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::InspectImmutable | OpenMode::LiveReadOnly
            )
        {
            return refuse("storage_read_lane");
        }
        if task.is_empty() {
            return Err(INVALID);
        }
        let state = self
            .file_state
            .as_ref()
            .ok_or(CoreError::Refused("unsupported_storage"))?;
        let root = self.key.directory();
        let _access = self.access()?;
        let mut db = self
            .connection
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let _shared =
            AccessLock::acquire(&root.join(".file-state.lock"), false, false, Duration::ZERO)?;
        let replica = state
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let id = super::generation(&replica.selector)?;
        let _task = log::Activity::lock(&root, &id, task)?;
        replica.refresh(&db, &root)?;
        let (offset, previous) = {
            let current = replica
                .shared
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            let position = current.as_ref().filter(|p| p.id == id).ok_or(INVALID)?;
            let cursor = position.cursor.as_ref().ok_or(CoreError::Refused("busy"))?;
            (log::Activity::offset(cursor, task), cursor.head_snapshot())
        };
        let batch = crate::store::journal::Batch::start(root.clone());
        // Let rollback and authorizer removal run normally before unwinding.
        // A producer panic must not poison the reusable projection or store.
        let mut panic = None;
        let result = capture(&mut db, task, dedicated, |tx| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(tx))).unwrap_or_else(
                |payload| {
                    panic = Some(payload);
                    Err(INVALID)
                },
            )
        });
        if let Some(payload) = panic {
            drop(batch);
            drop(replica);
            drop(db);
            std::panic::resume_unwind(payload);
        }
        let (value, activity) = result?;
        if activity.rows.is_empty() {
            return Ok(value);
        }
        activity.preflight(&db)?;
        batch.flush()?;
        drop(batch);
        let bytes = serde_json::to_vec(&activity)?;
        let staged = log::Activity::stage(&root, &id, task, offset, &bytes)?;
        // Shared access excludes ordinary writes and the task lock keeps
        // this segment's offset and session sequences stable. Other tasks
        // can publish first, so leave the cursor for ordered replay on refresh.
        staged.publish_independent(&id, &previous)?;
        drop(replica);
        drop(db);
        self.key.notify_committed();
        Ok(value)
    }
}
