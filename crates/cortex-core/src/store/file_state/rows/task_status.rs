//! Point reads of runtime status from a committed generation.
use super::{binding::Binding, column, scan_changes, scan_generation, Cell, Change};
use crate::store::{
    file_state::{self, log},
    Store,
};
use crate::{CoreError, CoreResult, TaskState};
use rusqlite::OptionalExtension;
use std::path::{Path, PathBuf};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
type Status = (i64, String, bool);

#[derive(Clone, Copy)]
struct Query<'a> {
    task: &'a str,
    assignment: Option<&'a str>,
}

impl Query<'_> {
    fn table(&self) -> &'static str {
        if self.assignment.is_some() {
            "runtime_nodes"
        } else {
            "runtime_tasks"
        }
    }

    fn insert(
        &self,
        current: &mut Option<(i64, Status)>,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let field = |name| {
            column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        let Cell::Text(task) = field("task_id")? else {
            return Err(INVALID);
        };
        if task != self.task {
            return Ok(());
        }
        let (state, result_recorded) = if let Some(assignment) = self.assignment {
            match field("assignment_ref")? {
                Cell::Text(value) if value == assignment => {}
                Cell::Text(_) | Cell::Null => return Ok(()),
                _ => return Err(INVALID),
            }
            let recorded = match field("result_json")? {
                Cell::Text(_) => true,
                Cell::Null => false,
                _ => return Err(INVALID),
            };
            (field("status")?, recorded)
        } else {
            (field("state")?, false)
        };
        let (Cell::Integer(key), Cell::Integer(revision), Cell::Text(state)) =
            (field("rowid")?, field("revision")?, state)
        else {
            return Err(INVALID);
        };
        if current
            .replace((*key, (*revision, state.clone(), result_recorded)))
            .is_some()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn observe(&self, current: &mut Option<(i64, Status)>, change: Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *current = None,
            Change::Row {
                table,
                columns,
                row,
            } if table == self.table() => {
                self.insert(current, columns, row)?;
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if table == self.table() => {
                for key in touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    if current.as_ref().is_some_and(|(id, _)| id == key) {
                        *current = None;
                    }
                }
                for row in rows {
                    self.insert(current, columns, row)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Keep only the selected runtime row and the verified generation cursor.
#[derive(Default)]
pub(in crate::store::file_state) struct StatusReader {
    key: Option<(PathBuf, String, String, String, Option<String>)>,
    binding: Binding,
    cursor: log::Cursor,
    current: Option<(i64, Status)>,
}

impl StatusReader {
    fn read(
        &mut self,
        root: &Path,
        generation: &str,
        project: &str,
        query: Query<'_>,
    ) -> CoreResult<Option<Status>> {
        if !self.key.as_ref().is_some_and(|(r, g, p, t, a)| {
            r == root
                && g == generation
                && p == project
                && t == query.task
                && a.as_deref() == query.assignment
        }) {
            *self = Self::default();
            self.key = Some((
                root.to_owned(),
                generation.to_owned(),
                project.to_owned(),
                query.task.to_owned(),
                query.assignment.map(str::to_owned),
            ));
        }
        if self.cursor.position().0 == 0 {
            let (binding, cursor) = scan_generation(root, generation, project, |change| {
                query.observe(&mut self.current, change)
            })?;
            self.binding = binding;
            self.cursor = cursor;
            return Ok(self.current.as_ref().map(|(_, status)| status.clone()));
        }
        let mut binding_changed = false;
        let next = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| {
                binding_changed |= match &change {
                    Change::Reset => true,
                    Change::Delta {
                        table,
                        touched,
                        rows,
                        ..
                    } => {
                        matches!(*table, "tasks" | "workspace_checkout_roots")
                            && (!touched.is_empty() || !rows.is_empty())
                    }
                    _ => false,
                };
                query.observe(&mut self.current, change)
            },
        )
        .and_then(|next| {
            if binding_changed {
                self.binding.validate(project)?;
            }
            Ok(next)
        });
        match next {
            Ok(Some(next)) => self.cursor.advance(next),
            Ok(None) => {}
            Err(error) => {
                *self = Self::default();
                return Err(error);
            }
        }
        Ok(self.current.as_ref().map(|(_, status)| status.clone()))
    }
}

impl Store {
    fn file_runtime_status(&self, query: Query<'_>) -> CoreResult<Option<Status>> {
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        let _access = self.access()?;
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let (shared, generation) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (
                replica.shared.clone(),
                file_state::generation(&replica.selector)?,
            )
        };
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .and_then(|pos| {
                let slot = pos.status.iter().position(|reader| {
                    reader.key.as_ref().is_some_and(|(_, _, _, t, a)| {
                        t == query.task && a.as_deref() == query.assignment
                    })
                })?;
                pos.status.remove(slot)
            })
            .unwrap_or_default();
        let result = reader.read(&self.key.directory(), &generation, root, query)?;
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == generation)
        {
            if !position.status.iter().any(|entry| entry.key == reader.key) {
                position.status.push_front(reader);
                position.status.truncate(16);
            }
        }
        Ok(result)
    }

    /// The committed task state and plan revision. Transactional decisions
    /// should use `lifecycle::domain::task_tx` in the same transaction as the decision.
    pub fn runtime_task_status(&self, task: &str) -> CoreResult<(TaskState, i64)> {
        if self.file_state.is_none() {
            return self.read(|db| crate::lifecycle::domain::task_tx(db, task));
        }
        let (revision, state, _) = self
            .file_runtime_status(Query {
                task,
                assignment: None,
            })?
            .ok_or(CoreError::Refused("unknown_task"))?;
        Ok((state.parse().map_err(CoreError::Refused)?, revision))
    }

    /// One exact assignment's plan revision, status, and whether it has a recorded result.
    pub fn runtime_worker_status(
        &self,
        task: &str,
        assignment: &str,
    ) -> CoreResult<Option<(i64, String, bool)>> {
        if self.file_state.is_none() {
            return self.read(|db| {
                Ok(db
                    .query_row(
                        "SELECT revision,status,result_json IS NOT NULL FROM runtime_nodes
                     WHERE task_id=? AND assignment_ref=?",
                        (task, assignment),
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?)
            });
        }
        self.file_runtime_status(Query {
            task,
            assignment: Some(assignment),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::journal::tests::Scratch;

    #[test]
    fn status_tracks_commit_replacement_and_exact_assignment() -> CoreResult<()> {
        let root = Scratch::new();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let snapshot = br#"{"snapshot":true,"tables":[{"name":"runtime_nodes","columns":["rowid","task_id","revision","status","assignment_ref","result_json"],"touched":[],"rows":[[{"integer":7},{"text":"t"},{"integer":1},{"text":"running"},{"text":"a"},"null"]]},{"name":"runtime_tasks","columns":["rowid","task_id","revision","state"],"touched":[],"rows":[[{"integer":3},{"text":"t"},{"integer":1},{"text":"EXECUTING"}]]}],"sequences":null}"#;
        let delta = br#"{"snapshot":false,"tables":[{"name":"runtime_nodes","columns":["rowid","task_id","revision","status","assignment_ref","result_json"],"touched":[[{"integer":7}]],"rows":[[{"integer":7},{"text":"t"},{"integer":1},{"text":"completed"},{"text":"a"},{"text":"{}"}]]},{"name":"runtime_tasks","columns":["rowid","task_id","revision","state"],"touched":[[{"integer":3}]],"rows":[[{"integer":3},{"text":"t"},{"integer":1},{"text":"REVIEWING"}]]}],"sequences":null}"#;
        let replace = br#"{"snapshot":false,"tables":[{"name":"runtime_nodes","columns":["rowid","task_id","revision","status","assignment_ref","result_json"],"touched":[[{"integer":7}]],"rows":[[{"integer":7},{"text":"t"},{"integer":2},{"text":"running"},{"text":"b"},"null"]]}],"sequences":null}"#;
        let mut cursor = log::create(&root.0, &generation, snapshot)?;
        let mut task_reader = StatusReader::default();
        let mut worker_reader = StatusReader::default();
        let read = |reader: &mut StatusReader, task, assignment| {
            reader.read(&root.0, &generation, "/test", Query { task, assignment })
        };
        assert_eq!(
            read(&mut task_reader, "t", None)?,
            Some((1, "EXECUTING".into(), false))
        );
        assert_eq!(
            read(&mut worker_reader, "t", Some("a"))?,
            Some((1, "running".into(), false))
        );
        log::append(&root.0, &generation, &mut cursor, delta)?;
        assert_eq!(
            read(&mut task_reader, "t", None)?,
            Some((1, "REVIEWING".into(), false))
        );
        assert_eq!(
            read(&mut worker_reader, "t", Some("a"))?,
            Some((1, "completed".into(), true))
        );
        log::append(&root.0, &generation, &mut cursor, replace)?;
        assert_eq!(read(&mut worker_reader, "t", Some("a"))?, None);
        assert_eq!(
            read(&mut worker_reader, "t", Some("b"))?,
            Some((2, "running".into(), false))
        );
        assert_eq!(read(&mut worker_reader, "peer", Some("b"))?, None);
        Ok(())
    }
}
