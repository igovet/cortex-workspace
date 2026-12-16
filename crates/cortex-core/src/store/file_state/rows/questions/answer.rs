//! Commit a standalone permission answer and its Workspace receipt together.

use super::super::{
    column,
    notifications::NotificationReader,
    receipt_write::{next_sequence, table, WorkspaceInvalidation},
    scan::scan_generation_through,
    Batch, Cell, Change, Record, Sequences,
};
use super::{
    withdraw::{field, text_cell, Selected},
    INVALID,
};
use crate::{
    lifecycle, permission_decisions as pd, projections, workspace, CoreError, CoreResult, OpenMode,
    Store,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const OPERATION: &str = "native_desktop_answer";

#[derive(Default)]
struct AnswerFacts {
    questions: BTreeSet<i64>,
    question_limit_exceeded: bool,
    receipt: Option<(i64, String, String)>,
    max_receipt: i64,
    max_event: i64,
    native_events: BTreeSet<i64>,
    opened: BTreeMap<i64, bool>,
    sequences: Sequences,
}

fn integer(columns: &[String], row: &[Cell], name: &str) -> CoreResult<i64> {
    match field(columns, row, name)? {
        Cell::Integer(value) => Ok(*value),
        _ => Err(INVALID),
    }
}

fn text<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a str> {
    match field(columns, row, name)? {
        Cell::Text(value) => Ok(value),
        _ => Err(INVALID),
    }
}

struct PermissionAnswer<'a> {
    actor: &'a str,
    request_key: &'a str,
    task: &'a str,
    question: &'a str,
}

impl AnswerFacts {
    fn observe(
        &mut self,
        selection: &PermissionAnswer<'_>,
        table: &str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        match table {
            "pending_questions" if text(columns, row, "task_id")? == selection.task => {
                if self.questions.len() < 1001 {
                    self.questions.insert(integer(columns, row, "rowid")?);
                } else {
                    self.question_limit_exceeded = true;
                }
            }
            "runtime_requests" => {
                let rowid = integer(columns, row, "rowid")?;
                self.max_receipt = self.max_receipt.max(rowid);
                if text(columns, row, "task_id")? == selection.task
                    && text(columns, row, "actor")? == selection.actor
                    && text(columns, row, "request_key")? == selection.request_key
                {
                    if self.receipt.is_some() {
                        return Err(INVALID);
                    }
                    self.receipt = Some((
                        rowid,
                        text(columns, row, "digest")?.to_owned(),
                        text(columns, row, "result_json")?.to_owned(),
                    ));
                }
            }
            "runtime_events" => {
                let id = integer(columns, row, "id")?;
                self.max_event = self.max_event.max(id);
                if text(columns, row, "task_id")? != selection.task {
                    return Ok(());
                }
                let kind = text(columns, row, "type")?;
                if matches!(
                    kind,
                    "TASK_CREATED" | "NATIVE_TASK_ADOPTED" | "NATIVE_PERMISSION_DECISION_OPENED"
                ) {
                    let raw = text(columns, row, "payload_json")?;
                    let payload: Value = serde_json::from_str(raw)?;
                    let canonical =
                        serde_json::to_string(&payload)? == raw && !raw.contains(r"\u0000");
                    if kind == "NATIVE_PERMISSION_DECISION_OPENED" {
                        // A legacy noncanonical JSON record may be interpreted differently
                        // by the retained SQLite adapter. Let it select the version.
                        if !canonical || payload["question_id"] == selection.question {
                            self.opened.insert(id, canonical);
                        }
                    } else if canonical && payload["execution_host"] == "rust" {
                        self.native_events.insert(id);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        if matches!(
            table,
            "pending_questions" | "runtime_requests" | "runtime_events"
        ) {
            for key in touched {
                let [Cell::Integer(key)] = key.as_slice() else {
                    return Err(INVALID);
                };
                match table {
                    "pending_questions" => {
                        self.questions.remove(key);
                    }
                    "runtime_requests"
                        if self.receipt.as_ref().is_some_and(|(id, ..)| id == key) =>
                    {
                        self.receipt = None;
                    }
                    "runtime_events" => {
                        self.native_events.remove(key);
                        self.opened.remove(key);
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn file_answer_permission(
        &self,
        project: &str,
        actor: &str,
        command: &Value,
        session: Option<&str>,
    ) -> CoreResult<Option<Value>> {
        let payload = &command["payload"];
        let (Some(state), Some(execution), Some([answer])) = (
            self.file_state.as_ref(),
            payload["executionId"].as_str(),
            payload["answers"].as_array().map(Vec::as_slice),
        ) else {
            return Ok(None);
        };
        let Some(question) = answer["questionId"].as_str() else {
            return Ok(None);
        };
        // Permission IDs are generated by open_tx. Confirm the type against the row
        // below before treating a matching envelope as a permission decision.
        if !payload["batchId"].is_null()
            || !question.starts_with("np_")
            || command["target"] != format!("wd_{question}")
            || answer["decisionId"] != command["target"]
            || answer
                .get("attachments")
                .is_some_and(|value| value.as_array().is_none_or(|a| !a.is_empty()))
            || payload.get("captureQuestions").is_some()
        {
            return Ok(None);
        }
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
            .checkout_root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let logical_root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let generation = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            super::super::super::generation(&replica.selector)?
        };
        let mut notifications = NotificationReader::default();
        notifications.refresh(&root, &generation, logical_root)?;
        let cursor = notifications.cursor();
        let Some((task, draft)) = notifications.execution_task(execution) else {
            return Ok(None);
        };
        let Some(board) = (match self.file_task_detail_rows(project, actor, draft, false) {
            Ok(board) => board,
            Err(CoreError::Refused("unauthorized" | "project_inactive" | "not_found")) => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        }) else {
            return Ok(None);
        };
        if board.generation != generation || board.cursor.position() != cursor.position() {
            return Ok(None);
        }
        let [row] = board.rows.as_slice() else {
            return Ok(None);
        };
        let Some(bound_session) = row["acp_session_id"].as_str() else {
            return Ok(None);
        };
        let Some(epoch) = row["owner_epoch"].as_i64() else {
            return Ok(None);
        };
        if row["execution_id"] != execution
            || row["runtime_task_id"] != task
            || row["runtime_row"] != task
            || row["project_root"] != checkout
            || row["session_root"] != checkout
            || row["session_task"] != task
            || row["execution_epoch"] != epoch
            || session.is_some_and(|provided| provided != bound_session)
        {
            return Ok(None);
        }
        let card = projections::task_card_on(
            None,
            Some(&board.facts),
            project,
            checkout,
            row,
            true,
            false,
        )?;
        if card
            .warnings
            .iter()
            .any(|warning| warning == projections::CONTRADICTORY_EVIDENCE)
        {
            return Ok(None);
        }
        let Some(workspace) = notifications.runtime_invalidation(task)? else {
            return Ok(None);
        };
        if workspace.project != project
            || workspace.task != draft
            || workspace.execution != execution
        {
            return Ok(None);
        }
        let Ok(request_key) = workspace::control::key(command) else {
            return Ok(None);
        };
        let selection = PermissionAnswer {
            actor,
            request_key,
            task,
            question,
        };
        let mut facts = AnswerFacts::default();
        let mut rows = [
            Selected::new("pending_questions", "rowid", "id", question),
            Selected::new("workspace_projects", "rowid", "project_id", project),
            Selected::new("workspace_tasks", "sequence", "task_id", draft),
            Selected::new("workspace_executions", "rowid", "execution_id", execution),
        ];
        scan_generation_through(&root, &generation, logical_root, cursor, |change| {
            match change {
                Change::Row {
                    table,
                    columns,
                    row,
                } => {
                    facts.observe(&selection, table, columns, row)?;
                    if let Some(selected) = rows.iter_mut().find(|selected| selected.table == table)
                    {
                        selected.observe_row(columns, row)?;
                    }
                }
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows: images,
                } => {
                    facts.remove(table, touched)?;
                    for row in images {
                        facts.observe(&selection, table, columns, row)?;
                    }
                    if let Some(selected) = rows.iter_mut().find(|selected| selected.table == table)
                    {
                        selected.observe(columns, touched, images)?;
                    }
                }
                Change::Sequences(sequences) if sequences.is_some() => {
                    facts.sequences = sequences.clone()
                }
                Change::Reset => {
                    facts = AnswerFacts::default();
                    for selected in &mut rows {
                        selected.row = None;
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        let pending = &rows[0];
        let Some(mut updated) = pending.row.clone() else {
            return Ok(None);
        };
        if facts.native_events.is_empty()
            || text(&pending.columns, &updated, "task_id")? != task
            || !text(&pending.columns, &updated, "dedup_key")?.starts_with(pd::DEDUP_PREFIX)
        {
            return Ok(None);
        }
        let digest = lifecycle::request_digest(OPERATION, command)?;
        if let Some((_, recorded, result)) = facts.receipt {
            if recorded != digest {
                return Err(CoreError::Refused("payload_conflict"));
            }
            return Ok(Some(serde_json::from_str(&result)?));
        }
        if text(&pending.columns, &updated, "status")? != "open"
            || command["ownerEpoch"] != epoch.to_string()
            || payload["acpSessionId"] != bound_session
            || row["state"] == "PAUSED"
            || facts.question_limit_exceeded
            || facts.questions.len() > 1000
        {
            return Ok(None);
        }
        let version = match facts.opened.last_key_value() {
            Some((version, true)) => *version,
            Some((_, false)) => return Ok(None),
            None => workspace.execution_version,
        }
        .to_string();
        if answer["expectedVersion"] != version || command["expectedVersion"] != version {
            return Ok(None);
        }
        let allow = if answer["optionId"] == pd::option_id(question, pd::ALLOW) {
            true
        } else if answer["optionId"] == pd::option_id(question, pd::DENY) {
            false
        } else {
            return Ok(None);
        };
        let label = if allow { pd::ALLOW } else { pd::DENY };
        if !answer["text"].as_str().unwrap_or("").is_empty() && answer["text"] != label {
            return Ok(None);
        }
        let Some(mut sequences) = facts.sequences else {
            return Ok(None);
        };
        if sequences
            .iter()
            .find(|(_, name, _)| name == "runtime_events")
            .is_some_and(|(_, _, seq)| *seq < facts.max_event)
        {
            return Ok(None);
        }
        let Some(receipt_rowid) = facts.max_receipt.checked_add(1) else {
            return Ok(None);
        };
        let event_id = next_sequence(&mut sequences, facts.max_event)?;
        let now = crate::now();
        for (name, value) in [
            ("status", "answered"),
            ("answer_text", if allow { pd::ALLOWED } else { pd::DENIED }),
            ("answer_source", pd::SOURCE),
            ("answered_at", &now),
        ] {
            updated[column(&pending.columns, name).ok_or(INVALID)?] = text_cell(value);
        }
        let result = workspace::receipt(
            command,
            "recorded",
            &format!("wd_{question}"),
            workspace.execution_version,
        );
        let mut tables = WorkspaceInvalidation {
            project: &rows[1].image(&[
                "rowid",
                "project_id",
                "project_root",
                "activated_by",
                "activated_at",
                "version",
            ])?,
            task: &rows[2].image(&[
                "sequence",
                "task_id",
                "project_id",
                "description",
                "version",
                "execution_id",
                "created_at",
            ])?,
            execution: &rows[3].image(&[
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
        .rows(task)?;
        tables.extend([
            table(
                "pending_questions",
                &pending
                    .columns
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                vec![vec![field(&pending.columns, &updated, "rowid")?.clone()]],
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
                    text_cell("NATIVE_PERMISSION_DECISION_ANSWERED"),
                    text_cell("runtime"),
                    text_cell(&json!({"question_id":question,"allowed":allow}).to_string()),
                    text_cell(&now),
                ]],
            ),
            table(
                "runtime_requests",
                &[
                    "rowid",
                    "task_id",
                    "request_key",
                    "actor",
                    "operation",
                    "digest",
                    "result_json",
                ],
                vec![],
                vec![vec![
                    Cell::Integer(receipt_rowid),
                    text_cell(task),
                    text_cell(request_key),
                    text_cell(actor),
                    text_cell(OPERATION),
                    text_cell(&digest),
                    text_cell(&result.to_string()),
                ]],
            ),
        ]);
        tables.sort_by(|left, right| left.name.cmp(&right.name));
        let batch = Batch {
            snapshot: false,
            tables,
            sequences: Some(sequences),
        };
        Ok(self
            .publish_file_change(&generation, cursor, &batch)?
            .then_some(result))
    }
}
