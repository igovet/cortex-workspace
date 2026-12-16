//! Committed review and verification markers used by the verifier entry gate.

use super::{binding::Binding, column, scan_changes, Cell, Change, Record};
use crate::{
    lifecycle::{completion, domain},
    ownership::{self, OwnerEpoch},
    store::file_state::{generation, log},
    CoreError, CoreResult, Store, TaskState,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

impl Store {
    /// Read the committed verifier entry gate. The outer option is present
    /// only for the active verification revision. The inner option carries
    /// its environment wait, when one is in force.
    pub fn verification_entry(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
    ) -> CoreResult<Option<Option<Value>>> {
        let Some(state) = &self.file_state else {
            return self.read(|db| {
                ownership::check_tx(db, task, owner)?;
                if domain::task_tx(db, task)? != (TaskState::Verifying, revision) {
                    return Ok(None);
                }
                Ok(Some(completion::verification_wait_tx(db, task)?))
            });
        };
        let _access = self.access()?;
        let (shared, id) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == id)
            .and_then(|pos| pos.verification.take())
            .unwrap_or_default();
        reader.refresh(&self.key.directory(), &id, root, task)?;
        let result = reader.rows.entry(owner, revision);
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == id && pos.verification.is_none())
        {
            position.verification = Some(reader);
        }
        result
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct VerificationReader {
    key: Option<(PathBuf, String, String, String)>,
    cursor: log::Cursor,
    binding: Binding,
    rows: VerificationRows,
}

impl VerificationReader {
    fn refresh(
        &mut self,
        root: &Path,
        generation: &str,
        project: &str,
        task: &str,
    ) -> CoreResult<()> {
        if !self
            .key
            .as_ref()
            .is_some_and(|(r, g, p, t)| r == root && g == generation && p == project && t == task)
        {
            *self = Self::default();
            self.key = Some((
                root.to_owned(),
                generation.to_owned(),
                project.to_owned(),
                task.to_owned(),
            ));
        }
        let mut binding_dirty = false;
        let next = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| {
                match change {
                    Change::Reset => {
                        self.rows = VerificationRows::default();
                        binding_dirty = true;
                    }
                    Change::Row {
                        table,
                        columns,
                        row,
                    } => self.rows.insert(task, table, Fields(columns, row))?,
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
                            self.rows.insert(task, table, Fields(columns, row))?;
                        }
                    }
                    Change::Activity(_) | Change::Sequences(_) => {}
                }
                Ok(())
            },
        )?;
        match next {
            Some(next) => {
                if binding_dirty {
                    self.binding.validate(project)?;
                }
                self.cursor.advance(next);
            }
            None if self.cursor.position().0 == 0 => {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            None => {}
        }
        Ok(())
    }
}

#[derive(Default)]
struct VerificationRows {
    owner: Option<(i64, OwnerEpoch)>,
    task: Option<(i64, String, i64)>,
    // Store only the matching task's relevant marker IDs. An outcome or
    // review marker needs no payload. Retain prior markers for exact deletes.
    markers: BTreeMap<i64, Option<String>>,
}

impl VerificationRows {
    fn entry(&self, owner: &OwnerEpoch, revision: i64) -> CoreResult<Option<Option<Value>>> {
        if self.owner.as_ref().map(|(_, owner)| owner) != Some(owner) {
            return Err(CoreError::Refused("stale_owner"));
        }
        let (_, state, current_revision) = self
            .task
            .as_ref()
            .ok_or(CoreError::Refused("unknown_task"))?;
        if state.parse::<TaskState>().map_err(CoreError::Refused)? != TaskState::Verifying
            || *current_revision != revision
        {
            return Ok(None);
        }
        let wait = self
            .markers
            .last_key_value()
            .and_then(|(id, raw)| raw.as_deref().map(|raw| (*id, raw)))
            .map(|(id, raw)| completion::verification_wait_payload(id, raw, revision))
            .transpose()?
            .flatten();
        Ok(Some(wait))
    }

    fn insert(&mut self, task: &str, table: &str, row: Fields<'_>) -> CoreResult<()> {
        if !matches!(table, "task_owners" | "runtime_tasks" | "runtime_events")
            || row.text("task_id")? != task
        {
            return Ok(());
        }
        let duplicate = match table {
            "task_owners" => self
                .owner
                .replace((
                    row.integer("rowid")?,
                    OwnerEpoch {
                        owner: row.text("owner_ref")?.to_owned(),
                        epoch: row.integer("epoch")?,
                    },
                ))
                .is_some(),
            "runtime_tasks" => self
                .task
                .replace((
                    row.integer("rowid")?,
                    row.text("state")?.to_owned(),
                    row.integer("revision")?,
                ))
                .is_some(),
            "runtime_events" => {
                let payload = match row.text("type")? {
                    "VERIFICATION_ENVIRONMENT_WAIT" => Some(row.text("payload_json")?.to_owned()),
                    "VERIFICATION_PASSED"
                    | "VERIFICATION_FAILED"
                    | "VERIFICATION_REVISED"
                    | "PLAN_ACCEPTED"
                    | "REVIEW_STARTED"
                    | "TASK_REOPENED" => None,
                    _ => return Ok(()),
                };
                self.markers.insert(row.integer("id")?, payload).is_some()
            }
            _ => unreachable!(),
        };
        if duplicate {
            return Err(INVALID);
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if !matches!(table, "task_owners" | "runtime_tasks" | "runtime_events") {
            return Ok(());
        }
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            match table {
                "task_owners" if self.owner.as_ref().is_some_and(|owner| owner.0 == *key) => {
                    self.owner = None;
                }
                "runtime_tasks" if self.task.as_ref().is_some_and(|task| task.0 == *key) => {
                    self.task = None;
                }
                "runtime_events" => {
                    self.markers.remove(key);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|i| self.1.get(i))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        match self.get(name)? {
            Cell::Text(value) => Ok(value),
            _ => Err(INVALID),
        }
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::journal::tests::Scratch, OpenMode, ProjectKey, StoreChannel};
    use std::time::Duration;

    #[test]
    fn verification_gate_matches_legacy_and_replays_review_markers() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let legacy = Store::open(key.clone(), OpenMode::Initialize)?;
        let owner = legacy.write(|tx| {
            let root = key.root().to_str().unwrap();
            for task in ["target", "other"] {
                tx.execute(
                    "INSERT INTO tasks(id,project_root,created_at) VALUES (?,?,'now')",
                    (task, root),
                )?;
                tx.execute(
                    "INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
                     VALUES (?,'VERIFYING',1,'test','now','now')",
                    [task],
                )?;
            }
            tx.execute_batch(
                r#"INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
                   ('target','VERIFICATION_ENVIRONMENT_WAIT','runtime','{"revision":1,"retry_not_before":42}','now'),
                   ('other','REVIEW_STARTED','runtime','{}','now');"#,
            )?;
            ownership::acquire_tx(tx, "target", "owner", None)
        })?;
        let expected = legacy.verification_entry("target", &owner, 1)?;
        assert_eq!(expected.as_ref().unwrap().as_ref().unwrap()["id"], 1);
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
        assert_eq!(store.verification_entry("target", &owner, 1)?, expected);
        assert_eq!(store.verification_entry("target", &owner, 2)?, None);

        store.write(|tx| {
            tx.execute_batch(
                "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                 VALUES ('target','REVIEW_STARTED','runtime','{}','now');",
            )?;
            Ok(())
        })?;
        assert_eq!(store.verification_entry("target", &owner, 1)?, Some(None));

        let next = store.write(|tx| {
            tx.execute_batch(
                "DELETE FROM runtime_events WHERE task_id='target' AND type='REVIEW_STARTED';",
            )?;
            ownership::acquire_tx(tx, "target", "next", Some(owner.epoch))
        })?;
        assert_eq!(
            store
                .verification_entry("target", &owner, 1)
                .unwrap_err()
                .code(),
            "stale_owner",
        );
        assert_eq!(store.verification_entry("target", &next, 1)?, expected);
        Ok(())
    }
}
