//! Format 13 → 14. The committed transaction log is replayed exactly once
//! into a new durable database beside the selector, together with a durable
//! history index. The verified result atomically replaces the selector; the
//! retired log and selector are kept in `.migration-backups`. Format 14 never
//! builds or reads a disposable SQL projection.
use super::{generation, log, replay, rows, scratch};
use crate::{
    error::refuse,
    store::{history_files, schema},
    CoreError, CoreResult,
};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
};

const NEW_DATABASE: &str = "cortex.sqlite3.format14";
const NEW_INDEX: &str = "history.index.format14";

fn remove_if_present(path: &Path) -> CoreResult<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn sync_directory(dir: &Path) -> CoreResult<()> {
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

fn carry_selector_tables(selector: &Connection, db: &Connection) -> CoreResult<()> {
    for table in ["store_location", "format_history"] {
        let create: Option<String> = selector
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?",
                [table],
                |r| r.get(0),
            )
            .ok();
        let Some(create) = create else { continue };
        if !db.table_exists(Some("main"), table)? {
            db.execute_batch(&create)?;
        }
        let columns = selector
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut read = selector.prepare(&format!("SELECT {} FROM {table}", columns.join(",")))?;
        let marks = vec!["?"; columns.len()].join(",");
        let mut write = db.prepare(&format!(
            "INSERT OR IGNORE INTO {table}({}) VALUES ({marks})",
            columns.join(",")
        ))?;
        let mut rows = read.query([])?;
        while let Some(row) = rows.next()? {
            let values = (0..columns.len())
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect::<Result<Vec<_>, _>>()?;
            write.execute(rusqlite::params_from_iter(values))?;
        }
    }
    Ok(())
}

/// The caller holds the exclusive access lock and the upgraded connection
/// fence, and has finished any pending cutover or purge. `selector` is the
/// only open connection to the format-13 selector; it is consumed and closed.
pub(in crate::store) fn upgrade(selector: Connection, root: &Path, project: &str) -> CoreResult<()> {
    let id = generation(&selector)?;
    let database = root.join(NEW_DATABASE);
    let index_path = root.join(NEW_INDEX);
    for stale in [
        &database,
        &index_path,
        &root.join(format!("{NEW_DATABASE}-wal")),
        &root.join(format!("{NEW_DATABASE}-shm")),
        &root.join(format!("{NEW_DATABASE}-journal")),
    ] {
        remove_if_present(stale)?;
    }
    let started = std::time::Instant::now();
    let built = (|| -> CoreResult<()> {
        crate::store::locks::create_private_database(&database)?;
        let db = Connection::open_with_flags(
            &database,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.pragma_update(None, "auto_vacuum", 2)?;
        db.execute_batch(
            "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF; PRAGMA temp_store=MEMORY;
             PRAGMA cache_size=-262144; PRAGMA foreign_keys=ON;",
        )?;
        let file = fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&index_path)?;
        let index = Arc::new(history_files::Index::new(file)?);
        let tx = db.unchecked_transaction()?;
        schema::install(&tx)?;
        history_files::install(&tx, index.clone(), true)?;
        tx.commit()?;
        let catalog = rows::Catalog::load(&db)?;
        let mut cursor = log::Cursor::default();
        index.begin_bootstrap();
        replay(&db, root, &id, &mut cursor, &catalog)?;
        index.finish_bootstrap()?;
        if cursor.position().0 == 0 {
            return refuse("file_state_log_corrupt");
        }
        let ok: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if ok != "ok" {
            return refuse("format14_verification_failed");
        }
        if db.prepare("PRAGMA foreign_key_check")?.exists([])? {
            eprintln!("storage format 14: foreign key inconsistencies carried over from format 13");
        }
        // The selector alone carries the relocation binding and format log.
        carry_selector_tables(&selector, &db)?;
        schema::validate_project(&db, project)?;
        db.pragma_update(None, "user_version", schema::DURABLE)?;
        index.sync()?;
        db.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
        drop(db);
        fs::File::open(&database)?.sync_all()?;
        Ok(())
    })();
    if let Err(error) = built {
        let _ = remove_if_present(&database);
        let _ = remove_if_present(&index_path);
        return Err(error);
    }
    // Retire the selector before the swap. Its WAL must not survive beside
    // the replacement, or SQLite could apply stale frames to the new file.
    selector.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    drop(selector);
    let backups = root.join(".migration-backups");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&backups)?;
    let stamp = stamp();
    fs::copy(
        root.join("cortex.sqlite3"),
        backups.join(format!("cortex-format-13-selector-{stamp}.sqlite3")),
    )?;
    for sidecar in ["cortex.sqlite3-wal", "cortex.sqlite3-shm"] {
        remove_if_present(&root.join(sidecar))?;
    }
    fs::rename(&index_path, root.join(history_files::FILE))?;
    fs::rename(&database, root.join("cortex.sqlite3"))?;
    sync_directory(root)?;
    let log_dir = root.join("file-state");
    if log_dir.try_exists()? {
        fs::rename(&log_dir, backups.join(format!("file-state-format-13-{stamp}")))?;
    }
    sync_directory(root)?;
    sync_directory(&backups)?;
    if let Err(e) = scratch::Scratch::discard(root) {
        eprintln!("storage format 14: projection scratch cleanup skipped: {}", e.code());
    }
    eprintln!(
        "storage format 14: upgraded {} in {} s",
        root.display(),
        started.elapsed().as_secs()
    );
    Ok(())
}

/// Format 12 (or a new store) → 14 inside one transaction: move the history
/// tables into the durable file index. The caller holds exclusive access.
pub(in crate::store) fn convert_legacy(db: &mut Connection, root: &Path) -> CoreResult<()> {
    let path = root.join(history_files::FILE);
    // A previous attempt failed before its commit; nothing references it.
    remove_if_present(&path)?;
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&path)?;
    let index = Arc::new(history_files::Index::new(file)?);
    let result = (|| -> CoreResult<()> {
        db.pragma_update(None, "legacy_alter_table", true)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "ALTER TABLE host_transcript RENAME TO f12_host_transcript;
             ALTER TABLE host_updates RENAME TO f12_host_updates;
             CREATE TABLE host_transcript(id INTEGER);
             CREATE TABLE host_updates(id INTEGER);",
        )?;
        history_files::install(&tx, index.clone(), true)?;
        tx.execute_batch(
            "INSERT INTO host_transcript(id,session_id,seq,kind,text,attachments_json,message_id,created_at)
               SELECT id,session_id,seq,kind,text,attachments_json,message_id,created_at
               FROM f12_host_transcript ORDER BY id;
             INSERT INTO host_updates(session_id,seq,update_json,created_at)
               SELECT session_id,seq,update_json,created_at FROM f12_host_updates ORDER BY rowid;
             DROP TABLE f12_host_transcript;
             DROP TABLE f12_host_updates;",
        )?;
        tx.pragma_update(None, "user_version", schema::DURABLE)?;
        index.sync()?;
        tx.commit()?;
        Ok(())
    })();
    db.pragma_update(None, "legacy_alter_table", false)?;
    if result.is_err() {
        let _ = remove_if_present(&path);
    }
    result.map_err(|e| match e {
        CoreError::Refused(_) => e,
        other => {
            eprintln!("storage format 14: legacy conversion failed: {other}");
            other
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upgrade a copied real format-13 store in place:
    /// CORTEX_F14_DIR=<copy of .cortex> CORTEX_F14_PROJECT=<project root>
    #[test]
    #[ignore]
    fn upgrade_copied_store() -> CoreResult<()> {
        let dir = std::path::PathBuf::from(std::env::var("CORTEX_F14_DIR").unwrap());
        let project = std::env::var("CORTEX_F14_PROJECT").unwrap();
        let selector = Connection::open(dir.join("cortex.sqlite3"))?;
        upgrade(selector, &dir, &project)?;
        let mut db = Connection::open(dir.join("cortex.sqlite3"))?;
        assert_eq!(schema::validate_header(&db, false)?, schema::DURABLE);
        history_files::attach(&mut db, &dir, true)?;
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0));
        eprintln!(
            "tasks={} transcript={} updates={} max_seq={}",
            count("SELECT count(*) FROM tasks")?,
            count("SELECT count(*) FROM host_transcript")?,
            count("SELECT count(*) FROM host_updates")?,
            count("SELECT coalesce(max(seq),0) FROM host_updates")?
        );
        schema::validate_groups(&db)?;
        let tx = db.transaction()?;
        schema::install(&tx)?;
        tx.commit()?;
        assert_eq!(schema::validate_header(&db, false)?, schema::DURABLE);
        Ok(())
    }
}
