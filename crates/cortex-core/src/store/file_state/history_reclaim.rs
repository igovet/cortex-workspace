//! Rebuild an oversized disposable history index during the existing
//! maintenance pass. The long copy uses pinned immutable file cursors, not
//! a SQL transaction or an access lock. Only the final compare-and-swap
//! requires the project to be idle.
use super::{generation, log, scratch, AccessLock, Store};
use crate::{
    store::{
        history_files::{index::Scan, Index, Table},
        OpenMode,
    },
    CoreError, CoreResult,
};
use rusqlite::Connection;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const GROWTH: u64 = 64 * 1024 * 1024;
const INVALID: CoreError = CoreError::Refused("invalid_history_index");
const TABLES: [(&str, Table); 2] = [
    ("host_transcript", Table::Transcript),
    ("host_updates", Table::Updates),
];

fn roots(db: &Connection) -> CoreResult<[u64; 2]> {
    let mut result = [0; 2];
    let mut query = db.prepare("SELECT root FROM history_roots WHERE name=?")?;
    for (i, (name, _)) in TABLES.iter().enumerate() {
        let value = query.query_row([name], |r| r.get::<_, i64>(0))?;
        result[i] = u64::try_from(value).map_err(|_| INVALID)?;
    }
    Ok(result)
}

struct Rebuild {
    generation: String,
    head: (u64, u64, [u8; 32]),
    original: [u64; 2],
    source: Arc<Index>,
    candidate: scratch::Candidate,
    next: Index,
    replacement: [u64; 2],
}

impl Rebuild {
    fn copy(&mut self, deadline: Instant) -> CoreResult<bool> {
        self.next.begin_bootstrap();
        for (i, (_, table)) in TABLES.into_iter().enumerate() {
            let mut rows = self.source.cursor(self.original[i], Scan::default())?;
            while let Some((id, row)) = rows.next()? {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                self.replacement[i] = self.next.insert(self.replacement[i], table, id, &row)?;
            }
        }
        self.next.finish_bootstrap()?;
        // Re-read the flushed file before accepting it. Exact rowid and
        // typed-cell equality includes old inline rows and journal pointers.
        for i in 0..2 {
            let mut before = self.source.cursor(self.original[i], Scan::default())?;
            let mut after = self.next.cursor(self.replacement[i], Scan::default())?;
            loop {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                let row = before.next()?;
                if row != after.next()? {
                    return Err(INVALID);
                }
                if row.is_none() {
                    break;
                }
            }
        }
        Ok(self.next.usage()?.1 < self.source.usage()?.1)
    }
}

impl Store {
    fn prepare_history_rebuild(&self, growth: u64) -> CoreResult<Option<Rebuild>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        if self.mode != OpenMode::RuntimeValidate
            || self.read_lane
            || !self.access_wait.is_zero()
            || !self.sqlite_wait.is_zero()
        {
            return Ok(None);
        }
        // Most visits need no rebuild. Avoid a second SQL snapshot then.
        {
            let Ok(replica) = state.replica.try_lock() else {
                return Ok(None);
            };
            let Ok(mut current) = replica.shared.try_lock() else {
                return Ok(None);
            };
            let pos = current.as_mut().ok_or(INVALID)?;
            pos.file.retry_retired()?;
            let (baseline, bytes) = pos.file.index().usage()?;
            if bytes < baseline.saturating_add(growth.max(baseline)) {
                return Ok(None);
            }
        }
        self.read(|db| {
            let Ok(replica) = state.replica.try_lock() else {
                return Ok(None);
            };
            let Ok(current) = replica.shared.try_lock() else {
                return Ok(None);
            };
            let pos = current.as_ref().ok_or(INVALID)?;
            let Some(cursor) = pos.cursor.as_ref() else {
                return Ok(None);
            };
            let source = pos.file.index();

            let original = roots(db)?;
            let Some((candidate, file)) = pos.file.candidate()? else {
                return Ok(None);
            };
            Ok(Some(Rebuild {
                generation: pos.id.clone(),
                head: cursor.position(),
                original,
                source,
                candidate,
                next: Index::new(file)?,
                replacement: [0; 2],
            }))
        })
    }

    fn publish_history_rebuild(&self, rebuild: Rebuild) -> CoreResult<bool> {
        let root = self.key.directory();
        let _access = AccessLock::acquire(&root.join(".access.lock"), false, true, Duration::ZERO)?;
        use std::os::unix::fs::MetadataExt;
        self.key.validate_sidecars()?;
        let meta = self.key.database().symlink_metadata()?;
        if (meta.dev(), meta.ino()) != self.identity {
            return Err(INVALID);
        }
        let _writer =
            AccessLock::acquire(&root.join(".file-state.lock"), false, true, Duration::ZERO)?;
        let Ok(db) = self.connection.try_lock() else {
            return Ok(false);
        };
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        let Ok(replica) = state.replica.try_lock() else {
            return Ok(false);
        };
        let Ok(mut current) = replica.shared.try_lock() else {
            return Ok(false);
        };
        let pos = current.as_mut().ok_or(INVALID)?;
        let Some(cursor) = pos.cursor.as_ref() else {
            return Ok(false);
        };
        if pos.id != rebuild.generation
            || cursor.position() != rebuild.head
            || generation(&replica.selector)? != rebuild.generation
            || log::changes(&root, &pos.id, cursor)?.is_some()
            || !Arc::ptr_eq(&pos.file.index(), &rebuild.source)
        {
            return Ok(false);
        }
        rebuild.candidate.validate()?;
        let tx = db.unchecked_transaction()?;
        if roots(&tx)? != rebuild.original {
            return Ok(false);
        }
        // A projection-only relocation has no logical history delta, outbox
        // event or high-water mark. TEMP capture state rolls back with SQL.
        if tx.execute(
            "UPDATE temp.file_capture SET replaying=1 WHERE replaying=0",
            [],
        )? != 1
        {
            return Err(INVALID);
        }
        for (i, (name, _)) in TABLES.iter().enumerate() {
            if tx.execute(
                "UPDATE main.history_roots SET root=? WHERE name=?",
                (
                    i64::try_from(rebuild.replacement[i]).map_err(|_| INVALID)?,
                    name,
                ),
            )? != 1
            {
                return Err(INVALID);
            }
        }
        tx.execute("UPDATE temp.file_capture SET replaying=0", [])?;
        rebuild.source.replace(rebuild.next, || Ok(tx.commit()?))?;
        pos.file.adopt(rebuild.candidate)?;
        Ok(true)
    }

    pub(in crate::store) fn reclaim_history(
        &self,
        start: Instant,
        budget: Duration,
    ) -> CoreResult<()> {
        let Some(deadline) = start.checked_add(budget) else {
            return Ok(());
        };
        if Instant::now() >= deadline {
            return Ok(());
        }
        let result = (|| -> CoreResult<()> {
            if let Some(mut pending) = self.prepare_history_rebuild(GROWTH)? {
                if pending.copy(deadline)? && Instant::now() < deadline {
                    self.publish_history_rebuild(pending)?;
                }
            }
            Ok(())
        })();
        match result {
            Err(e) if e.code() == "busy" => Ok(()),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{journal::tests::Scratch, ProjectKey, StoreChannel};

    #[test]
    fn maintenance_reclaims_abandoned_paths_only_after_quiescence() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let writer = Store::open_checked(
            key.clone(),
            OpenMode::Initialize,
            Duration::ZERO,
            Duration::ZERO,
            None,
            true,
        )?
        .unwrap();
        let store = Store::open_for_workspace_retention(key.clone())?;
        let reader = Store::open(key.clone(), OpenMode::LiveReadOnly)?;
        writer.write(|db|{
            db.execute_batch("INSERT INTO acp_host_sessions VALUES ('s','/fixture',NULL,'{}','{}','[]','now',NULL);
                INSERT INTO host_transcript(session_id,seq,kind,text,created_at) VALUES ('s',1,'user_message','hello','now');
                INSERT INTO host_updates VALUES ('s',2,'{}','now');
                SAVEPOINT abandoned;")?;
            for i in 0..64 {
                db.execute("INSERT INTO host_updates VALUES ('s',?,?,'now')",(3+i,"x".repeat(4096)))?;
            }
            db.execute_batch("ROLLBACK TO abandoned; RELEASE abandoned;")?;
            Ok(())
        })?;
        let read = |store: &Store| {
            store.read(|db|{
            Ok(db.query_row("SELECT text,(SELECT count(*) FROM host_updates) FROM host_transcript WHERE session_id='s' AND seq=1",
                [],|r|Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?)))?)
        })
        };
        let prepare = || -> CoreResult<Rebuild> {
            let mut item = store.prepare_history_rebuild(1)?.unwrap();
            assert!(item.copy(Instant::now() + Duration::from_secs(8))?);
            Ok(item)
        };
        let mut cancelled = store.prepare_history_rebuild(1)?.unwrap();
        assert!(!cancelled.copy(Instant::now())?);
        drop(cancelled);
        let busy = prepare()?;
        reader.read(|db| {
            assert_eq!(roots(db)?, busy.original);
            assert_eq!(
                store.publish_history_rebuild(busy).unwrap_err().code(),
                "busy"
            );
            Ok(())
        })?;
        let stale = prepare()?;
        writer.write(|db| {
            db.execute("INSERT INTO acp_host_sessions VALUES ('unrelated','/fixture',NULL,'{}','{}','[]','now',NULL)", [])?;
            Ok(())
        })?;
        assert_eq!(store.read(roots)?, stale.original);
        assert!(!store.publish_history_rebuild(stale)?);
        let stale = prepare()?;
        writer.write(|db| {
            db.execute("INSERT INTO host_updates VALUES ('s',3,'{}','now')", [])?;
            Ok(())
        })?;
        assert!(!store.publish_history_rebuild(stale)?);
        let failed = prepare()?;
        {
            let db = store.connection.lock().unwrap();
            db.execute_batch(
                "CREATE TEMP TRIGGER fail_rebuild BEFORE UPDATE ON history_roots
                WHEN NEW.name='host_updates' BEGIN SELECT RAISE(ABORT,'fixture'); END;",
            )?;
        }
        assert!(store.publish_history_rebuild(failed).is_err());
        assert_eq!(read(&reader)?, ("hello".into(), 2));
        store
            .connection
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_rebuild")?;
        let pending = prepare()?;
        let source = pending.source.clone();
        let bytes = source.usage()?.1;
        assert!(store.publish_history_rebuild(pending)?);
        assert!(source.usage()?.1 < bytes);
        assert_eq!(read(&reader)?, ("hello".into(), 2));
        assert!(store.prepare_history_rebuild(1)?.is_none());
        writer.write(|db| {
            db.execute("INSERT INTO host_updates VALUES ('s',4,'{}','now')", [])?;
            Ok(())
        })?;
        assert_eq!(read(&reader)?, ("hello".into(), 3));
        drop(source);
        drop(writer);
        drop(reader);
        drop(store);
        assert_eq!(
            read(&Store::open(key, OpenMode::LiveReadOnly)?)?,
            ("hello".into(), 3)
        );
        Ok(())
    }
}
