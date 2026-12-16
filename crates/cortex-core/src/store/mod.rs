//! Reusable blocking connections for one logical project and channel.
mod commit_signal;
mod file_state;
pub(crate) mod history_files;
pub use file_state::rows::questions::ConsultationWait;
pub use commit_signal::CommitSignal;
pub use file_state::database_path;
pub(crate) use file_state::rows::board::FileBoardRows;
pub(crate) use file_state::rows::history_metadata::HistoryMetadata;
pub(crate) use file_state::rows::history_read::{FileHistory, HistorySource};
pub use file_state::rows::events::RuntimeRouteEvent;
pub use file_state::rows::command_policy::CommandPolicyWatch;
pub use file_state::rows::commands::FileRecordedExit;
pub use file_state::rows::permissions::PermissionReceipt;
pub use file_state::rows::receipt_write::{CommandObservationEvent, ExitedReceipt};
pub use file_state::rows::usage::CommittedUsage;
mod diagnostic;
pub use diagnostic::StorageDiagnostic;
pub mod documents;
pub mod executor;
pub mod journal;
mod location;
pub mod telemetry;
pub use location::StoreRoot;
pub mod administration;
mod compaction;
pub mod fact_memory;
pub mod locks;
pub mod migration;
pub(crate) mod open_commands;
mod outbox;
pub mod owner_commands;
pub mod owner_file_leases;
pub mod publication;
mod retention;
pub mod routing_history;
pub use compaction::{CompactionBudget, CompactionReport, StorageUsage, RECLAIM_PAGES_PER_PASS};
pub(crate) use retention::quiet as require_quiet_workspace_task;
pub use retention::{expired_closed_archive, UnboundReport, UNBOUND_BATCH};
pub mod schema;
pub use outbox::append_tx as append_public_tx;
mod project;
use crate::{error::refuse, CoreError, CoreResult};
use locks::AccessLock;
pub use project::{ProjectKey, StoreChannel};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::{sync::Mutex, time::Duration};

/// The store directory keeps itself out of the project's Git status with its own
/// `.gitignore` of `*`, which also ignores itself, in either channel: the project's
/// tracked `.gitignore` and `.git/info/exclude` are never changed. Written only when
/// absent and never through a link; a file already there is left exactly as it is.
fn ignore_in_git(directory: &std::path::Path) -> CoreResult<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let path = directory.join(".gitignore");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(b"*\n")?;
            file.sync_all()?;
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}
/// The longest a waiting read ([`Store::open_waiting`]) queues behind an exclusive access lock.
pub const READ_ACCESS_WAIT: Duration = Duration::from_secs(600);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenMode {
    Initialize,
    RuntimeValidate,
    InspectImmutable,
    /// Live WAL reader. Never initializes, migrates, installs hooks or writes domain data.
    LiveReadOnly,
}
struct OpenedSelector {
    key: ProjectKey,
    lock: AccessLock,
    db: Connection,
    version: i64,
    relocated: bool,
}

pub struct Store {
    key: ProjectKey,
    mode: OpenMode,
    connection: Mutex<Option<Connection>>,
    owner_gate: std::sync::OnceLock<std::sync::Arc<executor::admission::Gate>>,
    file_state: Option<file_state::State>,
    inspection: Option<AccessLock>,
    // Fences offline replacement while a reusable connection is alive.
    _connection_guard: Option<AccessLock>,
    identity: (u64, u64),
    access_wait: Duration,
    sqlite_wait: Duration,
    /// True while the connection is at `synchronous=NORMAL` (see [`Store::write_relaxed`]).
    /// Changed only while holding `connection`.
    relaxed: std::sync::atomic::AtomicBool,
    /// A reader-pool connection: every write is refused (`storage_read_lane`).
    read_lane: bool,
}
struct CallbackConnection<'a>(std::sync::MutexGuard<'a, Option<Connection>>);
impl std::ops::Deref for CallbackConnection<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.0.as_ref().expect("initialized connection")
    }
}
impl std::ops::DerefMut for CallbackConnection<'_> {
    fn deref_mut(&mut self) -> &mut Connection {
        self.0.as_mut().expect("initialized connection")
    }
}
impl Store {
    fn callback_db(&self) -> CoreResult<CallbackConnection<'_>> {
        let mut slot = self
            .connection
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        if slot.is_none() {
            let state = self
                .file_state
                .as_ref()
                .ok_or(CoreError::Refused("storage_unavailable"))?;
            let read_only = matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            );
            let mut db = state.callback_connection(&self.key.database(), read_only)?;
            schema::validate_project(
                &db,
                self.key
                    .root()
                    .to_str()
                    .ok_or(CoreError::Refused("invalid_project"))?,
            )?;
            if read_only {
                db.pragma_update(None, "query_only", "ON")?;
            } else {
                outbox::install(&mut db)?;
            }
            if let Some(gate) = self.owner_gate.get() {
                gate.install_sql(&db)?;
            }
            *slot = Some(db);
        }
        Ok(CallbackConnection(slot))
    }
    pub fn open(key: ProjectKey, mode: OpenMode) -> CoreResult<Self> {
        Self::open_with_wait(key, mode, Duration::from_secs(2), Duration::from_secs(15))
    }

    /// Open for a read the owner is waiting on. When the exclusive access lock is held
    /// (this service migrating or initializing the store, or another bounded exclusive
    /// operation), the open and every later `read` wait for it with a growing back-off
    /// instead of refusing `busy` after two seconds. Only a holder that outlasts
    /// [`READ_ACCESS_WAIT`] still yields `busy`, which clients show as a waiting state.
    pub fn open_waiting(key: ProjectKey, mode: OpenMode) -> CoreResult<Self> {
        Self::open_with_wait(key, mode, READ_ACCESS_WAIT, Duration::from_secs(15))
    }

    /// A scheduled deletion must not queue behind a busy store.
    pub fn open_for_workspace_retention(key: ProjectKey) -> CoreResult<Self> {
        Self::open_with_wait(
            key,
            OpenMode::RuntimeValidate,
            Duration::ZERO,
            Duration::ZERO,
        )
    }

    /// Enumerate reference evidence without contending with active writers.
    pub fn read_for_workspace_retention(key: ProjectKey) -> CoreResult<Self> {
        Self::open_with_wait(key, OpenMode::LiveReadOnly, Duration::ZERO, Duration::ZERO)
    }

    fn open_with_wait(
        key: ProjectKey,
        mode: OpenMode,
        access_wait: Duration,
        sqlite_wait: Duration,
    ) -> CoreResult<Self> {
        Self::open_checked(key, mode, access_wait, sqlite_wait, None, false)
            .map(|store| store.expect("ordinary store open does not probe ACP sessions"))
    }

    /// Display-only ACP history open. Returns no handle only if a format-11
    /// store contains the exact Rust session, so the caller may enter normal
    /// fenced initialization. Legacy and unknown sessions cannot opt in.
    pub fn open_acp_history(key: ProjectKey, session: &str) -> CoreResult<Option<Self>> {
        Self::open_checked(
            key,
            OpenMode::LiveReadOnly,
            Duration::from_secs(2),
            Duration::from_secs(15),
            Some(session),
            false,
        )
    }

    fn open_selector(
        key: ProjectKey,
        mode: OpenMode,
        access_wait: Duration,
        sqlite_wait: Duration,
    ) -> CoreResult<OpenedSelector> {
        let location::Resolution {
            key,
            _anchor: location_guard,
            binding,
        } = location::resolve_open(key, mode, access_wait)?;
        let initialize = mode == OpenMode::Initialize;
        let create = initialize && binding.is_none();
        let directory = key.directory();
        let release = key.channel() == StoreChannel::Release;
        if release {
            // Report a legacy-only project before creating any canonical files.
            // Stat the pathname; opening a plain descriptor could drop SQLite's locks.
            let unstarted = match locks::private_directory(&directory, false) {
                Ok(()) => match key.database().symlink_metadata() {
                    Ok(m) if m.is_file() && m.len() == 0 => {
                        key.validate_sidecars()?;
                        true
                    }
                    Ok(_) => false,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                    Err(e) => return Err(e.into()),
                },
                Err(CoreError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(e) => return Err(e),
            };
            if unstarted && key.has_legacy_storage()? {
                return refuse("legacy_storage_root_detected");
            }
        }
        locks::private_directory(&directory, create)?;
        let inspection = mode == OpenMode::InspectImmutable;
        let read_only = inspection || mode == OpenMode::LiveReadOnly;
        let lock = match location_guard {
            Some(guard) => guard,
            None => AccessLock::acquire(
                &directory.join(".access.lock"),
                create,
                initialize || inspection,
                if initialize {
                    Duration::ZERO
                } else {
                    access_wait
                },
            )?,
        };
        if create {
            locks::create_private_database(&key.database())?;
        }
        key.validate_sidecars()?;
        if inspection {
            let wal = key.directory().join("cortex.sqlite3-wal");
            if wal.try_exists()? && wal.metadata()?.len() > 0 {
                return refuse("storage_inspection_requires_checkpoint");
            }
        }
        let db = if inspection {
            // URI escaping prevents project names containing ?/#/% from changing flags.
            let bytes = key.database().as_os_str().as_encoded_bytes().to_vec();
            let uri = format!(
                "file:{}?mode=ro&immutable=1",
                bytes
                    .iter()
                    .map(|b| format!("%{b:02X}"))
                    .collect::<String>()
            );
            Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
            )?
        } else if read_only {
            Connection::open_with_flags(
                key.database(),
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        } else {
            Connection::open_with_flags(
                key.database(),
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?
        };
        db.busy_timeout(sqlite_wait)?;
        // Recognize a schema-free SQLite container for the release diagnostic
        // even on a read-only open; that mode still cannot initialize it.
        let version = schema::validate_header(&db, initialize || release)?;
        if let Some(binding) = binding.as_ref() {
            location::check_binding(&db, binding)?;
        }
        if version == 0 {
            if release && key.has_legacy_storage()? {
                return refuse("legacy_storage_root_detected");
            }
            if !initialize {
                return refuse("unsupported_storage");
            }
        }
        let has_tasks = schema::validate_project_has_tasks(
            &db,
            key.root()
                .to_str()
                .ok_or(CoreError::Refused("invalid_project"))?,
        )?;
        if (version == schema::FORMAT || version == schema::DURABLE) && release && !has_tasks {
            // A previously opened but still empty store must not hide the old
            // project. A populated canonical store takes precedence over the
            // old root, even if that root is unreadable.
            let legacy = key.has_legacy_storage();
            if !matches!(legacy, Ok(false)) {
                let snapshot = db.unchecked_transaction()?;
                let empty = schema::is_empty_store(&snapshot)?;
                snapshot.commit()?;
                if empty && legacy? {
                    return refuse("legacy_storage_root_detected");
                }
            }
        }
        Ok(OpenedSelector {
            key,
            lock,
            db,
            version,
            relocated: binding.is_some(),
        })
    }

    fn open_checked(
        key: ProjectKey,
        mode: OpenMode,
        access_wait: Duration,
        sqlite_wait: Duration,
        acp_session: Option<&str>,
        activate_files: bool,
    ) -> CoreResult<Option<Self>> {
        let OpenedSelector {
            key,
            lock,
            mut db,
            version,
            relocated,
        } = Self::open_selector(key, mode, access_wait, sqlite_wait)?;
        let directory = key.directory();
        let initialize = mode == OpenMode::Initialize;
        let inspection = mode == OpenMode::InspectImmutable;
        let read_only = inspection || mode == OpenMode::LiveReadOnly;
        if version == 11 && !initialize {
            if let Some(session) = acp_session {
                let has_sessions: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='acp_host_sessions')",
                    [],
                    |r| r.get(0),
                )?;
                if has_sessions && db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM acp_host_sessions WHERE session_id=? AND project_root=?
                     AND json_extract(client_info,'$.name')='cortex-rust-acp')",
                    (session, key.root().to_str()),
                    |r| r.get::<_, bool>(0),
                )? {
                    return Ok(None);
                }
            }
            return refuse("legacy_storage_migration_required");
        }
        let connection_guard = if read_only {
            None
        } else {
            Some(AccessLock::acquire(
                &key.directory().join(".connections.lock"),
                true,
                version == 11,
                Duration::ZERO,
            )?)
        };
        db.pragma_update(None, "foreign_keys", "ON")?;
        db.pragma_update(None, "synchronous", "FULL")?;
        if version == 11 {
            migration::upgrade11(&mut db, &key.directory())?;
            connection_guard.as_ref().unwrap().downgrade()?;
        }
        // Format 13 is retired: an initializing open resumes any pending
        // cutover or purge, then replays the log once into a durable format-14
        // database. No disposable SQL projection is ever built again.
        let mut version = version;
        if version == file_state::VERSION {
            if !initialize {
                return refuse("legacy_storage_migration_required");
            }
            let guard = connection_guard
                .as_ref()
                .ok_or(CoreError::Refused("inspection_read_only"))?;
            guard.upgrade()?;
            if file_state::cleanup_pending(&directory)? {
                file_state::finish_cleanup(&db, &directory, key.root())?;
            }
            if file_state::purge_pending(&directory)? {
                file_state::finish_purge(&db, &directory, key.root())?;
            }
            file_state::upgrade_durable(
                db,
                &directory,
                key.root()
                    .to_str()
                    .ok_or(CoreError::Refused("invalid_project"))?,
            )?;
            db = Connection::open_with_flags(
                key.database(),
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            db.busy_timeout(sqlite_wait)?;
            db.pragma_update(None, "foreign_keys", "ON")?;
            db.pragma_update(None, "synchronous", "FULL")?;
            version = schema::validate_header(&db, true)?;
            if version != schema::DURABLE {
                return refuse("unsupported_storage");
            }
            guard.downgrade()?;
        }
        if version == schema::DURABLE {
            history_files::attach(&mut db, &directory, !read_only)?;
        }
        if initialize {
            // A database created now returns freed pages to the file incrementally. SQLite only
            // honours this before the first table exists; an existing store keeps its mode.
            if version == 0 {
                db.pragma_update(None, "auto_vacuum", 2)?;
            }
            db.pragma_update(None, "journal_mode", "WAL")?;
            // A format-11 upgrade already installed and validated the schema.
            if version != 11 {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                schema::install(&tx)?;
                tx.commit()?;
            }
            if version != schema::DURABLE {
                let guard = connection_guard
                    .as_ref()
                    .ok_or(CoreError::Refused("inspection_read_only"))?;
                guard.upgrade()?;
                file_state::convert_legacy(&mut db, &directory)?;
                guard.downgrade()?;
                version = schema::DURABLE;
                history_files::attach(&mut db, &directory, !read_only)?;
            }
            // Planner statistics for the read indexes: SQLite's own open-time `optimize`, which analyzes
            // a table only if it was never analyzed or has grown many times over since, each pass
            // sampling a bounded number of rows (`analysis_limit`), so its cost does not grow with the store.
            // It runs under this open's exclusive `.access.lock`, in SQLite's own transaction.
            db.execute_batch("PRAGMA analysis_limit=1000; PRAGMA optimize=0x10002;")?;
        }
        let _ = (version, activate_files);
        schema::validate_groups(&db)?;
        if read_only {
            db.pragma_update(None, "query_only", "ON")?;
        } else {
            outbox::install(&mut db)?;
        }
        let (db, file_state): (Option<Connection>, Option<file_state::State>) = (Some(db), None);
        if initialize {
            locks::open_private(&key.directory().join(".publication.lock"), true, false)?;
            ignore_in_git(&key.directory())?;
            if relocated {
                administration::record_open(&directory)?;
            }
        }
        use std::os::unix::fs::MetadataExt;
        let metadata = key.database().symlink_metadata()?;
        Ok(Some(Self {
            identity: (metadata.dev(), metadata.ino()),
            access_wait,
            sqlite_wait,
            key,
            mode,
            connection: Mutex::new(db),
            owner_gate: Default::default(),
            file_state,
            inspection: if inspection { Some(lock) } else { None },
            _connection_guard: connection_guard,
            relaxed: std::sync::atomic::AtomicBool::new(false),
            read_lane: false,
        }))
    }
    /// Make this a reader-pool store: reads only; any write refuses `storage_read_lane`.
    pub(crate) fn read_lane(mut self) -> Self {
        self.read_lane = true;
        self
    }
    pub fn key(&self) -> &ProjectKey {
        &self.key
    }

    pub(crate) fn same_database(&self, other: &Self) -> bool {
        self.identity == other.identity && self.key.database() == other.key.database()
    }

    /// Validate an active reader against the current checkout marker and
    /// project rows without replaying the complete log into a new connection.
    pub fn validate_live_binding(&self, key: ProjectKey) -> CoreResult<()> {
        self.read_live_bound(key, |_| Ok(()))
    }

    pub(crate) fn live_location(&self, key: ProjectKey) -> CoreResult<ProjectKey> {
        let current = location::resolve(key, OpenMode::LiveReadOnly, READ_ACCESS_WAIT)?;
        if current.root() != self.key.root()
            || current.database() != self.key.database()
            || current.channel() != self.key.channel()
        {
            return refuse("project_storage_mismatch");
        }
        locks::private_directory(&current.directory(), false)?;
        Ok(current)
    }

    /// Check the checkout and serve its query from the same refreshed snapshot.
    pub fn read_live_bound<T>(
        &self,
        key: ProjectKey,
        body: impl FnOnce(&Connection) -> CoreResult<T>,
    ) -> CoreResult<T> {
        let current = self.live_location(key)?;
        let root = current
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        self.read(|db| {
            schema::validate_project(db, root)?;
            body(db)
        })
    }

    /// Bind a verified checkout to this logical store in the same transaction
    /// that first records a task there. Never take the checkout from a command.
    pub fn bind_task_checkout(&self, tx: &rusqlite::Transaction<'_>) -> CoreResult<()> {
        let key = self.key();
        if key.checkout_root() == key.root() {
            return Ok(());
        }
        let checkout = key
            .checkout_root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let logical = key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let observed = ProjectKey::new(checkout, key.channel())?;
        if observed.root() != key.root() {
            return refuse("project_storage_mismatch");
        }
        tx.execute(
            "INSERT INTO workspace_checkout_roots (checkout_root,logical_root)
             VALUES (?,?) ON CONFLICT(checkout_root) DO NOTHING",
            (checkout, logical),
        )?;
        let bound: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_checkout_roots
             WHERE checkout_root=? AND logical_root=?)",
            (checkout, logical),
            |r| r.get(0),
        )?;
        if !bound {
            return refuse("project_storage_mismatch");
        }
        Ok(())
    }
    fn access(&self) -> CoreResult<Option<AccessLock>> {
        let lock = if self.inspection.is_some() {
            None
        } else {
            Some(AccessLock::acquire(
                &self.key.directory().join(".access.lock"),
                false,
                false,
                self.access_wait,
            )?)
        };
        self.key.validate_sidecars()?;
        use std::os::unix::fs::MetadataExt;
        let metadata = self.key.database().symlink_metadata()?;
        if (metadata.dev(), metadata.ino()) != self.identity {
            return refuse("storage_replaced");
        }
        Ok(lock)
    }
    /// Query-only snapshot on the process-lifetime connection.
    pub fn read<T>(&self, body: impl FnOnce(&Connection) -> CoreResult<T>) -> CoreResult<T> {
        self.read_transaction(|tx| body(tx))
    }

    pub fn read_transaction<T>(
        &self,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        let _lock = self.access()?;
        let db = self.callback_db()?;
        self.refresh_state(&db)?;
        db.pragma_update(None, "query_only", "ON")?;
        let result = (|| {
            // Start timing before BEGIN: SQLite may wait on the writer here.
            let started = std::time::Instant::now();
            let tx = db.unchecked_transaction()?;
            let _history = journal::ReadScope::start();
            let value = body(&tx);
            telemetry::sqlite(true, started.elapsed());
            let value = value?;
            let started = std::time::Instant::now();
            let committed = tx.commit();
            telemetry::commit(true, started.elapsed());
            committed?;
            Ok(value)
        })();
        // Restore the reusable connection even if BEGIN/body/COMMIT failed.
        let restore = if !matches!(
            self.mode,
            OpenMode::InspectImmutable | OpenMode::LiveReadOnly
        ) {
            db.pragma_update(None, "query_only", "OFF")
        } else {
            Ok(())
        };
        match result {
            Err(error) => Err(error),
            Ok(value) => {
                restore?;
                Ok(value)
            }
        }
    }
    /// FIRST table-touching statement is BEGIN IMMEDIATE. Drop rolls back on any error/panic.
    /// Never wait for a process, engine or user inside body. A bounded filesystem
    /// publish that participates in a final write fence may run here; rollback
    /// cannot undo it. The body is never replayed here.
    /// Every such commit uses `synchronous=FULL`: it returns only once it is durable.
    pub fn write<T>(&self, body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>) -> CoreResult<T> {
        self.write_with(true, body)
    }
    /// [`Self::write`] committed with `synchronous=NORMAL`: in WAL mode the commit does
    /// not wait for an fsync of the log. A power failure (never a process crash) may lose
    /// the newest such commits; the database stays consistent, and the next FULL commit
    /// makes every earlier one durable with its own. Only for display/progress rows that
    /// no authority, lifecycle, result, receipt or owner action depends on (see
    /// `docs/project/storage.md#commit-durability`).
    pub fn write_relaxed<T>(
        &self,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.write_with(false, body)
    }

    fn write_with<T>(
        &self,
        durable: bool,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<T>,
    ) -> CoreResult<T> {
        self.write_tracked(durable, |tx| {
            let before = tx.total_changes();
            let value = body(tx)?;
            Ok((value, tx.total_changes() != before))
        })
    }

    /// The executor supplies its own change tracking because SQLite's lifetime
    /// row counter includes changes subsequently undone by a savepoint rollback.
    fn write_tracked<T>(
        &self,
        durable: bool,
        body: impl FnOnce(&Transaction<'_>) -> CoreResult<(T, bool)>,
    ) -> CoreResult<T> {
        self.write_tracked_inner(durable, false, |tx, _| body(tx))
    }

    fn write_tracked_inner<T>(
        &self,
        durable: bool,
        try_begin: bool,
        body: impl FnOnce(&Transaction<'_>, &mut file_state::Deltas) -> CoreResult<(T, bool)>,
    ) -> CoreResult<T> {
        use std::sync::atomic::Ordering;
        if matches!(
            self.mode,
            OpenMode::InspectImmutable | OpenMode::LiveReadOnly
        ) {
            return refuse("inspection_read_only");
        }
        if self.read_lane {
            return refuse("storage_read_lane");
        }
        let _lock = self.access()?;
        let mut db = self.callback_db()?;
        let _writer = self.file_write_guard(&mut db, try_begin)?;
        // The level is a connection setting, changed outside any transaction. A FULL
        // write never starts while the connection is still relaxed.
        if self.file_state.is_none() && self.relaxed.load(Ordering::SeqCst) == durable {
            db.pragma_update(None, "synchronous", if durable { "FULL" } else { "NORMAL" })?;
            self.relaxed.store(!durable, Ordering::SeqCst);
        }
        let result = (|| -> CoreResult<_> {
            // BEGIN IMMEDIATE can block on another connection; include that wait
            // in the operation telemetry rather than timing only the callback.
            let started = std::time::Instant::now();
            if try_begin {
                db.busy_timeout(Duration::ZERO)?;
            }
            let tx = match db.transaction_with_behavior(TransactionBehavior::Immediate) {
                Err(e)
                    if try_begin
                        && e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) =>
                {
                    return refuse("stream_index_busy");
                }
                other => other?,
            };
            #[cfg(feature = "test-observations")]
            let marks = crate::test_observations::before_write(&self.key, &tx);
            let batch = journal::Batch::start(self.key.directory());
            let mut deltas = file_state::Deltas::default();
            let result = body(&tx, &mut deltas);
            telemetry::sqlite(false, started.elapsed());
            let (value, changed) = result?;
            batch.flush()?;
            #[cfg(feature = "test-observations")]
            let observation = marks.map(|before| before.finish(&tx));
            let started = std::time::Instant::now();
            let committed = self.commit_deltas(tx, deltas);
            telemetry::commit(false, started.elapsed());
            committed?;
            #[cfg(feature = "test-observations")]
            if let Some(observation) = observation {
                crate::test_observations::committed(observation, std::time::Instant::now());
            }
            Ok((value, changed))
        })();
        if try_begin {
            db.busy_timeout(self.sqlite_wait)?;
        }
        if self.file_state.is_none()
            && !durable
            && db.pragma_update(None, "synchronous", "FULL").is_ok()
        {
            self.relaxed.store(false, Ordering::SeqCst);
        }
        drop(db);
        drop(_lock);
        let (value, changed) = result?;
        if changed {
            self.key.notify_committed();
        }
        Ok(value)
    }
}
