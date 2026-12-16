//! Format 13. Only the location and generation selector are durable in
//! SQLite. Connections share one bounded, disposable projection. The
//! append-only transaction file is authoritative, including for readers in
//! another process. A projection can always be discarded and rebuilt.
mod activity;
pub(super) use activity::HistoryStore;
mod durable;
pub(super) use durable::{convert_legacy, upgrade as upgrade_durable};
mod history_reclaim;
mod log;
mod migrate;
mod purge;
pub(super) mod rows;
pub(super) use rows::materialized_draft;
mod scratch;
use super::{history_files, locks::AccessLock, schema, Store};
use crate::{error::refuse, CoreError, CoreResult};
pub(super) use migrate::{cleanup_pending, finish_cleanup, migrate};
pub(super) use purge::{finish as finish_purge, pending as purge_pending};
use rusqlite::{config::DbConfig, functions::FunctionFlags, Connection, Transaction};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::Duration,
};

pub(super) const VERSION: i64 = 13;
thread_local! { static REPLAY:Cell<bool> = const {Cell::new(false)}; }
pub(super) fn replaying() -> bool {
    REPLAY.get()
}

pub fn database_path(db: &Connection) -> Option<PathBuf> {
    if let Some(path) = db
        .path()
        .filter(|p| !p.is_empty() && !p.ends_with("/projection.sqlite3"))
    {
        return Some(path.into());
    }
    db.query_row("SELECT cortex_store_path()", [], |r| r.get::<_, String>(0))
        .ok()
        .map(PathBuf::from)
}

fn memory() -> CoreResult<Connection> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON;")?;
    let tx = db.unchecked_transaction()?;
    schema::install(&tx)?;
    tx.commit()?;
    Ok(db)
}

fn project<T>(db: &Connection, body: impl FnOnce(&Connection) -> CoreResult<T>) -> CoreResult<T> {
    // Do not fire application triggers twice. Each batch already contains
    // the original trigger effects and all committed outbox rows.
    let readonly = db.pragma_query_value(None, "query_only", |r| r.get::<_, bool>(0))?;
    if readonly {
        db.pragma_update(None, "query_only", false)?;
    }
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    let result = REPLAY.replace(true);
    let applied = (|| -> CoreResult<T> {
        let tx = db.unchecked_transaction()?;
        let value = body(&tx)?;
        tx.commit()?;
        Ok(value)
    })();
    REPLAY.set(result);
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, true)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
    if readonly {
        db.pragma_update(None, "query_only", true)?;
    }
    applied
}

fn scratch_db(file: &scratch::Scratch, first: bool) -> CoreResult<Connection> {
    let db = Connection::open_with_flags(
        file.path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(Duration::from_secs(2))?;
    // The durable commit point is the synced JSONL head. This disposable
    // projection is never trusted or reused across process lifetimes.
    db.execute_batch(
        "PRAGMA mmap_size=0; PRAGMA cache_size=-1024;
        PRAGMA cache_spill=ON; PRAGMA temp_store=MEMORY;
        PRAGMA foreign_keys=ON; PRAGMA synchronous=OFF;
        PRAGMA wal_autocheckpoint=256; PRAGMA journal_size_limit=4194304;",
    )?;
    if first {
        let tx = db.unchecked_transaction()?;
        schema::install(&tx)?;
        tx.commit()?;
    }
    history_files::install(&db, file.index(), first)?;
    Ok(db)
}

fn replay(
    db: &Connection,
    root: &Path,
    id: &str,
    cursor: &mut log::Cursor,
    catalog: &rows::Catalog,
) -> CoreResult<()> {
    let Some(changes) = log::changes(root, id, cursor)? else {
        return Ok(());
    };
    // A single published head can commit several ordered task deltas. A
    // missing or corrupt last segment must roll back every preceding change.
    let next = project(db, |tx| {
        changes.read(|payload| match payload {
            log::Payload::Snapshot(reader) => catalog.apply_snapshot(tx, reader),
            log::Payload::Delta(data) if activity::is_record(data) => activity::replay(tx, data),
            log::Payload::Delta(data) => catalog.apply(tx, data),
        })
    })?;
    cursor.advance(next);
    Ok(())
}

// Only a brand new projection may update the index in place. On replay
// failure the caller discards the entire scratch directory. Once a reader can
// see the projection, its root must remain readable across later commits.
fn bootstrap(
    file: &scratch::Scratch,
    db: &Connection,
    root: &Path,
    id: &str,
    catalog: &rows::Catalog,
) -> CoreResult<log::Cursor> {
    let mut cursor = log::Cursor::default();
    let index = file.index();
    index.begin_bootstrap();
    replay(db, root, id, &mut cursor, catalog)?;
    index.finish_bootstrap()?;
    Ok(cursor)
}

fn verify_snapshot_as(
    root: &Path,
    source: &Connection,
    source_catalog: &rows::Catalog,
    id: &str,
) -> CoreResult<log::Cursor> {
    let expected = log::measure(source, source_catalog)?;
    let cursor = log::create_snapshot(root, id, source, source_catalog, expected.0)?;
    let verify = (|| -> CoreResult<()> {
        // The source is frozen for the cutover. Verify the actual committed
        // bytes via the same digest and record decoder used for recovery.
        let empty = log::Cursor::default();
        let changes = log::changes(root, id, &empty)?
            .ok_or(CoreError::Refused("file_state_verification_failed"))?;
        let verified = changes.read(|record| match record {
            log::Payload::Snapshot(input) => source_catalog.verify_snapshot(source, input),
            log::Payload::Delta(_) => refuse("file_state_verification_failed"),
        })?;
        let db = source;
        // SQLite's foreign_key_check does not cover the history views.
        if db.prepare("PRAGMA foreign_key_check")?.exists([])?
            || db
                .prepare(
                    "SELECT 1 FROM host_transcript h WHERE NOT EXISTS
                       (SELECT 1 FROM acp_host_sessions s WHERE s.session_id=h.session_id)
                     UNION ALL
                     SELECT 1 FROM host_updates h WHERE NOT EXISTS
                       (SELECT 1 FROM acp_host_sessions s WHERE s.session_id=h.session_id)",
                )?
                .exists([])?
            || verified != cursor
        {
            return refuse("file_state_verification_failed");
        }
        Ok(())
    })();
    if let Err(e) = verify {
        log::remove(root, id)?;
        return Err(e);
    }
    Ok(cursor)
}

// One disposable projection per physical store in this process. Each lane
// retains its own SQL connection, TEMP triggers and read transaction. A weak
// entry never keeps an idle project or a removed store alive.
#[derive(Default)]
struct Position {
    publication_keys: std::sync::Arc<Mutex<rows::draft_keys::DraftKeys>>,
    pending_commands: std::sync::Arc<Mutex<rows::restore::RecoveryReader>>,
    exit_watch: std::sync::Arc<Mutex<rows::exit_watch::ExitWatch>>,
    history_reader: std::sync::Arc<Mutex<rows::history_read::HistoryReader>>,
    draft_board: std::sync::Arc<Mutex<rows::board::DraftBoardReader>>,
    receipt_writer: rows::receipt_write::ReceiptWriter,
    worker_authority: std::sync::Arc<Mutex<rows::permissions::WorkerAuthorityReaders>>,
    plan: Option<rows::plan::PlanReader>,
    display:
        std::collections::VecDeque<(String, std::sync::Arc<Mutex<rows::display::DisplayReader>>)>,
    materializer: std::sync::Arc<Mutex<rows::materialize::Materializer>>,
    draft: Option<std::sync::Arc<Mutex<rows::draft::DraftReader>>>,
    commands: Option<rows::commands::CommandReader>,
    report: std::sync::Arc<Mutex<Option<rows::report::ReportReader>>>,
    report_create: std::sync::Arc<Mutex<rows::report_create::DraftCreationReader>>,
    notifications: Option<rows::notifications::NotificationReader>,
    status: std::collections::VecDeque<rows::task_status::StatusReader>,
    events: Option<rows::events::EventReader>,
    questions: Option<rows::questions::QuestionReader>,
    sessions: std::sync::Arc<Mutex<rows::sessions::SessionReader>>,
    assignments: std::collections::VecDeque<rows::assignments::AssignmentReader>,
    verification: Option<rows::review::VerificationReader>,
    binding: Option<(String, rows::binding::Binding, log::Cursor)>,
    id: String,
    callbacks: CallbackShared,
}

// SQL replay can scan the entire generation. It must not hold the file
// readers' cache lock while unrelated tasks are admitting work.
#[derive(Default)]
struct CallbackPosition {
    file: Option<scratch::Scratch>,
    id: String,
    // The local writer temporarily owns the cursor while publishing. Readers
    // can still query the committed WAL snapshot, but must not replay the new
    // head into the same SQLite database ahead of that writer's SQL commit.
    cursor: Option<log::Cursor>,
}
type Shared = std::sync::Arc<Mutex<Option<Position>>>;
type CallbackShared = std::sync::Arc<Mutex<Option<CallbackPosition>>>;

struct Publication<'a> {
    shared: &'a CallbackShared,
    id: String,
    cursor: log::Cursor,
}

impl<'a> Publication<'a> {
    // The caller holds .file-state.lock across refresh, BEGIN and publication.
    fn begin(shared: &'a CallbackShared) -> CoreResult<Self> {
        let mut current = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pos = current
            .as_mut()
            .ok_or(CoreError::Refused("storage_unavailable"))?;
        let cursor = pos.cursor.take().ok_or(CoreError::Refused("busy"))?;
        Ok(Self {
            shared,
            id: pos.id.clone(),
            cursor,
        })
    }
}

impl Drop for Publication<'_> {
    fn drop(&mut self) {
        // An unsuccessful SQL commit returns the original position, so the
        // next refresh reconciles any head already published on disk.
        let mut current = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = current.as_mut() {
            pos.id = std::mem::take(&mut self.id);
            pos.cursor = Some(std::mem::take(&mut self.cursor));
        }
    }
}
fn shared(path: &Path) -> CoreResult<Shared> {
    use std::{
        collections::BTreeMap,
        os::unix::fs::MetadataExt,
        sync::{LazyLock, Weak},
    };
    type Registry = BTreeMap<(PathBuf, u64, u64), Weak<Mutex<Option<Position>>>>;
    static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));
    let m = path.symlink_metadata()?;
    let key = (path.to_owned(), m.dev(), m.ino());
    let mut map = REGISTRY
        .lock()
        .map_err(|_| CoreError::Refused("storage_unavailable"))?;
    map.retain(|_, v| v.strong_count() != 0);
    if let Some(item) = map.get(&key).and_then(Weak::upgrade) {
        return Ok(item);
    }
    let item = Shared::default();
    map.insert(key, std::sync::Arc::downgrade(&item));
    Ok(item)
}

struct Replica {
    callbacks: CallbackShared,
    catalog: Option<rows::Catalog>,
    selector: Connection,
    shared: Shared,
}
pub(super) struct State {
    #[cfg(test)]
    pub(super) forbid_projection: bool,
    replica: Mutex<Replica>,
    // Access is serialized by Store.connection. After a competing writer
    // exhausts one wait, probe the real lock without sleeping on every job.
    contended: AtomicBool,
}
pub(super) fn generation(db: &Connection) -> CoreResult<String> {
    let id: String = db.query_row(
        "SELECT generation FROM file_state_marker WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    if id.len() != 32 || !id.bytes().all(|c| matches!(c, b'0'..=b'9'|b'a'..=b'f')) {
        return refuse("invalid_file_state_generation");
    }
    Ok(id)
}
impl Replica {
    fn catalog(&self) -> CoreResult<&rows::Catalog> {
        self.catalog
            .as_ref()
            .ok_or(CoreError::Refused("storage_unavailable"))
    }
    fn refresh(&self, db: &Connection, root: &Path) -> CoreResult<()> {
        let mut current = self
            .callbacks
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pos = current
            .as_mut()
            .ok_or(CoreError::Refused("storage_unavailable"))?;
        let Some(cursor) = pos.cursor.as_mut() else {
            return Ok(());
        };
        let dir = root.join("file-state").join(&pos.id);
        if !dir.try_exists()? || dir.join("switch").try_exists()? {
            let selected = generation(&self.selector)?;
            if pos.id != selected {
                pos.id = selected;
                *cursor = log::Cursor::default();
            }
        }
        replay(db, root, &pos.id, cursor, self.catalog()?)
    }
}
// Open the selector and validate the committed membership without creating
// a SQL working copy. A direct reader never needs the legacy callback path.
pub(super) fn select(disk: Connection, path: &Path, project: Option<&str>) -> CoreResult<State> {
    let root = path.parent().ok_or(CoreError::Refused("invalid_project"))?;
    let shared = shared(path)?;
    let id = generation(&disk)?;
    let callbacks = {
        let mut current = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pos = current.get_or_insert_with(|| Position {
            id: id.clone(),
            ..Default::default()
        });
        if pos.id != id {
            pos.id.clone_from(&id);
        }
        if let Some(project) = project {
            let (mut binding, mut cursor) = match pos.binding.take() {
                Some((old, binding, cursor)) if old == id => (binding, cursor),
                _ => Default::default(),
            };
            if let Some(next) = rows::scan_changes(root, &id, &cursor, &mut binding, |_| Ok(()))? {
                cursor.advance(next);
            } else if cursor.position().0 == 0 {
                return refuse("file_state_log_corrupt");
            }
            binding.validate(project)?;
            pos.binding = Some((id, binding, cursor));
        }
        pos.callbacks.clone()
    };
    Ok(State {
        #[cfg(test)]
        forbid_projection: false,
        replica: Mutex::new(Replica {
            callbacks,
            catalog: None,
            selector: disk,
            shared,
        }),
        contended: AtomicBool::new(false),
    })
}

impl State {
    pub(super) fn callback_connection(
        &self,
        path: &Path,
        read_only: bool,
    ) -> CoreResult<Connection> {
        #[cfg(test)]
        if self.forbid_projection {
            return refuse("projection_forbidden");
        }
        let root = path.parent().ok_or(CoreError::Refused("invalid_project"))?;
        let mut replica = self
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let id = generation(&replica.selector)?;
        let mut current = replica
            .callbacks
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pos = current.get_or_insert_with(CallbackPosition::default);
        let (db, catalog) = if let Some(file) = pos.file.as_ref() {
            let db = scratch_db(file, false)?;
            let catalog = rows::Catalog::load(&db)?;
            if let Some(cursor) = pos.cursor.as_mut() {
                if pos.id != id {
                    pos.id = id;
                    *cursor = log::Cursor::default();
                }
                replay(&db, root, &pos.id, cursor, &catalog)?;
            }
            (db, catalog)
        } else {
            let file = scratch::Scratch::new(root)?;
            let db = scratch_db(&file, true)?;
            let catalog = rows::Catalog::load(&db)?;
            let cursor = bootstrap(&file, &db, root, &id, &catalog)?;
            let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
            if mode != "wal" {
                return refuse("storage_unavailable");
            }
            pos.file = Some(file);
            pos.id = id;
            pos.cursor = Some(cursor);
            (db, catalog)
        };
        drop(current);
        let logical = path
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?
            .to_owned();
        db.create_scalar_function(
            "cortex_store_path",
            0,
            FunctionFlags::SQLITE_UTF8,
            move |_| Ok(logical.clone()),
        )?;
        if !read_only {
            catalog.install(&db)?;
        }
        replica.catalog = Some(catalog);
        Ok(db)
    }
}

#[cfg(test)]
fn open(disk: Connection, path: &Path, read_only: bool) -> CoreResult<(Connection, State)> {
    let state = select(disk, path, None)?;
    let db = state.callback_connection(path, read_only)?;
    Ok((db, state))
}

#[derive(Default)]
pub(super) struct Deltas {
    parts: Vec<(Option<String>, Vec<u8>)>,
    size: usize,
}

impl Deltas {
    fn drain(&mut self, catalog: &rows::Catalog, tx: &Transaction<'_>) -> CoreResult<()> {
        catalog.capture(tx, self)
    }

    fn push(&mut self, task: Option<String>, delta: Vec<u8>) -> CoreResult<()> {
        if !delta.is_empty() {
            // Preserve the aggregate bound even when a group drains many times.
            self.size = self.size.saturating_add(delta.len());
            if self.size > log::MAX_DELTA {
                return refuse("invalid_file_state_record");
            }
            self.parts.push((task, delta));
        }
        Ok(())
    }

    fn iter(&self) -> impl Iterator<Item = (Option<&str>, &[u8])> {
        self.parts
            .iter()
            .map(|(task, bytes)| (task.as_deref(), bytes.as_slice()))
    }

    // Only drain at successful, independent body boundaries. A failure of
    // the enclosing transaction rolls back the capture tables as well.
    pub(super) fn capture(&mut self, store: &Store, tx: &Transaction<'_>) -> CoreResult<()> {
        if let Some(state) = &store.file_state {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            self.drain(replica.catalog()?, tx)?;
        }
        Ok(())
    }
}

impl Store {
    /// Read the coordinator's current plan from the committed file generation.
    /// A legacy store has no file generation. Keep one incremental reader per
    /// project and never hold the publication mutex through a log scan.
    pub fn file_plan(&self, task: &str) -> CoreResult<Option<serde_json::Value>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (shared, id) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .and_then(|pos| pos.plan.take())
            .unwrap_or_default();
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let result = reader.read(&self.key.directory(), &id, root, task)?;
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == id && pos.plan.is_none())
        {
            position.plan = Some(reader);
        }
        Ok(Some(result))
    }

    // A format upgrade can change the schema without replacing the inode.
    // The caller holds the shared access lock until its operation ends.
    fn check_legacy_connection(&self, db: &Connection) -> CoreResult<()> {
        if self.mode != super::OpenMode::InspectImmutable
            && db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == VERSION
        {
            return refuse("storage_replaced");
        }
        Ok(())
    }
    pub(super) fn refresh_state(&self, db: &Connection) -> CoreResult<()> {
        if let Some(state) = &self.file_state {
            state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?
                .refresh(db, &self.key.directory())?;
        } else {
            self.check_legacy_connection(db)?;
        }
        Ok(())
    }
    pub(super) fn file_write_guard(
        &self,
        db: &mut Connection,
        nonblocking: bool,
    ) -> CoreResult<Option<AccessLock>> {
        let Some(state) = &self.file_state else {
            self.check_legacy_connection(db)?;
            return Ok(None);
        };
        let guard = AccessLock::acquire(
            &self.key.directory().join(".file-state.lock"),
            false,
            true,
            if nonblocking || state.contended.load(Ordering::Relaxed) {
                Duration::ZERO
            } else {
                self.sqlite_wait.min(Duration::from_secs(2))
            },
        )
        .map_err(|e| {
            if nonblocking && e.code() == "busy" {
                CoreError::Refused("stream_index_busy")
            } else {
                if e.code() == "busy" {
                    state.contended.store(true, Ordering::Relaxed);
                }
                e
            }
        })?;
        state.contended.store(false, Ordering::Relaxed);
        self.refresh_state(db)?;
        Ok(Some(guard))
    }

    pub(super) fn commit_deltas(&self, tx: Transaction<'_>, mut changes: Deltas) -> CoreResult<()> {
        let Some(state) = &self.file_state else {
            return Ok(tx.commit()?);
        };
        let root = self.key.directory();
        let replica = state
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        changes.drain(replica.catalog()?, &tx)?;
        if changes.parts.is_empty() {
            return Ok(tx.commit()?);
        }
        // No deferred constraint may fail after the file commit point.
        if tx.pragma_query_value(None, "defer_foreign_keys", |r| r.get::<_, bool>(0))?
            && tx.prepare("PRAGMA foreign_key_check")?.exists([])?
        {
            return refuse("file_state_foreign_key");
        }
        let mut publication = Publication::begin(&replica.callbacks)?;
        log::publish_routed(
            &root,
            &publication.id,
            &mut publication.cursor,
            changes.iter(),
            || tx.commit().map_err(Into::into),
        )
    }

    /// The caller holds exclusive access and the file write fence. A selector
    /// switch commits deletion even if projection commit or reclamation fails.
    pub(super) fn commit_purge(
        &self,
        tx: Transaction<'_>,
        journals: &[PathBuf],
    ) -> CoreResult<Option<CoreError>> {
        let Some(state) = &self.file_state else {
            tx.commit()?;
            return Ok(super::retention::remove_task_jsonl(self, journals).err());
        };
        let root = self.key.directory();
        let replica = state
            .replica
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        purge::finish(&replica.selector, &root, self.key.root())?;
        // The replacement snapshot includes the entire transaction and checks
        // foreign keys without serializing an intermediate delta.
        replica.catalog()?.discard(&tx)?;
        let mut publication = Publication::begin(&replica.callbacks)?;
        let next = purge::prepare(&root, &publication.id, journals)?;
        let cursor = verify_snapshot_as(&root, &tx, replica.catalog()?, &next)?;
        log::mark_switch(&root, &publication.id)?;
        let changed = replica.selector.execute(
            "UPDATE file_state_marker SET generation=? WHERE singleton=1 AND generation=?",
            (&next, &publication.id),
        )?;
        if changed != 1 {
            return refuse("file_state_changed");
        }
        let projection_error = tx.commit().err().map(CoreError::from);
        if projection_error.is_none() {
            publication.id.clone_from(&next);
            publication.cursor = cursor;
        }
        drop(publication);
        if let Some(position) = replica
            .shared
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            position.id.clone_from(&next);
        }
        let cleanup_error = purge::finish_verified(&replica.selector, &root, &next).err();
        Ok(projection_error.or(cleanup_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{journal::tests::Scratch, migration};

    #[test]
    fn projection_shares_history_without_sqlite_history_tables() -> CoreResult<()> {
        let root = Scratch::new();
        let file = scratch::Scratch::new(&root.0)?;
        let db = scratch_db(&file, true)?;
        let reader = scratch_db(&file, false)?;
        assert!(!db
            .prepare(
                "SELECT 1 FROM sqlite_schema WHERE type IN ('table','index')
                 AND tbl_name IN ('host_transcript','host_updates')",
            )?
            .exists([])?);
        db.execute_batch(
            "INSERT INTO acp_host_sessions VALUES ('s','/',NULL,'{}','{}','[]','now',NULL);
             INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES
               ('s',1,'user_message','owner',NULL,'now'),
               ('s',2,'agent_message','chunk',NULL,'now'),
               ('s',3,'agent_message','reply','a:1','now');
             INSERT INTO host_updates VALUES ('s',1,'{}','now');",
        )?;
        let page: String = reader.query_row(
            "SELECT text FROM host_transcript WHERE session_id='s' AND seq<3 ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(page, "chunk");
        assert!(reader
            .prepare("SELECT 1 FROM host_updates WHERE session_id='s' AND seq=1")?
            .exists([])?);
        Ok(())
    }

    #[test]
    fn history_payload_grows_only_the_private_index_and_is_reclaimed() -> CoreResult<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let root = Scratch::new();
        let file = scratch::Scratch::new(&root.0)?;
        let directory = file.path().parent().unwrap().to_owned();
        let index = directory.join(scratch::HISTORY);
        let db = scratch_db(&file, true)?;
        db.execute_batch(
            "INSERT INTO acp_host_sessions VALUES ('s','/',NULL,'{}','{}','[]','now',NULL);",
        )?;
        let before = fs::metadata(file.path())?.len();
        let row = "x".repeat(4096);
        let tx = db.unchecked_transaction()?;
        for seq in 1..=256 {
            tx.execute(
                "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                 VALUES ('s',?,'agent_message',?,'now')",
                (seq, &row),
            )?;
        }
        tx.commit()?;
        let metadata = fs::metadata(index)?;
        assert_eq!(metadata.permissions().mode() & 0o077, 0);
        // A MiB of text plus the immutable search paths. A second payload
        // copy in either file would exceed these bounds.
        let payload = 256 * row.len() as u64;
        assert!(
            (payload..payload * 2).contains(&metadata.len()),
            "{}",
            metadata.len()
        );
        assert!(fs::metadata(file.path())?.len() <= before + 65536);
        drop(db);
        drop(file);
        assert!(!directory.try_exists()?);
        Ok(())
    }

    #[test]
    fn snapshot_verification_rejects_history_without_a_session() -> CoreResult<()> {
        let root = Scratch::new();
        for insert in [
            "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
             VALUES ('missing',1,'user_message','owner','now')",
            "INSERT INTO host_updates VALUES ('missing',1,'{}','now')",
        ] {
            let db = memory()?;
            db.pragma_update(None, "foreign_keys", false)?;
            db.execute(insert, [])?;
            let catalog = rows::Catalog::load(&db)?;
            let id = uuid::Uuid::new_v4().simple().to_string();
            assert!(matches!(
                verify_snapshot_as(&root.0, &db, &catalog, &id),
                Err(CoreError::Refused("file_state_verification_failed"))
            ));
        }
        Ok(())
    }

    #[test]
    fn mixed_task_images_replay_unique_swaps_and_foreign_keys_atomically() -> CoreResult<()> {
        let open = || -> CoreResult<Connection> {
            let db = Connection::open_in_memory()?;
            db.execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE tasks(id TEXT PRIMARY KEY, label TEXT UNIQUE);
                 CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT,
                     task_id TEXT REFERENCES tasks(id), payload TEXT);
                 CREATE TABLE metadata(version INTEGER);",
            )?;
            Ok(db)
        };
        let root = Scratch::new();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut db = open()?;
        db.execute_batch("INSERT INTO tasks VALUES ('a','left'),('b','right');")?;
        let catalog = rows::Catalog::load(&db)?;
        catalog.install(&db)?;
        let mut writer = log::create(&root.0, &id, &catalog.snapshot(&db)?)?;
        let replica = open()?;
        let mut cursor = log::Cursor::default();
        replay(&replica, &root.0, &id, &mut cursor, &catalog)?;
        let original = catalog.snapshot(&replica)?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "UPDATE tasks SET label='interim' WHERE id='a';
             UPDATE tasks SET label='left' WHERE id='b';
             UPDATE tasks SET label='right' WHERE id='a';
             INSERT INTO runtime_events(task_id,payload) VALUES ('a','alpha-body'),('b','beta-body');
             INSERT INTO metadata VALUES (2);",
        )?;
        let mut deltas = Deltas::default();
        deltas.drain(&catalog, &tx)?;
        assert_eq!(deltas.parts.len(), 3);
        log::publish_routed(&root.0, &id, &mut writer, deltas.iter(), || {
            tx.commit().map_err(Into::into)
        })?;
        let dir = root.0.join("file-state").join(&id);
        let log = std::fs::read_to_string(dir.join("transactions.jsonl"))?;
        assert!(!log.contains("alpha-body") && !log.contains("beta-body"));
        let path = |task: &[u8]| dir.join(format!("task-{}.jsonl", crate::digest(task)));
        let a = std::fs::read_to_string(path(b"a"))?;
        let b = std::fs::read_to_string(path(b"b"))?;
        assert!(a.contains("alpha-body") && !a.contains("beta-body"));
        assert!(b.contains("beta-body") && !b.contains("alpha-body"));
        let prior = cursor.clone();
        std::fs::write(path(b"b"), &b.as_bytes()[1..])?;
        assert_eq!(
            replay(&replica, &root.0, &id, &mut cursor, &catalog)
                .unwrap_err()
                .code(),
            "file_state_log_corrupt"
        );
        assert_eq!(cursor, prior);
        assert_eq!(catalog.snapshot(&replica)?, original);
        std::fs::write(path(b"b"), b)?;
        for (reader, mut at) in [(replica, cursor), (open()?, log::Cursor::default())] {
            replay(&reader, &root.0, &id, &mut at, &catalog)?;
            assert_eq!(at, writer);
            assert_eq!(catalog.snapshot(&reader)?, catalog.snapshot(&db)?);
            assert!(!reader.prepare("PRAGMA foreign_key_check")?.exists([])?);
        }
        Ok(())
    }

    #[test]
    fn mixed_drafts_use_private_segments_before_start() -> CoreResult<()> {
        let mut db = memory()?;
        let catalog = rows::Catalog::load(&db)?;
        catalog.install(&db)?;
        let tx = db.transaction()?;
        tx.execute_batch(
            "INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
             INSERT INTO workspace_tasks(task_id,project_id,description,created_at)
                VALUES ('draft','p','private-description','now');
             INSERT INTO workspace_task_options VALUES ('draft','{\"title\":\"private-title\"}');",
        )?;
        let mut deltas = Deltas::default();
        deltas.drain(&catalog, &tx)?;
        assert_eq!(deltas.parts.len(), 2);
        let mut parts = deltas.iter();
        let (None, shared) = parts.next().unwrap() else {
            panic!()
        };
        assert!(!std::str::from_utf8(shared).unwrap().contains("private-"));
        let (Some("workspace-draft:draft"), draft) = parts.next().unwrap() else {
            panic!()
        };
        let draft = std::str::from_utf8(draft).unwrap();
        assert!(draft.contains("private-description") && draft.contains("private-title"));
        assert!(draft.contains("workspace_task_options_hot"));
        tx.rollback()?;
        assert!(catalog.take(&db)?.is_empty());
        Ok(())
    }

    #[test]
    fn grouped_task_publication_rolls_back_hot_and_cold_replay_on_last_segment_error(
    ) -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = memory()?;
        let catalog = rows::Catalog::load(&db)?;
        catalog.install(&db)?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut writer = log::create(&root.0, &id, &catalog.snapshot(&db)?)?;
        let before = writer.clone();
        let tx = db.transaction()?;
        let mut deltas = Deltas::default();
        for task in ["first-task", "other-task", "first-task"] {
            tx.execute(
                "INSERT INTO tasks VALUES (?, '/fixture', 'now') ON CONFLICT(id) DO UPDATE SET created_at='later'",
                [task],
            )?;
            deltas.drain(&catalog, &tx)?;
            assert_eq!(deltas.parts.last().unwrap().0.as_deref(), Some(task));
        }
        log::publish_routed(&root.0, &id, &mut writer, deltas.iter(), || {
            tx.commit().map_err(Into::into)
        })?;
        let dir = root.0.join("file-state").join(&id);
        let log = std::fs::read_to_string(dir.join("transactions.jsonl"))?;
        assert!(!log.contains("first-task") && !log.contains("other-task"));
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy().starts_with("task-") {
                paths.push(entry.path());
            }
        }
        assert_eq!(paths.len(), 2);
        let path = paths
            .iter()
            .find(|p| std::fs::read_to_string(p).unwrap().lines().count() == 2)
            .unwrap();
        let bytes = std::fs::read(path)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_len(bytes.len() as u64 - 1)?;
        let replica = memory()?;
        for mut cursor in [before, log::Cursor::default()] {
            let prior = cursor.clone();
            assert_eq!(
                replay(&replica, &root.0, &id, &mut cursor, &catalog)
                    .unwrap_err()
                    .code(),
                "file_state_log_corrupt"
            );
            assert_eq!(cursor, prior);
            assert!(!replica.prepare("SELECT 1 FROM tasks")?.exists([])?);
        }
        std::fs::write(path, bytes)?;
        let mut cursor = log::Cursor::default();
        replay(&replica, &root.0, &id, &mut cursor, &catalog)?;
        assert_eq!(cursor, writer);
        assert_eq!(
            log::measure(&replica, &catalog)?,
            log::measure(&db, &catalog)?
        );
        Ok(())
    }

    #[test]
    fn readers_keep_the_wal_snapshot_during_publication_and_reconcile_failed_commit(
    ) -> CoreResult<()> {
        let root = Scratch::new();
        let path = root.0.join("cortex.sqlite3");
        drop(migration::create(&path)?);
        let mut disk = Connection::open(&path)?;
        disk.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let tx = disk.transaction()?;
        schema::install(&tx)?;
        tx.commit()?;
        migrate(&mut disk, &root.0)?;
        let count = |db: &Connection| {
            db.query_row("SELECT count(*) FROM tasks", [], |r| r.get::<_, i64>(0))
        };
        {
            let (mut writer, state) = open(disk, &path, false)?;
            let replica = state.replica.lock().unwrap();
            let (reader, lane) = open(Connection::open(&path)?, &path, true)?;
            let lane = lane.replica.lock().unwrap();
            {
                // A cold callback reader can hold its replay lock for the
                // entire log. Direct file readers on another lane stay live.
                let _replay = replica.callbacks.lock().unwrap();
                assert!(lane.shared.try_lock().is_ok());
                assert!(lane.callbacks.try_lock().is_err());
            }
            for (index, task) in ["a", "b"].into_iter().enumerate() {
                let tx = writer.transaction()?;
                tx.execute("INSERT INTO tasks VALUES (?, '/fixture', 'now')", [task])?;
                let (_, delta) = replica.catalog()?.take_routed(&tx)?;
                let mut publication = Publication::begin(&replica.callbacks)?;
                assert!(replica.callbacks.try_lock().is_ok());
                assert!(matches!(
                    Publication::begin(&replica.callbacks),
                    Err(CoreError::Refused("busy"))
                ));
                // First publish a legacy inline delta, then a routed one.
                let result = log::publish_routed(
                    &root.0,
                    &publication.id,
                    &mut publication.cursor,
                    [((index != 0).then_some(task), delta.as_slice())],
                    || {
                        // The synced head is already visible. Neither a refresh nor
                        // a fresh connection may try to replay into the writer.
                        lane.refresh(&reader, &root.0)?;
                        assert_eq!(count(&reader)?, index as i64);
                        let (fresh, _state) = open(Connection::open(&path)?, &path, true)?;
                        assert_eq!(count(&fresh)?, index as i64);
                        if index != 0 {
                            tx.rollback()?;
                            return refuse("projection_commit_failed");
                        }
                        tx.commit()?;
                        Ok(())
                    },
                );
                drop(publication);
                if index == 0 {
                    result?;
                } else {
                    assert_eq!(result.unwrap_err().code(), "projection_commit_failed");
                }
                lane.refresh(&reader, &root.0)?;
                assert_eq!(count(&reader)?, index as i64 + 1);
            }
        }
        let (cold, _state) = open(Connection::open(&path)?, &path, true)?;
        assert_eq!(count(&cold)?, 2);
        Ok(())
    }
}
