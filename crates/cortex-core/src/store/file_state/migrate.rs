//! One-way format-12 cutover. The committed SQLite marker is the only
//! authority for selecting a generation. A crash before commit can leave a
//! private backup and unreachable files, but SQLite still owns all the rows.
use super::{log, rows, verify_snapshot_as};
use crate::{
    error::refuse,
    store::{journal, locks, migration, schema},
    CoreError, CoreResult,
};
use rusqlite::{
    backup::{Backup, StepResult},
    config::DbConfig::{SQLITE_DBCONFIG_ENABLE_FKEY, SQLITE_DBCONFIG_ENABLE_TRIGGER},
    Connection, OpenFlags, TransactionBehavior,
};
use std::{
    ffi::CString,
    fs,
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

impl super::State {
    pub(in crate::store) fn enable_slots(&mut self, root: &Path) -> CoreResult<()> {
        let replica = self
            .replica
            .get_mut()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        log::enable_slots(root, &super::generation(&replica.selector)?)
    }
}

fn present(path: &Path) -> CoreResult<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

const BACKUP_STAGE: &str = ".format12-backup.pending";
const CUTOVER_PENDING: &str = ".format13-cutover.pending";
const CUTOVER_STAGE: &str = ".format13-cutover.init";

pub(in crate::store) fn cleanup_pending(root: &Path) -> CoreResult<bool> {
    Ok(pending_generation(root)?.is_some())
}

fn pending_generation(root: &Path) -> CoreResult<Option<String>> {
    let marker = root.join(CUTOVER_PENDING);
    if !present(&marker)? {
        return Ok(None);
    }
    locks::regular(&marker)?;
    let mut id = String::new();
    locks::open_private(&marker, false, true)?
        .take(33)
        .read_to_string(&mut id)?;
    if id.len() != 32
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return refuse("unsafe_storage");
    }
    Ok(Some(id))
}

// The caller holds both exclusive fences and the SQLite marker is committed.
pub(in crate::store) fn finish_cleanup(db: &Connection, root: &Path) -> CoreResult<()> {
    // Reclaim pages freed before secure_delete was enabled. Let SQLite
    // truncate its WAL, keeping live sidecars under SQLite's control.
    db.execute_batch("VACUUM;")?;
    let busy: i64 = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
    if busy != 0 {
        return refuse("busy");
    }
    fs::remove_file(root.join(CUTOVER_PENDING))?;
    locks::sync_directory(root)
}

fn prepare_generation(root: &Path) -> CoreResult<String> {
    if let Some(id) = pending_generation(root)? {
        // A validated format-12 transaction has no selected generation.
        // Reclaim only the generation owned by this marker.
        log::remove(root, &id)?;
        return Ok(id);
    }
    let stage = root.join(CUTOVER_STAGE);
    if present(&stage)? {
        locks::regular(&stage)?;
        fs::remove_file(&stage)?;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let base = root.join("file-state");
    for name in [id.clone(), format!(".{id}.init"), format!(".{id}.retired")] {
        if present(&base.join(name))? {
            return refuse("file_state_generation_exists");
        }
    }
    let mut file = migration::create(&stage)?;
    file.write_all(id.as_bytes())?;
    file.sync_all()?;
    publish_new(&stage, &root.join(CUTOVER_PENDING))?;
    locks::sync_directory(root)?;
    Ok(id)
}

fn clear_stage(dir: &Path) -> CoreResult<()> {
    let mut changed = false;
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let path = dir.join(format!("{BACKUP_STAGE}{suffix}"));
        if present(&path)? {
            locks::regular(&path)?;
            fs::remove_file(path)?;
            changed = true;
        }
    }
    if changed {
        locks::sync_directory(dir)?;
    }
    Ok(())
}

pub(super) fn publish_new(stage: &Path, path: &Path) -> CoreResult<()> {
    let c_path = |path: &Path| {
        CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| CoreError::Refused("unsafe_storage"))
    };
    let stage = c_path(stage)?;
    let path = c_path(path)?;
    // Both C strings live through the call.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            stage.as_ptr(),
            libc::AT_FDCWD,
            path.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } != 0
    {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

fn standalone(path: &Path) -> CoreResult<bool> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        if present(Path::new(&sidecar))? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn legacy_backup(dir: &Path, size: u64, digest: &str) -> CoreResult<Option<PathBuf>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let legacy = name.to_str().and_then(|name| {
            name.strip_prefix("cortex.sqlite3.format12-")?
                .strip_suffix(".bak")
        });
        if !legacy.is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            || !entry.file_type()?.is_file()
            || entry.metadata()?.len() != size
        {
            continue;
        }
        let path = entry.path();
        if standalone(&path)? && migration::digest(&path).is_ok_and(|hash| hash == digest) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn backup(
    db: &Connection,
    root: &Path,
    tables: &[String],
) -> CoreResult<Option<(PathBuf, String)>> {
    let snapshot = db.unchecked_transaction()?;
    let dir = root.join(".migration-backups");
    if present(&dir)? {
        locks::private_directory(&dir, false)?;
        clear_stage(&dir)?;
    }
    if !has_data(&snapshot, tables)? {
        return Ok(None);
    }
    locks::private_directory(&dir, true)?;
    let stage = dir.join(BACKUP_STAGE);
    drop(migration::create(&stage)?);
    let copied = (|| {
        let mut copy = Connection::open_with_flags(
            &stage,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // SQLite's read snapshot includes committed WAL pages. A fixed staging
        // name bounds temporary disk use even across interrupted attempts.
        if !matches!(
            Backup::new(&snapshot, &mut copy)?.step(-1)?,
            StepResult::Done
        ) {
            return refuse("busy");
        }
        migration::verify(&copy, 12)?;
        schema::validate_installed(&copy)?;
        copy.close().map_err(|(_, error)| error)?;
        if !standalone(&stage)? {
            return refuse("migration_backup_invalid");
        }
        let digest = migration::digest(&stage)?;
        let mut path = dir.join(format!("cortex.sqlite3.format12-{digest}.bak"));
        // The freshly verified file is the reference for reuse. Never trust a
        // path or digest from a failed attempt without comparing its content.
        if present(&path)? {
            if !standalone(&path)? || migration::digest(&path)? != digest {
                return refuse("migration_backup_invalid");
            }
        } else if let Some(legacy) = legacy_backup(&dir, stage.metadata()?.len(), &digest)? {
            path = legacy;
        } else {
            locks::open_private(&stage, false, true)?.sync_all()?;
            publish_new(&stage, &path)?;
        }
        locks::open_private(&path, false, true)?.sync_all()?;
        Ok((path, digest))
    })();
    clear_stage(&dir)?;
    let saved = copied?;
    locks::sync_directory(&dir)?;
    locks::sync_directory(root)?;
    snapshot.commit()?;
    Ok(Some(saved))
}

fn has_data(db: &Connection, tables: &[String]) -> CoreResult<bool> {
    for table in tables {
        let sql = format!("SELECT 1 FROM main.{} LIMIT 1", rows::quote(table));
        if db.prepare(&sql)?.exists([])? {
            return Ok(true);
        }
    }
    // A deleted last row can still have an AUTOINCREMENT high-water mark.
    Ok(db
        .prepare("SELECT 1 FROM sqlite_sequence WHERE name!='format_history'")?
        .exists([])?)
}

fn data_version(db: &Connection) -> CoreResult<i64> {
    Ok(db.pragma_query_value(None, "data_version", |r| r.get(0))?)
}

/// The caller holds both the access and connection fences exclusively.
pub(in crate::store) fn migrate(db: &mut Connection, root: &Path) -> CoreResult<()> {
    let version = data_version(db)?;
    if schema::validate_header(db, false)? != 12
        || db
            .prepare("SELECT 1 FROM pragma_table_list WHERE schema='main' AND type!='table'")?
            .exists([])?
    {
        return refuse("unsupported_storage");
    }
    schema::validate_installed(db)?;
    let tables = rows::names(db)?;
    let saved = backup(db, root, &tables)?;
    locks::open_private(&root.join(".file-state.lock"), true, false)?.sync_all()?;
    locks::sync_directory(root)?;

    // DROP TABLE with foreign keys enabled issues implicit DELETEs. Neither
    // those cascades nor application triggers belong to a storage conversion.
    let fkeys = db.db_config(SQLITE_DBCONFIG_ENABLE_FKEY)?;
    let triggers = db.db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER)?;
    let secure_delete: i64 = db.pragma_query_value(None, "secure_delete", |r| r.get(0))?;
    let result = (|| -> CoreResult<()> {
        db.set_db_config(SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
        db.set_db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        db.pragma_update(None, "secure_delete", "ON")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Also detect a writer that did not participate in the Cortex fences.
        if data_version(&tx)? != version {
            return refuse("busy");
        }
        if let Some((path, digest)) = saved {
            tx.execute(
                "INSERT INTO format_history(action,from_version,to_version,backup_path,backup_digest,at)
                 VALUES ('migrate',12,13,?,?,?)",
                (path.to_str().ok_or(CoreError::Refused("unsafe_storage"))?, digest, crate::now()),
            )?;
        }
        let catalog = rows::cutover_catalog(&tx, root)?;
        journal::backfill::prepare_cutover(&tx, root)?;
        journal::peer::prepare_cutover(&tx, root)?;
        let generation = prepare_generation(root)?;
        verify_snapshot_as(root, &tx, &catalog, &generation)?;
        for table in tables {
            tx.execute_batch(&format!("DROP TABLE main.{};", rows::quote(&table)))?;
        }
        tx.execute_batch(
            "CREATE TABLE file_state_marker(
                singleton INTEGER PRIMARY KEY CHECK(singleton=1),generation TEXT NOT NULL);
             PRAGMA user_version=13;",
        )?;
        tx.execute("INSERT INTO file_state_marker VALUES (1,?)", [generation])?;
        migration::verify(&tx, 13)?;
        tx.commit()?;

        finish_cleanup(db, root)
    })();
    let restore_fkeys = db.set_db_config(SQLITE_DBCONFIG_ENABLE_FKEY, fkeys);
    let restore_triggers = db.set_db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER, triggers);
    let restore_delete = db.pragma_update(
        None,
        "secure_delete",
        match secure_delete {
            0 => "OFF",
            2 => "FAST",
            _ => "ON",
        },
    );
    result?;
    restore_fkeys?;
    restore_triggers?;
    restore_delete?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{file_state, journal::tests::Scratch};

    fn fixture(root: &Path) -> CoreResult<Connection> {
        let path = root.join("cortex.sqlite3");
        drop(migration::create(&path)?);
        let mut db = Connection::open(path)?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             PRAGMA foreign_keys=ON; PRAGMA secure_delete=FAST;",
        )?;
        let tx = db.transaction()?;
        schema::install(&tx)?;
        tx.commit()?;
        db.execute_batch(
            "PRAGMA wal_checkpoint(TRUNCATE);
             INSERT INTO acp_host_sessions VALUES ('s','/fixture',NULL,'{}','{}','[]','now',NULL);
             INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                VALUES ('s',1,'user_message','pending in WAL','now');
             INSERT INTO host_updates VALUES ('s',2,'{bad','now'),('s',3,'{}','now');
             INSERT INTO history_jsonl_progress VALUES ('text','',0,1);",
        )?;
        Ok(db)
    }

    fn assert_restored(db: &Connection) -> CoreResult<()> {
        assert!(db.db_config(SQLITE_DBCONFIG_ENABLE_FKEY)?);
        assert!(db.db_config(SQLITE_DBCONFIG_ENABLE_TRIGGER)?);
        assert_eq!(
            db.pragma_query_value(None, "secure_delete", |r| r.get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn backup_includes_wal_and_published_generation_resolves_history() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        let old = journal::store_body(&db, "s", 4, "update", r#"{"status":"completed"}"#)?;
        db.execute("INSERT INTO host_updates VALUES ('s',4,?,'now')", [&old])?;
        let wal = root.0.join("cortex.sqlite3-wal");
        assert!(wal.metadata()?.len() > 0);
        migrate(&mut db, &root.0)?;
        assert_restored(&db)?;
        assert_eq!(schema::validate_header(&db, false)?, 13);
        assert!(rows::names(&db)?.is_empty());
        assert!(!wal.try_exists()? || wal.metadata()?.len() == 0);
        let (path, digest): (String, String) = db.query_row(
            "SELECT backup_path,backup_digest FROM format_history WHERE from_version=12 AND to_version=13",
            [], |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(migration::digest(Path::new(&path))?, digest);
        let backup = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        migration::verify(&backup, 12)?;
        let text = |conn: &Connection| {
            conn.query_row("SELECT text FROM host_transcript WHERE seq=1", [], |r| {
                r.get::<_, String>(0)
            })
        };
        assert_eq!(text(&backup)?, "pending in WAL");
        let (memory, _state) = file_state::open(db, &root.0.join("cortex.sqlite3"), true)?;
        let raw = text(&memory)?;
        assert!(journal::is_reference("text", &raw));
        assert_eq!(
            journal::resolve(&memory, "s", 1, "text", raw)?,
            "pending in WAL"
        );
        let update = |seq: i64| {
            memory.query_row(
                "SELECT update_json FROM host_updates WHERE seq=?",
                [seq],
                |r| r.get::<_, String>(0),
            )
        };
        assert_eq!(update(2)?, "{bad");
        assert!(journal::is_reference("update", &update(3)?));
        assert_eq!(
            journal::resolve(&memory, "s", 3, "update", update(3)?)?,
            "{}"
        );
        assert_eq!(update(4)?, old);
        Ok(())
    }

    #[test]
    fn stale_tool_projection_or_stream_identity_blocks_cutover() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        let reference = journal::store_body(&db, "s", 4, "update", r#"{"toolCallId":"a"}"#)?;
        db.execute(
            "INSERT INTO host_updates VALUES ('s',4,json_set(?,'$.toolCallId','b'),'now')",
            [reference],
        )?;
        assert_eq!(
            migrate(&mut db, &root.0).unwrap_err().code(),
            "invalid_history_reference"
        );
        db.execute("DELETE FROM host_updates WHERE seq=4", [])?;
        let raw = journal::stream::append(&root.0, "s", 4, "a", "body", "now")?;
        journal::stream::publish(&db, "s", 4, "b", &raw, "now")?;
        assert_eq!(
            migrate(&mut db, &root.0).unwrap_err().code(),
            "invalid_history_reference"
        );
        assert_restored(&db)?;
        migration::verify(&db, 12)
    }

    #[test]
    fn invalid_or_mixed_selector_never_opens_as_a_store() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        migrate(&mut db, &root.0)?;
        for change in [
            "PRAGMA user_version=11",
            "PRAGMA user_version=12",
            "CREATE TABLE tasks(id TEXT)",
            "DROP TABLE format_history",
            "DELETE FROM file_state_marker",
            "UPDATE file_state_marker SET generation='../other'",
            "ALTER TABLE file_state_marker ADD COLUMN body TEXT",
            "DROP TABLE file_state_marker;
             CREATE TABLE file_state_marker(singleton,generation);
             INSERT INTO file_state_marker VALUES (1,lower(hex(randomblob(16)))),
                                                  (1,lower(hex(randomblob(16))))",
        ] {
            let tx = db.transaction()?;
            tx.execute_batch(change)?;
            assert_eq!(
                schema::validate_header(&tx, true).unwrap_err().code(),
                "unsupported_storage"
            );
            tx.rollback()?;
        }
        migration::verify(&db, 13)
    }

    #[test]
    fn wrong_history_binding_or_failed_publication_keeps_original_tables() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        let wrong = journal::store_body(&db, "s", 99, "update", "{}")?;
        db.execute("INSERT INTO host_updates VALUES ('s',4,?,'now')", [wrong])?;
        assert!(migrate(&mut db, &root.0).is_err());
        assert_restored(&db)?;
        assert_eq!(schema::validate_header(&db, false)?, 12);
        db.execute("DELETE FROM host_updates WHERE seq=4", [])?;
        // Now allow conversion, but prevent creation of the generation.
        drop(migration::create(&root.0.join("file-state"))?);
        assert!(migrate(&mut db, &root.0).is_err());
        assert_restored(&db)?;
        assert!(!db.table_exists(Some("main"), "file_state_marker")?);
        assert!(!db.prepare("SELECT 1 FROM format_history")?.exists([])?);
        assert!(db
            .prepare("SELECT 1 FROM host_transcript WHERE text='pending in WAL'")?
            .exists([])?);
        migration::verify(&db, 12)
    }

    #[test]
    fn cutover_retry_reclaims_only_its_unpublished_generation() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        // Simulate interruption after the pending marker and a verified
        // generation both reached disk, before SQLite changed its selector.
        migration::create(&root.0.join(CUTOVER_STAGE))?.write_all(b"partial")?;
        let id = prepare_generation(&root.0)?;
        let catalog = rows::cutover_catalog(&db, &root.0)?;
        verify_snapshot_as(&root.0, &db, &catalog, &id)?;
        let unrelated = uuid::Uuid::new_v4().simple().to_string();
        verify_snapshot_as(&root.0, &db, &catalog, &unrelated)?;
        let base = root.0.join("file-state");
        let abandoned = base.join(&id).join("transactions.jsonl");
        let earlier = migration::digest(&abandoned)?;
        let untouched = base.join(&unrelated).join("transactions.jsonl");
        let unrelated_digest = migration::digest(&untouched)?;
        assert_eq!(schema::validate_header(&db, false)?, 12);

        db.execute("UPDATE host_transcript SET text='newer' WHERE seq=1", [])?;
        migrate(&mut db, &root.0)?;
        let selected: String =
            db.query_row("SELECT generation FROM file_state_marker", [], |row| {
                row.get(0)
            })?;
        assert_eq!(selected, id);
        assert_ne!(migration::digest(&abandoned)?, earlier);
        assert_eq!(migration::digest(&untouched)?, unrelated_digest);
        assert_eq!(fs::read_dir(base)?.count(), 2);
        assert!(!cleanup_pending(&root.0)?);
        Ok(())
    }

    #[test]
    fn only_initialize_upgrades_a_legacy_generation_for_task_history() -> CoreResult<()> {
        use crate::store::{OpenMode, ProjectKey, Store, StoreChannel};
        use std::time::Duration;

        let root = Scratch::new();
        let key = ProjectKey::new(&root.0, StoreChannel::Dev)?;
        let directory = key.directory();
        let store = Store::open_checked(
            key.clone(),
            OpenMode::Initialize,
            Duration::ZERO,
            Duration::ZERO,
            None,
            true,
        )?
        .unwrap();
        store.write(|tx| {
            let project = key.root().to_str().unwrap();
            tx.execute("INSERT INTO tasks VALUES ('t',?,'now')", [project])?;
            tx.execute(
                "INSERT INTO acp_host_sessions VALUES ('s',?,'t','{}','{}','[]','now',NULL)",
                [project],
            )?;
            Ok(())
        })?;
        drop(store);

        let selector = Connection::open(key.database())?;
        let generation = directory
            .join("file-state")
            .join(file_state::generation(&selector)?);
        drop(selector);
        let head = generation.join("head");
        let migrated: serde_json::Value = serde_json::from_slice(&fs::read(&head)?)?;
        assert_eq!(migrated["slots"], true);
        let mut legacy = migrated;
        legacy.as_object_mut().unwrap().remove("slots");
        let bytes = serde_json::to_vec(&legacy)?;
        fs::write(&head, &bytes)?;

        drop(Store::open(key.clone(), OpenMode::InspectImmutable)?);
        assert_eq!(fs::read(&head)?, bytes);
        drop(Store::open(key.clone(), OpenMode::LiveReadOnly)?);
        assert_eq!(fs::read(&head)?, bytes);
        let runtime = Store::open(key.clone(), OpenMode::RuntimeValidate)?;
        assert_eq!(fs::read(&head)?, bytes);
        runtime.write(|tx| {
            tx.execute(
                "INSERT INTO tasks VALUES ('other',?,'now')",
                [key.root().to_str().unwrap()],
            )?;
            Ok(())
        })?;
        let bytes = fs::read(&head)?;
        let mut expected: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert!(expected.get("slots").is_none());
        expected["slots"] = true.into();
        let log = generation.join("transactions.jsonl");
        let committed = fs::read(&log)?;
        // A shared operation on the old head must fence the entire upgrade.
        let access = runtime.access()?;
        let blocked = Store::open(key.clone(), OpenMode::Initialize);
        assert_eq!(blocked.err().unwrap().code(), "busy");
        drop(access);
        let append = || {
            runtime.write_task_history("t", |tx| {
                tx.execute("INSERT INTO host_updates VALUES ('s',0,'{}','now')", [])?;
                Ok(())
            })
        };
        assert_eq!(append().unwrap_err().code(), "slot_upgrade_required");
        assert_eq!(fs::read(&head)?, bytes);
        drop(Store::open(key.clone(), OpenMode::Initialize)?);
        let upgraded: serde_json::Value = serde_json::from_slice(&fs::read(&head)?)?;
        assert_eq!(upgraded, expected);
        assert_eq!(fs::read(&log)?, committed);

        append()?;
        drop(runtime);
        Store::open(key, OpenMode::LiveReadOnly)?.read(|db| {
            let seq: i64 = db.query_row(
                "SELECT seq FROM host_updates WHERE session_id='s'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(seq, 0);
            Ok(())
        })
    }

    #[test]
    fn post_switch_cleanup_can_be_retried_after_reopen() -> CoreResult<()> {
        use crate::store::{OpenMode, ProjectKey, Store, StoreChannel};
        let root = Scratch::new();
        let key = ProjectKey::new(&root.0, StoreChannel::Dev)?;
        let directory = key.directory();
        locks::private_directory(&directory, true)?;
        let mut db = fixture(&directory)?;
        migrate(&mut db, &directory)?;
        let selected: String =
            db.query_row("SELECT generation FROM file_state_marker", [], |row| {
                row.get(0)
            })?;
        // Recreate the on-disk state left when the selector committed but
        // space reclamation did not complete.
        migration::create(&directory.join(CUTOVER_PENDING))?.write_all(selected.as_bytes())?;
        db.execute_batch(
            "UPDATE format_history SET backup_path=zeroblob(1048576);
             UPDATE format_history SET backup_path='backup';
             PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        let before = key.database().metadata()?.len();
        drop(db);

        let store = Store::open(key.clone(), OpenMode::Initialize)?;
        assert!(!cleanup_pending(&directory)?);
        assert!(key.database().metadata()?.len() < before);
        let durable = Connection::open_with_flags(
            key.database(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        let current: String =
            durable.query_row("SELECT generation FROM file_state_marker", [], |row| {
                row.get(0)
            })?;
        assert_eq!(current, selected);
        store.read(|db| {
            let raw = db.query_row("SELECT text FROM host_transcript WHERE seq=1", [], |row| {
                row.get(0)
            })?;
            assert_eq!(journal::resolve(db, "s", 1, "text", raw)?, "pending in WAL");
            Ok(())
        })
    }

    fn backup_files(root: &Path) -> CoreResult<Vec<PathBuf>> {
        let paths = fs::read_dir(root.join(".migration-backups"))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(paths
            .iter()
            .all(|path| path.extension().is_some_and(|ext| ext == "bak")));
        Ok(paths)
    }

    #[test]
    fn cutover_retry_reuses_verified_backup_and_retains_changed_wal_state() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        let blocker = root.0.join("file-state");
        drop(migration::create(&blocker)?);
        assert!(migrate(&mut db, &root.0).is_err());
        let paths = backup_files(&root.0)?;
        assert_eq!(paths.len(), 1);
        let original = &paths[0];
        let original_digest = migration::digest(original)?;

        // An interrupted staging write is discarded before the retry.
        let stage = root.0.join(".migration-backups").join(BACKUP_STAGE);
        drop(migration::create(&stage)?);
        assert!(migrate(&mut db, &root.0).is_err());
        assert_eq!(backup_files(&root.0)?, paths);
        assert_eq!(migration::digest(original)?, original_digest);

        db.execute(
            "UPDATE host_transcript SET text='changed in WAL' WHERE session_id='s' AND seq=1",
            [],
        )?;
        assert!(migrate(&mut db, &root.0).is_err());
        let paths = backup_files(&root.0)?;
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(original));
        let latest = paths.iter().find(|path| *path != original).unwrap();
        fs::remove_file(&blocker)?;
        migrate(&mut db, &root.0)?;
        assert_eq!(backup_files(&root.0)?.len(), 2);
        assert_eq!(migration::digest(original)?, original_digest);
        let (path, digest): (String, String) = db.query_row(
            "SELECT backup_path,backup_digest FROM format_history WHERE from_version=12 AND to_version=13",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(Path::new(&path), latest);
        assert_eq!(migration::digest(latest)?, digest);
        let backup = Connection::open_with_flags(latest, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let text: String = backup.query_row(
            "SELECT text FROM host_transcript WHERE session_id='s' AND seq=1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(text, "changed in WAL");
        Ok(())
    }

    #[test]
    fn peer_cutover_reuses_body_file_and_publishes_only_the_reference() -> CoreResult<()> {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        db.execute_batch(
            "INSERT INTO tasks VALUES ('source','/fixture','now'),('target','/fixture','now');
             INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at)
                  VALUES ('source','EXECUTING','source','now','now'),
                         ('target','EXECUTING','target','now','now');
             INSERT INTO peer_messages(message_id,request_key,source_task_id,source_attempt_id,
                    source_channel_id,source_owner_epoch,target_task_id,kind,body,state,created_at)
                  VALUES ('pm-import','key','source','attempt','channel',1,'target','inform',
                          'legacy body','pending','now');",
        )?;
        let blocker = root.0.join("file-state");
        drop(migration::create(&blocker)?);
        assert!(migrate(&mut db, &root.0).is_err());
        let path = root
            .0
            .join("history-jsonl")
            .join(format!("{}.jsonl", journal::peer::stream_name("pm-import")));
        let first = fs::read(&path)?;
        assert_eq!(first, b"[\"pm-import\",\"legacy body\"]\n");
        // Simulate an interrupted body write from the abandoned cutover.
        fs::write(&path, &first[..first.len() / 2])?;
        assert!(migrate(&mut db, &root.0).is_err());
        assert_eq!(fs::read(&path)?, first);
        let body: String = db.query_row("SELECT body FROM peer_messages", [], |row| row.get(0))?;
        assert_eq!(body, "legacy body");

        fs::remove_file(blocker)?;
        migrate(&mut db, &root.0)?;
        assert_eq!(fs::read(&path)?, first);
        let (projection, _state) = file_state::open(db, &root.0.join("cortex.sqlite3"), true)?;
        let pointer =
            projection.query_row("SELECT body FROM peer_messages", [], |row| row.get(0))?;
        assert!(matches!(pointer, rusqlite::types::Value::Blob(_)));
        assert!(journal::peer::resolve(&projection, "pm-other", pointer.clone()).is_err());
        assert_eq!(
            journal::peer::resolve(&projection, "pm-import", pointer)?,
            body
        );
        Ok(())
    }

    #[test]
    fn cutover_retry_reuses_matching_journal_lines_and_preserves_old_references() -> CoreResult<()>
    {
        let root = Scratch::new();
        let mut db = fixture(&root.0)?;
        let blocker = root.0.join("file-state");
        drop(migration::create(&blocker)?);
        assert!(migrate(&mut db, &root.0).is_err());
        let journal_path = root
            .0
            .join("history-jsonl")
            .join(format!("{}.jsonl", crate::digest(b"s")));
        let first = fs::read(&journal_path)?;
        assert_eq!(first.split_inclusive(|&byte| byte == b'\n').count(), 2);

        // An older writer can still commit references after a failed cutover.
        // The retry must preserve those ranges and find its earlier lines even
        // when they are no longer at the end of the file.
        fs::OpenOptions::new()
            .append(true)
            .open(&journal_path)?
            .write_all(b"{\"session\":")?;
        let late = journal::store_body(&db, "s", 4, "update", r#"{"status":"completed"}"#)?;
        db.execute("INSERT INTO host_updates VALUES ('s',4,?,'now')", [&late])?;
        let before_retry = fs::read(&journal_path)?;
        assert!(before_retry.starts_with(&first));
        assert!(migrate(&mut db, &root.0).is_err());
        assert_eq!(fs::read(&journal_path)?, before_retry);
        let inline: String =
            db.query_row("SELECT text FROM host_transcript WHERE seq=1", [], |row| {
                row.get(0)
            })?;
        assert_eq!(inline, "pending in WAL");
        assert_eq!(
            journal::resolve(&db, "s", 4, "update", late.clone())?,
            r#"{"status":"completed"}"#
        );

        db.execute(
            "UPDATE host_transcript SET text='different body' WHERE seq=1",
            [],
        )?;
        fs::remove_file(&blocker)?;
        migrate(&mut db, &root.0)?;
        let after = fs::read(journal_path)?;
        let appended = after.strip_prefix(&before_retry[..]).unwrap();
        assert_eq!(appended.split_inclusive(|&byte| byte == b'\n').count(), 1);
        let line: serde_json::Value = serde_json::from_slice(appended)?;
        assert_eq!(line["body"], "different body");
        let (memory, _state) = file_state::open(db, &root.0.join("cortex.sqlite3"), true)?;
        let text = memory.query_row("SELECT text FROM host_transcript WHERE seq=1", [], |row| {
            row.get(0)
        })?;
        assert_eq!(
            journal::resolve(&memory, "s", 1, "text", text)?,
            "different body"
        );
        let current_late: String = memory.query_row(
            "SELECT update_json FROM host_updates WHERE seq=4",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(current_late, late);
        Ok(())
    }

    #[test]
    fn exact_legacy_backup_is_retained_and_reused() -> CoreResult<()> {
        let root = Scratch::new();
        let db = fixture(&root.0)?;
        let tables = rows::names(&db)?;
        let (path, digest) = backup(&db, &root.0, &tables)?.unwrap();
        let legacy =
            path.with_file_name("cortex.sqlite3.format12-abcdefabcdefabcdefabcdefabcdefab.bak");
        fs::rename(&path, &legacy)?;

        assert_eq!(
            backup(&db, &root.0, &tables)?,
            Some((legacy.clone(), digest))
        );
        assert_eq!(backup_files(&root.0)?, vec![legacy]);
        Ok(())
    }
}
