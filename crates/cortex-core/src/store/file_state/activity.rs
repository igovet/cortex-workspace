//! Task-scoped format-13 display transactions. Prepared updates and live
//! transcript references publish directly. Legacy callbacks stage inserts in
//! a private TEMP view; no shared SQL transaction spans the task file sync.
//! The ordered prefix assigns projection rowids and invalidation sequence
//! numbers. Neither is returned from the producer callback.

pub(super) mod direct;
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
pub(super) struct Activity {
    pub(super) task_activity: String,
    pub(super) seed: String,
    pub(super) at: String,
    pub(super) rows: Vec<Update>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) transcript: Vec<Transcript>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    pub(super) session: String,
    pub(super) seq: i64,
    pub(super) body: String,
    pub(super) created: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Transcript {
    pub(super) session: String,
    pub(super) seq: i64,
    pub(super) kind: String,
    pub(super) text: String,
    pub(super) attachments: Option<String>,
    pub(super) message_id: Option<String>,
    pub(super) created: String,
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
    fn new(task: &str, rows: Vec<Update>, transcript: Vec<Transcript>) -> Self {
        Self {
            task_activity: task.to_owned(),
            seed: uuid::Uuid::new_v4().simple().to_string(),
            at: crate::now(),
            rows,
            transcript,
        }
    }

    // Validate the entire record before staging and again during replay.
    fn preflight(&self, db: &Connection) -> CoreResult<()> {
        if self.rows.is_empty() == self.transcript.is_empty()
            || self.transcript.len() > MAX_ROWS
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
        for row in &self.transcript {
            if row.kind != "agent_message"
                || row.attachments.is_some()
                || row.message_id.is_none()
                || row.created.is_empty()
                || row.text.is_empty()
            {
                return Err(INVALID);
            }
            if let Some(previous) = last.insert(&row.session, row.seq) {
                if previous.checked_add(1) != Some(row.seq) {
                    return Err(INVALID);
                }
            } else {
                // Both tables consume the same per-session sequence. Validate
                // the task binding and mirrored outbox capacity as for updates.
                Update {
                    session: row.session.clone(),
                    seq: row.seq,
                    body: "{}".into(),
                    created: row.created.clone(),
                }
                .validate(db, &self.task_activity)?;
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
        if !self.transcript.is_empty() {
            db.execute("INSERT INTO main.sqlite_sequence(name,seq) SELECT 'host_transcript',0 WHERE NOT EXISTS(SELECT 1 FROM main.sqlite_sequence WHERE name='host_transcript')", [])?;
            // Bootstrap can rotate nodes in place. Never traverse the old
            // root again after mutation, even in a second SET expression.
            let mut next_id = db.prepare(
                "SELECT cortex_history_next(root,(SELECT seq FROM main.sqlite_sequence WHERE name='host_transcript'))
                 FROM main.history_roots WHERE name='host_transcript'",
            )?;
            let mut insert_transcript = db.prepare(
                "UPDATE main.history_roots SET root=cortex_history_mutate(
                 name,root,'INSERT',NULL,?8,?1,?2,?3,?4,?5,?6,?7),
                 touched=?8,previous=NULL,ambiguous=0 WHERE name='host_transcript'",
            )?;
            for row in &self.transcript {
                let id: i64 = next_id.query_row([], |r| r.get(0))?;
                if insert_transcript.execute((
                    &row.session,
                    row.seq,
                    &row.kind,
                    &row.text,
                    &row.attachments,
                    &row.message_id,
                    &row.created,
                    id,
                ))? != 1
                {
                    return Err(INVALID);
                }
                if seen.insert(&row.session) {
                    outbox::activity(db, &row.session, &self.seed, &self.at)?;
                }
            }
            db.execute("UPDATE main.sqlite_sequence SET seq=(SELECT touched FROM main.history_roots WHERE name='host_transcript') WHERE name='host_transcript'", [])?;
            db.execute(
                "UPDATE main.history_roots SET touched=NULL WHERE name='host_transcript'",
                [],
            )?;
        }
        if installed {
            db.execute("UPDATE temp.file_capture SET replaying=0", [])?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureMode {
    AdHocUpdates,
    Updates,
}

fn capture<T>(
    db: &mut Connection,
    task: &str,
    mode: CaptureMode,
    body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
) -> CoreResult<(T, Activity)> {
    if mode == CaptureMode::Updates && !db.table_exists(Some("temp"), "activity_rows")? {
        let tx = db.transaction()?;
        install(&tx)?;
        tx.commit()?;
    }
    with_history_authorizer(db, true, |db, restricted| {
        capture_rows(
            db,
            task,
            mode != CaptureMode::AdHocUpdates,
            body,
            restricted,
        )
    })
}

fn with_history_authorizer<T>(
    db: &mut Connection,
    capture_updates: bool,
    run: impl FnOnce(&Connection, &AtomicBool) -> CoreResult<T>,
) -> CoreResult<T> {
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
            AuthAction::Insert { table_name }
                if capture_updates && ctx.database_name == Some("temp") =>
            {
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
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(db, &restricted)));
    db.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    result.unwrap_or_else(|payload| std::panic::resume_unwind(payload))
}

fn restrict<T>(restricted: &AtomicBool, body: impl FnOnce() -> T) -> T {
    struct Reset<'a>(&'a AtomicBool);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }
    restricted.store(true, Ordering::Relaxed);
    let _active = Reset(restricted);
    body()
}

fn install(db: &Connection) -> CoreResult<()> {
    db.execute_batch(
        "CREATE TEMP TABLE activity_rows(session_id TEXT NOT NULL, seq INTEGER NOT NULL,
            update_json TEXT NOT NULL, created_at TEXT NOT NULL, UNIQUE(session_id,seq));
         CREATE TEMP VIEW host_updates AS SELECT * FROM main.host_updates
            UNION ALL SELECT * FROM temp.activity_rows;
         CREATE TEMP TABLE activity_transcript(session_id TEXT NOT NULL, seq INTEGER NOT NULL,
            kind TEXT NOT NULL, text TEXT NOT NULL, attachments_json TEXT, message_id TEXT,
            created_at TEXT NOT NULL, UNIQUE(session_id,seq));
         CREATE TEMP VIEW host_transcript AS SELECT * FROM main.host_transcript
            UNION ALL SELECT NULL,session_id,seq,kind,text,attachments_json,message_id,created_at FROM temp.activity_transcript;
         CREATE TEMP TRIGGER stage_activity INSTEAD OF INSERT ON temp.host_updates BEGIN
            SELECT RAISE(ABORT,'history_batch_full') WHERE (SELECT count(*) FROM activity_rows)>=64;
            SELECT RAISE(ABORT,'history_duplicate') WHERE EXISTS(
                SELECT 1 FROM activity_rows WHERE session_id=NEW.session_id AND seq=NEW.seq);
            INSERT INTO activity_rows VALUES(NEW.session_id,NEW.seq,NEW.update_json,NEW.created_at);
         END;
         CREATE TEMP TRIGGER stage_transcript INSTEAD OF INSERT ON temp.host_transcript BEGIN
            SELECT RAISE(ABORT,'history_batch_full') WHERE (SELECT count(*) FROM activity_transcript)>=64;
            SELECT RAISE(ABORT,'history_duplicate') WHERE EXISTS(
                SELECT 1 FROM activity_transcript WHERE session_id=NEW.session_id AND seq=NEW.seq);
            INSERT INTO activity_transcript VALUES(NEW.session_id,NEW.seq,NEW.kind,NEW.text,NEW.attachments_json,NEW.message_id,NEW.created_at);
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
    let value = restrict(restricted, || body(&tx))?;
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
    let transcript = tx
        .prepare("SELECT session_id,seq,kind,text,attachments_json,message_id,created_at FROM temp.activity_transcript ORDER BY rowid")?
        .query_map([], |r| Ok(Transcript {
            session: r.get(0)?, seq: r.get(1)?, kind: r.get(2)?, text: r.get(3)?,
            attachments: r.get(4)?, message_id: r.get(5)?, created: r.get(6)?,
        }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tx.rollback()?;
    Ok((value, Activity::new(task, rows, transcript)))
}

/// Own this connection exclusively. Legacy callbacks can install a reusable
/// TEMP view that shadows the ordinary history writer.
pub(in crate::store) struct HistoryStore {
    key: crate::store::ProjectKey,
    legacy: std::cell::OnceCell<Store>,
    live: std::cell::RefCell<super::rows::live::LiveReader>,
    display: std::cell::RefCell<super::rows::display::DisplayReader>,
}

impl HistoryStore {
    pub(in crate::store) fn open(key: crate::store::ProjectKey) -> CoreResult<Self> {
        Ok(Self {
            key,
            legacy: Default::default(),
            live: Default::default(),
            display: Default::default(),
        })
    }

    fn callback_store(&self) -> CoreResult<&Store> {
        if self.legacy.get().is_none() {
            let store = Store::open_waiting(self.key.clone(), OpenMode::RuntimeValidate)?;
            let _ = self.legacy.set(store);
        }
        self.legacy.get().ok_or(INVALID)
    }

    pub(in crate::store) fn write_task_history<T>(
        &self,
        task: &str,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.callback_store()?
            .task_history(task, CaptureMode::Updates, body)
    }

    pub(in crate::store) fn write_update_rows(
        &self,
        task: &str,
        body: impl FnOnce(&Connection) -> CoreResult<Vec<(String, i64, String, String)>>,
    ) -> CoreResult<()> {
        self.callback_store()?.publish_history(task, |db| {
            let rows = with_history_authorizer(db, false, |db, restricted| {
                let tx = db.unchecked_transaction()?;
                let rows = restrict(restricted, || body(&tx))?;
                tx.rollback()?;
                Ok(rows)
            })?;
            let rows = rows
                .into_iter()
                .map(|(session, seq, body, created)| Update {
                    session,
                    seq,
                    body,
                    created,
                })
                .collect();
            Ok(((), Activity::new(task, rows, Vec::new())))
        })
    }

    pub(in crate::store) fn publish_live_ranges(
        &self,
        task: &str,
        ranges: impl FnOnce() -> Vec<(crate::store::executor::LiveTarget, String, String)>,
    ) -> CoreResult<()> {
        if task.is_empty() {
            return Err(INVALID);
        }
        let selector = Store::open_selector(
            self.key.clone(),
            OpenMode::RuntimeValidate,
            crate::store::READ_ACCESS_WAIT,
            Duration::ZERO,
        )?;
        if selector.version != super::VERSION {
            return refuse("unsupported_storage");
        }
        let root = selector.key.directory();
        let _connection =
            AccessLock::acquire(&root.join(".connections.lock"), true, false, Duration::ZERO)?;
        let _shared =
            AccessLock::acquire(&root.join(".file-state.lock"), false, false, Duration::ZERO)?;
        let id = super::generation(&selector.db)?;
        let _task = log::Activity::lock(&root, &id, task)?;
        let mut reader = self.live.borrow_mut();
        let cursor = reader.refresh(
            &root,
            &id,
            selector
                .key
                .root()
                .to_str()
                .ok_or(CoreError::Refused("invalid_project"))?,
        )?;
        let offset = log::Activity::offset(cursor, task);
        let previous = cursor.head_snapshot();
        let ranges = ranges();
        let mut seen = HashSet::new();
        let mut transcript = Vec::with_capacity(ranges.len());
        for (target, pointer, created) in ranges {
            crate::store::journal::stream::validate_pointer(&pointer)?;
            if seen.insert(target.session.clone()) {
                reader.validate(task, &target.session, target.seq)?;
            }
            transcript.push(Transcript {
                session: target.session,
                seq: target.seq,
                kind: "agent_message".into(),
                text: pointer,
                attachments: None,
                message_id: Some(target.message_id),
                created,
            });
        }
        if transcript.is_empty() {
            return Ok(());
        }
        let activity = Activity::new(task, Vec::new(), transcript);
        reader.preflight(&activity)?;
        let bytes = serde_json::to_vec(&activity)?;
        log::Activity::stage(&root, &id, task, offset, &bytes)?
            .publish_independent(&id, &previous)?;
        selector.key.notify_committed();
        Ok(())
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
        self.task_history(task, CaptureMode::AdHocUpdates, body)
    }

    fn task_history<T>(
        &self,
        task: &str,
        mode: CaptureMode,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.publish_history(task, |db| capture(db, task, mode, body))
    }

    fn publish_history<T>(
        &self,
        task: &str,
        prepare: impl FnOnce(&mut Connection) -> CoreResult<(T, Activity)>,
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
        let mut db = self.callback_db()?;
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
                .callbacks
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            let position = current.as_ref().filter(|p| p.id == id).ok_or(INVALID)?;
            let cursor = position.cursor.as_ref().ok_or(CoreError::Refused("busy"))?;
            (log::Activity::offset(cursor, task), cursor.head_snapshot())
        };
        let batch = crate::store::journal::Batch::start(root.clone());
        // Let rollback and authorizer removal run normally before unwinding.
        // A producer panic must not poison the reusable projection or store.
        let result =
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| prepare(&mut db))) {
                Ok(result) => result,
                Err(payload) => {
                    drop(batch);
                    drop(replica);
                    drop(db);
                    std::panic::resume_unwind(payload);
                }
            };
        let (value, activity) = result?;
        if activity.rows.is_empty() && activity.transcript.is_empty() {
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

impl Store {
    pub fn with_file_display_reader<T>(
        &self,
        task: &str,
        body: impl FnOnce(&crate::store::executor::FileDisplay<'_>) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (shared, id) = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            (
                replica.shared.clone(),
                super::generation(&replica.selector)?,
            )
        };
        // Never hold the project position mutex during a journal read,
        // callback or file open. Each active task has a separate reader.
        let readers = {
            let mut slot = shared.lock().map_err(|_| INVALID)?;
            let pool = &mut slot.as_mut().ok_or(INVALID)?.display;
            let reader = pool
                .iter()
                .position(|(id, _)| id == task)
                .and_then(|i| pool.remove(i))
                .map(|(_, reader)| reader)
                .unwrap_or_default();
            pool.push_front((task.to_owned(), reader.clone()));
            pool.truncate(4);
            reader
        };
        let mut reader = readers.lock().map_err(|_| INVALID)?;
        reader.refresh(
            &self.key.directory(),
            &id,
            self.key.root().to_str().ok_or(INVALID)?,
            task,
        )?;
        body(&crate::store::executor::FileDisplay(&reader)).map(Some)
    }
}

impl HistoryStore {
    pub(in crate::store) fn write_file_rows(
        &self,
        task: &str,
        body: impl FnOnce(
            &crate::store::executor::FileDisplay<'_>,
        ) -> CoreResult<Vec<(String, i64, String, String)>>,
    ) -> CoreResult<()> {
        if task.is_empty() {
            return Err(INVALID);
        }
        let selector = Store::open_selector(
            self.key.clone(),
            OpenMode::RuntimeValidate,
            crate::store::READ_ACCESS_WAIT,
            Duration::ZERO,
        )?;
        if selector.version != super::VERSION {
            return refuse("unsupported_storage");
        }
        let root = selector.key.directory();
        let _connection =
            AccessLock::acquire(&root.join(".connections.lock"), true, false, Duration::ZERO)?;
        let _shared =
            AccessLock::acquire(&root.join(".file-state.lock"), false, false, Duration::ZERO)?;
        let id = super::generation(&selector.db)?;
        let _task = log::Activity::lock(&root, &id, task)?;
        let mut reader = self.display.borrow_mut();
        reader.refresh(
            &root,
            &id,
            selector.key.root().to_str().ok_or(INVALID)?,
            task,
        )?;
        let cursor = reader.cursor();
        let offset = log::Activity::offset(cursor, task);
        let previous = cursor.head_snapshot();
        let batch = crate::store::journal::Batch::start(root.clone());
        let rows = body(&crate::store::executor::FileDisplay(&reader))?;
        if rows.is_empty() {
            return Ok(());
        }
        let activity = Activity::new(
            task,
            rows.into_iter()
                .map(|(session, seq, body, created)| Update {
                    session,
                    seq,
                    body,
                    created,
                })
                .collect(),
            Vec::new(),
        );
        reader.preflight(&activity)?;
        batch.flush()?;
        drop(batch);
        let bytes = serde_json::to_vec(&activity)?;
        log::Activity::stage(&root, &id, task, offset, &bytes)?
            .publish_independent(&id, &previous)?;
        selector.key.notify_committed();
        Ok(())
    }
}
