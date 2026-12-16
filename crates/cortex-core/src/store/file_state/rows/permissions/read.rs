//! Read normal worker authority from the committed generation.

use super::{authority_event, worker_stage, Facts, Fields};
use crate::{
    channels::{Credential, Identity},
    store::file_state::{
        generation, log,
        rows::{binding::Binding, scan_changes, Cell, Change},
    },
    CoreError, CoreResult, Store,
};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex},
};

const TASK_LIMIT: usize = 4;
const ROW_LIMIT: usize = 1_024;
const BYTE_LIMIT: usize = 2 * 1024 * 1024;
const TABLES: &[&str] = &[
    "trusted_channels",
    "task_owners",
    "task_stopped",
    "delegation_provisioning",
    "runtime_nodes",
    "runtime_tasks",
    "runtime_events",
];

#[derive(Default)]
pub(in crate::store::file_state) struct WorkerAuthorityReaders {
    generation: String,
    tasks: VecDeque<(String, Arc<Mutex<WorkerAuthorityReader>>)>,
}

#[derive(Default)]
struct WorkerAuthorityReader {
    binding: Binding,
    cursor: log::Cursor,
    facts: Facts,
    bytes: usize,
    rows: usize,
    unsupported: bool,
}

fn row_size(columns: &[String], row: &[Cell]) -> usize {
    columns.iter().map(String::len).sum::<usize>()
        + row
            .iter()
            .map(|cell| match cell {
                Cell::Text(text) => text.len(),
                Cell::Blob(bytes) | Cell::RawText(bytes) => bytes.len(),
                _ => 0,
            })
            .sum::<usize>()
}

impl WorkerAuthorityReader {
    fn apply_row(
        &mut self,
        task: &str,
        table: &str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let fields = Fields(columns, row);
        if self.unsupported
            || !fields.is("task_id", task)?
            || table == "runtime_events" && !authority_event(fields.text("type")?)
        {
            return Ok(());
        }
        let bytes = row_size(columns, row);
        if self.rows == ROW_LIMIT || bytes > BYTE_LIMIT - self.bytes {
            self.facts = Facts::default();
            self.unsupported = true;
            return Ok(());
        }
        let key = fields.integer(if table == "runtime_events" {
            "id"
        } else {
            "rowid"
        })?;
        self.facts.insert(table, key, columns, row)?;
        self.bytes += bytes;
        self.rows += 1;
        Ok(())
    }

    fn apply(&mut self, task: &str, change: Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => {
                self.facts = Facts::default();
                self.bytes = 0;
                self.rows = 0;
                self.unsupported = false;
            }
            Change::Row {
                table,
                columns,
                row,
            } if TABLES.contains(&table) => self.apply_row(task, table, columns, row)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if TABLES.contains(&table) => {
                if let Some(tracked) = self.facts.rows.get_mut(table) {
                    for key in touched {
                        let [Cell::Integer(key)] = key.as_slice() else {
                            return Err(super::INVALID);
                        };
                        if let Some((columns, row)) = tracked.remove(key) {
                            self.rows -= 1;
                            self.bytes -= row_size(&columns, &row);
                        }
                    }
                }
                for row in rows {
                    self.apply_row(task, table, columns, row)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn refresh(&mut self, root: &Path, id: &str, project: &str, task: &str) -> CoreResult<()> {
        let mut binding = std::mem::take(&mut self.binding);
        let mut cursor = std::mem::take(&mut self.cursor);
        if let Some(next) = scan_changes(root, id, &cursor, &mut binding, |change| {
            self.apply(task, change)
        })? {
            binding.validate(project)?;
            cursor.advance(next);
        } else if cursor.position().0 == 0 {
            return Err(CoreError::Refused("file_state_log_corrupt"));
        }
        self.binding = binding;
        self.cursor = cursor;
        Ok(())
    }

    fn identity(&self, credential: &Credential) -> CoreResult<Option<Identity>> {
        if self.unsupported {
            return Ok(None);
        }
        let channel =
            self.facts
                .matching("trusted_channels", "channel_id", &credential.channel_id)?;
        if !channel.is("role", "worker")? {
            return Ok(None);
        }
        let (Some(task), Some(attempt), Some(principal), Some(assignment)) = (
            channel.text("task_id")?,
            channel.text("attempt_id")?,
            channel.text("principal_thread_id")?,
            channel.text("assignment_id")?,
        ) else {
            return Ok(None);
        };
        let provision = self.facts.matching(
            "delegation_provisioning",
            "channel_id",
            &credential.channel_id,
        )?;
        let Some(session) = provision
            .text("engine_session_ref")?
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let node = self
            .facts
            .matching("runtime_nodes", "assignment_ref", assignment)?;
        let mut identity = Identity {
            task: task.to_owned(),
            attempt: attempt.to_owned(),
            principal: principal.to_owned(),
            epoch: channel.integer("owner_epoch")?,
            role: "worker".to_owned(),
            profile: provision.text("role_id")?.map(str::to_owned),
            stage: worker_stage(node.text("stage")?).map(str::to_owned),
            read_only: false,
            assignment: Some(assignment.to_owned()),
            session: Some(session.to_owned()),
        };
        let Some((read_only, _)) = self.facts.worker_policy(credential, &identity, true)? else {
            return Ok(None);
        };
        identity.read_only = read_only;
        Ok(Some(identity))
    }
}

impl Store {
    /// Only a fully ready worker qualifies for the direct read. Session setup
    /// and other roles still require the complete channel rules.
    pub fn channel_identity(&self, credential: &Credential, ready: bool) -> CoreResult<Identity> {
        if let Some(identity) = self.file_worker_tool_identity(credential)? {
            return Ok(identity);
        }
        self.read(|db| {
            crate::channels::authenticate(db, &credential.channel_id, credential.secret(), ready)
        })
    }

    pub(in crate::store) fn file_worker_tool_identity(
        &self,
        credential: &Credential,
    ) -> CoreResult<Option<Identity>> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(None);
        };
        let task = credential.display_task();
        if task.is_empty() {
            return Ok(None);
        }
        let _access = self.access()?;
        let project = self
            .key()
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let (readers, id) = {
            let replica = state.replica.lock().map_err(|_| super::INVALID)?;
            let id = generation(&replica.selector)?;
            let readers = replica
                .shared
                .lock()
                .map_err(|_| super::INVALID)?
                .as_ref()
                .ok_or(super::INVALID)?
                .worker_authority
                .clone();
            (readers, id)
        };
        let mut readers = readers.lock().map_err(|_| super::INVALID)?;
        if readers.generation != id {
            readers.tasks.clear();
            readers.generation = id.clone();
        }
        let reader = readers
            .tasks
            .iter()
            .position(|(key, _)| key == task)
            .and_then(|index| readers.tasks.remove(index))
            .map_or_else(Arc::default, |(_, reader)| reader);
        readers.tasks.push_front((task.to_owned(), reader.clone()));
        readers.tasks.truncate(TASK_LIMIT);
        drop(readers);
        // A cold scan for one task must not serialize unrelated tool reads.
        let mut reader = reader.lock().map_err(|_| super::INVALID)?;
        if let Err(error) = reader.refresh(&self.key().directory(), &id, project, task) {
            *reader = WorkerAuthorityReader::default();
            return Err(error);
        }
        let result = reader.identity(credential);
        match result {
            Err(error) if error.code() == "channel_authority_refused" => Ok(None),
            result => result,
        }
    }
}
