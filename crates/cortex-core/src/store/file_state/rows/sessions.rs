//! Committed session metadata used by native start diagnostics and tool replies.
use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::store::file_state::{generation, log};
use crate::{CoreError, CoreResult, Store};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const UNAVAILABLE: CoreError = CoreError::Refused("storage_unavailable");

impl Store {
    /// Counts the committed context generations for the exact engine session
    /// reference. Channel authentication remains the caller's responsibility.
    pub fn session_context_generations(&self, engine_session: &str) -> CoreResult<i64> {
        if let Some(count) = self.read_session_rows(|rows| {
            rows.generation_counts
                .get(engine_session)
                .copied()
                .unwrap_or(0)
        })? {
            return Ok(count);
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM context_generations WHERE engine_session_ref=?",
                [engine_session],
                |row| row.get(0),
            )?)
        })
    }

    /// The task owning the retained channel record, including revoked channels
    /// whose session failed to start. Used to place the start diagnostic.
    pub fn session_diagnostic_task(&self, channel: &str) -> CoreResult<String> {
        if let Some(task) =
            self.read_session_rows(|rows| rows.tasks_by_channel.get(channel).cloned())?
        {
            return task.ok_or_else(|| rusqlite::Error::QueryReturnedNoRows.into());
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [channel],
                |row| row.get(0),
            )?)
        })
    }

    fn read_session_rows<T>(&self, read: impl FnOnce(&SessionRows) -> T) -> CoreResult<Option<T>> {
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let (id, cache) = {
            let replica = state.replica.lock().map_err(|_| UNAVAILABLE)?;
            let id = generation(&replica.selector)?;
            let shared = replica.shared.lock().map_err(|_| UNAVAILABLE)?;
            let cache = shared
                .as_ref()
                .filter(|pos| pos.id == id)
                .map(|pos| Arc::clone(&pos.sessions))
                .unwrap_or_default();
            (id, cache)
        };
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let mut reader = cache.lock().map_err(|_| UNAVAILABLE)?;
        if let Err(error) = reader.refresh(&self.key.directory(), &id, checkout) {
            *reader = SessionReader::default();
            return Err(error);
        }
        Ok(Some(read(&reader.rows)))
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct SessionReader {
    generation: String,
    cursor: log::Cursor,
    binding: Binding,
    rows: SessionRows,
}

impl SessionReader {
    fn refresh(&mut self, root: &Path, id: &str, checkout: &str) -> CoreResult<()> {
        if self.generation != id {
            *self = Self::default();
            self.generation = id.to_owned();
        }
        let mut binding_dirty = false;
        let next = scan_changes(root, id, &self.cursor, &mut self.binding, |change| {
            match change {
                Change::Reset => {
                    self.rows = SessionRows::default();
                    binding_dirty = true;
                }
                Change::Row {
                    table,
                    columns,
                    row,
                } => self.rows.insert(table, columns, row)?,
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => {
                    binding_dirty |= matches!(table, "tasks" | "workspace_checkout_roots")
                        && (!touched.is_empty() || !rows.is_empty());
                    self.rows.remove(table, touched)?;
                    for row in rows {
                        self.rows.insert(table, columns, row)?;
                    }
                }
                Change::Activity(_) | Change::Sequences(_) => {}
            }
            Ok(())
        })?;
        if binding_dirty {
            self.binding.validate(checkout)?;
        }
        match next {
            Some(next) => self.cursor.advance(next),
            None if self.cursor.position().0 == 0 => {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            None => {}
        }
        Ok(())
    }
}

#[derive(Default)]
struct SessionRows {
    channel_keys: HashMap<i64, String>,
    tasks_by_channel: HashMap<String, String>,
    generation_keys: HashMap<i64, String>,
    generation_counts: HashMap<String, i64>,
}

impl SessionRows {
    fn insert(&mut self, table: &str, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        if !matches!(table, "trusted_channels" | "context_generations") {
            return Ok(());
        }
        let field = |name| {
            column(columns, name)
                .and_then(|index| row.get(index))
                .ok_or(INVALID)
        };
        let text = |name| match field(name)? {
            Cell::Text(value) => Ok(value.clone()),
            _ => Err(INVALID),
        };
        let Cell::Integer(key) = field("rowid")? else {
            return Err(INVALID);
        };
        if table == "trusted_channels" {
            let channel = text("channel_id")?;
            if self.channel_keys.insert(*key, channel.clone()).is_some()
                || self
                    .tasks_by_channel
                    .insert(channel, text("task_id")?)
                    .is_some()
            {
                return Err(INVALID);
            }
        } else {
            let session = text("engine_session_ref")?;
            if self.generation_keys.insert(*key, session.clone()).is_some() {
                return Err(INVALID);
            }
            let count = self.generation_counts.entry(session).or_default();
            *count = count.checked_add(1).ok_or(INVALID)?;
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if !matches!(table, "trusted_channels" | "context_generations") {
            return Ok(());
        }
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            if table == "trusted_channels" {
                if let Some(channel) = self.channel_keys.remove(key) {
                    self.tasks_by_channel.remove(&channel).ok_or(INVALID)?;
                }
            } else if let Some(session) = self.generation_keys.remove(key) {
                let count = self.generation_counts.get_mut(&session).ok_or(INVALID)?;
                *count -= 1;
                if *count == 0 {
                    self.generation_counts.remove(&session);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{journal::tests::Scratch, OpenMode};
    use crate::{ProjectKey, StoreChannel};
    use std::time::Duration;

    #[test]
    fn native_session_metadata_follows_migration_and_deltas() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let checkout = key.root().to_str().unwrap();
        let legacy = Store::open(key.clone(), OpenMode::Initialize)?;
        legacy.write(|tx| {
            tx.execute(
                "INSERT INTO tasks(id,project_root,created_at) VALUES ('task',?,'now')",
                [checkout],
            )?;
            tx.execute_batch(
                "INSERT INTO trusted_channels
                   (channel_id,secret_hash,task_id,principal_thread_id,role,owner_epoch,issued_at)
                 VALUES ('coord','hash','task','coord','coordinator',1,'now'),
                        ('worker','hash','task','worker','worker',1,'now');
                 INSERT INTO context_generations VALUES
                   ('g1','native:a:session','task',NULL,'coordinator',1,
                    'session_open','native-adapter',NULL,'now'),
                   ('g2','native:b:session','task','worker','worker',1,
                    'session_open','native-adapter',NULL,'now');",
            )?;
            Ok(())
        })?;
        let verify = |store: &Store, coord: i64, worker: i64| -> CoreResult<()> {
            assert_eq!(store.session_diagnostic_task("coord")?, "task");
            assert_eq!(
                store.session_context_generations("native:a:session")?,
                coord
            );
            assert_eq!(
                store.session_context_generations("native:b:session")?,
                worker
            );
            assert_eq!(store.session_context_generations("native:c:session")?, 0);
            Ok(())
        };
        verify(&legacy, 1, 1)?;
        drop(legacy);
        let store = Store::open_checked(
            key,
            OpenMode::Initialize,
            Duration::from_secs(2),
            Duration::from_secs(15),
            None,
            true,
        )?
        .unwrap();
        verify(&store, 1, 1)?;
        assert_eq!(store.session_diagnostic_task("worker")?, "task");

        store.write(|tx| {
            tx.execute_batch(
                "UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='coord';
                 INSERT INTO context_generations VALUES
                   ('g3','native:a:session','task',NULL,'coordinator',2,
                    'observed_compaction','native-adapter','evidence','now');",
            )?;
            Ok(())
        })?;
        verify(&store, 2, 1)?;

        store.write(|tx| {
            tx.execute_batch(
                "DELETE FROM trusted_channels WHERE channel_id='worker';
                 DELETE FROM context_generations WHERE id='g2';",
            )?;
            Ok(())
        })?;
        verify(&store, 2, 0)?;
        assert!(store.session_diagnostic_task("worker").is_err());
        Ok(())
    }
}
