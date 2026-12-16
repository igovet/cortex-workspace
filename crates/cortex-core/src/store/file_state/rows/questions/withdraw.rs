//! Publish the exact question update and withdrawal event as one file commit.

use super::super::{
    column,
    notifications::NotificationReader,
    receipt_write::{next_sequence, table, WorkspaceInvalidation},
    scan::scan_generation_through,
    Batch, Cell, Change, Record, Sequences,
};
use super::INVALID;
use crate::{permission_decisions, CoreError, CoreResult, OpenMode, Store};
use serde_json::json;

pub(super) struct Selected {
    pub(super) table: &'static str,
    key: &'static str,
    selector: &'static str,
    value: String,
    pub(super) columns: Vec<String>,
    pub(super) row: Option<Record>,
}

impl Selected {
    pub(super) fn new(table: &'static str, key: &'static str, selector: &'static str, value: &str) -> Self {
        Self {
            table,
            key,
            selector,
            value: value.to_owned(),
            columns: Vec::new(),
            row: None,
        }
    }

    pub(super) fn observe(
        &mut self,
        columns: &[String],
        touched: &[Record],
        rows: &[Record],
    ) -> CoreResult<()> {
        if let Some(row) = &self.row {
            let key = field(&self.columns, row, self.key)?;
            if touched
                .iter()
                .any(|ids| ids.as_slice() == std::slice::from_ref(key))
            {
                self.row = None;
            }
        }
        for row in rows {
            self.observe_row(columns, row)?;
        }
        Ok(())
    }

    pub(super) fn image(&self, columns: &[&str]) -> CoreResult<Record> {
        let row = self.row.as_ref().ok_or(INVALID)?;
        columns
            .iter()
            .map(|name| field(&self.columns, row, name).cloned())
            .collect()
    }
}

pub(super) fn field<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a Cell> {
    column(columns, name)
        .and_then(|index| row.get(index))
        .ok_or(INVALID)
}

impl Store {
    /// Withdraw one permission card. The outer None directs callers to the
    /// existing transaction for a format-12 store or a lost publication race.
    /// Without an explicit reason, infer the reason from the same commit.
    pub fn file_withdraw_permission(
        &self,
        task: &str,
        question: &str,
        reason: Option<&str>,
    ) -> CoreResult<Option<bool>> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(None);
        };
        if self.read_lane
            || matches!(
                self.mode,
                OpenMode::LiveReadOnly | OpenMode::InspectImmutable
            )
        {
            return Err(CoreError::Refused("storage_read_lane"));
        }
        let _access = self.access()?;
        let root = self.key.directory();
        let checkout = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let id = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            super::super::super::generation(&replica.selector)?
        };
        let mut notifications = NotificationReader::default();
        notifications.refresh(&root, &id, checkout)?;
        let workspace = notifications.runtime_invalidation(task)?;
        let mut rows = vec![
            Selected::new("pending_questions", "rowid", "id", question),
            Selected::new("runtime_tasks", "rowid", "task_id", task),
        ];
        if let Some(workspace) = &workspace {
            rows.extend([
                Selected::new(
                    "workspace_projects",
                    "rowid",
                    "project_id",
                    &workspace.project,
                ),
                Selected::new("workspace_tasks", "sequence", "task_id", &workspace.task),
                Selected::new(
                    "workspace_executions",
                    "rowid",
                    "execution_id",
                    &workspace.execution,
                ),
            ]);
        }
        let cursor = notifications.cursor();
        let mut sequences: Sequences = None;
        let mut max_event = 0;
        scan_generation_through(&root, &id, checkout, cursor, |change| {
            let (name, columns, touched, images) = match change {
                Change::Row {
                    table,
                    columns,
                    row,
                } => {
                    // The snapshot callback supplies a slice, so pass it directly.
                    if table == "runtime_events" {
                        observe_event(columns, row, &mut max_event)?;
                    } else if let Some(selection) = rows.iter_mut().find(|row| row.table == table) {
                        selection.observe_row(columns, row)?;
                    }
                    return Ok(());
                }
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => (table, columns, touched, rows),
                Change::Sequences(current) => {
                    if current.is_some() {
                        sequences = current.clone();
                    }
                    return Ok(());
                }
                Change::Reset => {
                    for row in &mut rows {
                        row.row = None;
                    }
                    sequences = None;
                    max_event = 0;
                    return Ok(());
                }
                _ => return Ok(()),
            };
            if name == "runtime_events" {
                for image in images {
                    observe_event(columns, image, &mut max_event)?;
                }
            } else if let Some(selection) = rows.iter_mut().find(|row| row.table == name) {
                selection.observe(columns, touched, images)?;
            }
            Ok(())
        })?;
        let pending = &rows[0];
        let Some(mut updated) = pending.row.clone() else {
            return Ok(Some(false));
        };
        let text = |name| match field(&pending.columns, &updated, name)? {
            Cell::Text(value) => Ok(value.as_str()),
            _ => Err(INVALID),
        };
        if text("status")? != "open" || text("task_id")? != task {
            return Ok(Some(false));
        }
        if !text("dedup_key")?.starts_with(permission_decisions::DEDUP_PREFIX) {
            // Preserve the legacy SQL LIKE predicate for older rows with a
            // noncanonical prefix.
            return Ok(None);
        }
        let task_state = rows[1].image(&["state"])?;
        let [Cell::Text(task_state)] = task_state.as_slice() else {
            return Err(INVALID);
        };
        let reason =
            reason.unwrap_or_else(|| permission_decisions::waiter_drop_reason(Some(task_state)));
        let Some(mut sequences) = sequences else {
            return Err(INVALID);
        };
        if sequences
            .iter()
            .find(|(_, name, _)| name == "runtime_events")
            .is_some_and(|(_, _, seq)| *seq < max_event)
        {
            return Ok(None);
        }
        let event_id = next_sequence(&mut sequences, max_event)?;
        let key = field(&pending.columns, &updated, "rowid")?.clone();
        let now = crate::now();
        updated[column(&pending.columns, "status").ok_or(INVALID)?] = text_cell("withdrawn");
        updated[column(&pending.columns, "answered_at").ok_or(INVALID)?] = text_cell(&now);
        let pending_columns: Vec<_> = pending.columns.iter().map(String::as_str).collect();
        let payload = json!({"question_id":question,"reason":reason});
        let mut tables = vec![
            table(
                "pending_questions",
                &pending_columns,
                vec![vec![key]],
                vec![updated],
            ),
            table(
                "runtime_events",
                &[
                    "id",
                    "task_id",
                    "type",
                    "actor",
                    "payload_json",
                    "created_at",
                ],
                vec![],
                vec![vec![
                    Cell::Integer(event_id),
                    text_cell(task),
                    text_cell("NATIVE_PERMISSION_DECISION_WITHDRAWN"),
                    text_cell("runtime"),
                    text_cell(&serde_json::to_string(&payload)?),
                    text_cell(&now),
                ]],
            ),
        ];
        if workspace.is_some() {
            tables.extend(
                WorkspaceInvalidation {
                    project: &rows[2].image(&[
                        "rowid",
                        "project_id",
                        "project_root",
                        "activated_by",
                        "activated_at",
                        "version",
                    ])?,
                    task: &rows[3].image(&[
                        "sequence",
                        "task_id",
                        "project_id",
                        "description",
                        "version",
                        "execution_id",
                        "created_at",
                    ])?,
                    execution: &rows[4].image(&[
                        "rowid",
                        "execution_id",
                        "task_id",
                        "runtime_task_id",
                        "acp_session_id",
                        "owner_epoch",
                        "version",
                        "bound_at",
                    ])?,
                    notifications: &notifications,
                }
                .rows(task)?,
            );
        }
        tables.sort_by(|left, right| left.name.cmp(&right.name));
        let batch = Batch {
            snapshot: false,
            tables,
            sequences: Some(sequences),
        };
        Ok(self
            .publish_file_change(&id, cursor, &batch)?
            .then_some(true))
    }
}

impl Selected {
    pub(super) fn observe_row(&mut self, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let Cell::Text(value) = field(columns, row, self.selector)? else {
            return Err(INVALID);
        };
        if value == &self.value {
            if self.row.is_some() {
                return Err(INVALID);
            }
            self.columns = columns.to_vec();
            self.row = Some(row.to_vec());
        }
        Ok(())
    }
}

fn observe_event(columns: &[String], row: &[Cell], max: &mut i64) -> CoreResult<()> {
    let Cell::Integer(id) = field(columns, row, "id")? else {
        return Err(INVALID);
    };
    *max = (*max).max(*id);
    Ok(())
}

pub(super) fn text_cell(text: &str) -> Cell {
    Cell::Text(text.to_owned())
}
