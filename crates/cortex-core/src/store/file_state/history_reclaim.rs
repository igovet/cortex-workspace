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
        let Some(replacement) = copy_roots(&self.source, &self.next, self.original, deadline)?
        else {
            return Ok(false);
        };
        self.replacement = replacement;
        Ok(true)
    }
}

/// Copy and verify the exact indexed cells under stable root locators. The
/// source can serve readers and append newer roots while this copy runs.
pub(super) fn copy_roots(
    source: &Index,
    next: &Index,
    original: [u64; 2],
    deadline: Instant,
) -> CoreResult<Option<[u64; 2]>> {
    let mut replacement = [0; 2];
    next.begin_bootstrap();
    for (i, (_, table)) in TABLES.into_iter().enumerate() {
        let mut rows = source.cursor(original[i], Scan::default())?;
        while let Some((id, row)) = rows.next()? {
            if Instant::now() >= deadline {
                return Ok(None);
            }
            replacement[i] = next.insert(replacement[i], table, id, &row)?;
        }
    }
    next.finish_bootstrap()?;
    // Re-read the flushed file before accepting it. Exact rowid and
    // typed-cell equality includes old inline rows and journal pointers.
    for i in 0..2 {
        let mut before = source.cursor(original[i], Scan::default())?;
        let mut after = next.cursor(replacement[i], Scan::default())?;
        loop {
            if Instant::now() >= deadline {
                return Ok(None);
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
    Ok((next.usage()?.1 < source.usage()?.1).then_some(replacement))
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
            let Ok(mut current) = replica.callbacks.try_lock() else {
                return Ok(None);
            };
            let Some(pos) = current.as_mut() else {
                // No SQL reader has opened the disposable history index.
                return Ok(None);
            };
            let Some(file) = pos.file.as_mut() else {
                return Ok(None);
            };
            file.retry_retired()?;
            let (baseline, bytes) = pos.file.as_ref().ok_or(INVALID)?.index().usage()?;
            if bytes < baseline.saturating_add(growth.max(baseline)) {
                return Ok(None);
            }
        }
        self.read(|db| {
            let Ok(replica) = state.replica.try_lock() else {
                return Ok(None);
            };
            let Ok(current) = replica.callbacks.try_lock() else {
                return Ok(None);
            };
            let pos = current.as_ref().ok_or(INVALID)?;
            let Some(cursor) = pos.cursor.as_ref() else {
                return Ok(None);
            };
            let source = pos.file.as_ref().ok_or(INVALID)?.index();

            let original = roots(db)?;
            let Some((candidate, file)) = pos.file.as_ref().ok_or(INVALID)?.candidate()? else {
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
        let Ok(slot) = self.connection.try_lock() else {
            return Ok(false);
        };
        let Some(db) = slot.as_ref() else {
            return Ok(false);
        };
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        let Ok(replica) = state.replica.try_lock() else {
            return Ok(false);
        };
        let Ok(mut current) = replica.callbacks.try_lock() else {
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
            || !Arc::ptr_eq(&pos.file.as_ref().ok_or(INVALID)?.index(), &rebuild.source)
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
        pos.file.as_mut().ok_or(INVALID)?.adopt(rebuild.candidate)?;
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
            self.reclaim_file_history(GROWTH, deadline)?;
            if Instant::now() >= deadline {
                return Ok(());
            }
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
