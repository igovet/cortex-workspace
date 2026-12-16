//! Row effects of settling one live read-only worker command with a known exit code.
//! The publisher supplies current facts obtained under the file-state write
//! fence. Any unsupported case returns without staging a delta.

use super::{
    binding::Binding,
    column,
    draft_keys::DraftKeys,
    notifications::{NotificationReader, RuntimeInvalidation},
    scan_changes, Batch, Cell, Change, Record, Sequences, TableRows,
};
use crate::{
    store::file_state::{generation, log},
    CoreError, CoreResult, OpenMode, Store,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

#[path = "receipt_bounds.rs"]
mod bounds;
use bounds::{HighestKeys, Seen};

const CACHED_TASKS: usize = 4;
const CACHED_COMMANDS: usize = 32;
const MAX_CAPTURE_BYTES: usize = 32 * 1024;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const BLOCK_BYTES: u64 = 65_536;

/// Observations from a finished live supervisor and its sealed output.
pub struct ExitedReceipt<'a> {
    pub task: &'a str,
    pub channel: &'a str,
    pub request: &'a str,
    pub handle: &'a Value,
    pub receipt: &'a Value,
    pub observation: &'a Value,
    pub sha256: &'a str,
    pub size: u64,
    pub blocks: &'a [[u8; 32]],
    pub created_at: &'a str,
}

pub(super) struct CommittedSettlement<'a> {
    // All row images use the schema declaration order and include the implicit
    // rowid where applicable. These facts must come from the same commit.
    pub request: &'a [Cell],
    pub start: &'a [Cell],
    pub open: &'a [Cell],
    pub worker: bool,
    pub has_other_request_or_outcome: bool,
    pub has_output: bool,
    pub open_commands_dirty: bool,
    pub max_event_id: i64,
    pub max_output_rowid: Option<i64>,
    pub sequences: &'a Sequences,
    pub workspace: Option<WorkspaceInvalidation<'a>>,
}

pub(super) struct WorkspaceInvalidation<'a> {
    pub project: &'a [Cell],
    pub task: &'a [Cell],
    pub execution: &'a [Cell],
    pub notifications: &'a NotificationReader,
}

pub(super) fn table(
    name: &str,
    columns: &[&str],
    touched: Vec<Record>,
    rows: Vec<Record>,
) -> TableRows {
    TableRows {
        name: name.to_owned(),
        columns: columns.iter().map(|name| (*name).to_owned()).collect(),
        touched,
        rows,
    }
    .canonical()
}

fn text(value: &str) -> Cell {
    Cell::Text(value.to_owned())
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RecordedIdentity {
    #[serde(rename = "ref")]
    reference: Value,
    tool_call_ref: Value,
    complete: Value,
    settled: Value,
    receipt: Option<ReceiptIdentity>,
    reply: Option<ReplyIdentity>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReceiptIdentity {
    tool_call_ref: Value,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ReplyIdentity {
    #[serde(rename = "structuredContent")]
    content: Option<ReceiptIdentity>,
}

fn recorded_identity(raw: &str) -> CoreResult<RecordedIdentity> {
    // Refuse ambiguous keys before consulting a command identity. SQLite's
    // JSON path lookup and serde Value access need not pick the same one.
    serde_json::from_str(raw).map_err(|_| CoreError::Refused("command_record_shape"))
}

pub(super) fn next_sequence(
    sequences: &mut Vec<(i64, String, i64)>,
    max_event_id: i64,
) -> CoreResult<i64> {
    if let Some((_, _, current)) = sequences
        .iter_mut()
        .find(|(_, name, _)| name == "runtime_events")
    {
        *current = (*current).max(max_event_id).checked_add(1).ok_or(INVALID)?;
        return Ok(*current);
    }
    let id = max_event_id.max(0).checked_add(1).ok_or(INVALID)?;
    let rowid = sequences
        .last()
        .map_or(0, |row| row.0)
        .checked_add(1)
        .ok_or(INVALID)?;
    sequences.push((rowid, "runtime_events".to_owned(), id));
    Ok(id)
}

fn next_version(version: i64) -> CoreResult<i64> {
    version
        .checked_add(1)
        .filter(|next| *next > 1)
        .ok_or(INVALID)
}

impl WorkspaceInvalidation<'_> {
    pub(super) fn rows(self, runtime_task: &str) -> CoreResult<Vec<TableRows>> {
        let [project_rowid @ Cell::Integer(_), Cell::Text(project), Cell::Text(_), Cell::Text(_), Cell::Text(_), Cell::Integer(project_version)] =
            self.project
        else {
            return Err(INVALID);
        };
        let [task_sequence @ Cell::Integer(_), Cell::Text(task), Cell::Text(task_project), Cell::Text(_), Cell::Integer(task_version), _, Cell::Text(_)] =
            self.task
        else {
            return Err(INVALID);
        };
        let [execution_rowid @ Cell::Integer(_), Cell::Text(execution), Cell::Text(bound_task), Cell::Text(bound_runtime), Cell::Text(_), Cell::Integer(_), Cell::Integer(execution_version), Cell::Text(_)] =
            self.execution
        else {
            return Err(INVALID);
        };
        if task_project != project || bound_task != task || bound_runtime != runtime_task {
            return Err(INVALID);
        }

        let project_version = next_version(*project_version)?;
        let task_version = next_version(*task_version)?;
        let execution_version = next_version(*execution_version)?;
        let mut project_row = self.project.to_vec();
        project_row[5] = Cell::Integer(project_version);
        let mut task_row = self.task.to_vec();
        task_row[4] = Cell::Integer(task_version);
        let mut execution_row = self.execution.to_vec();
        execution_row[6] = Cell::Integer(execution_version);

        let mut rows = self.notifications.draft_outbox(
            project,
            &[
                (task, "task", task_version),
                (execution, "execution", execution_version),
            ],
        )?;
        rows.extend([
            table(
                "workspace_projects",
                &[
                    "rowid",
                    "project_id",
                    "project_root",
                    "activated_by",
                    "activated_at",
                    "version",
                ],
                vec![vec![project_rowid.clone()]],
                vec![project_row],
            ),
            table(
                "workspace_tasks",
                &[
                    "sequence",
                    "task_id",
                    "project_id",
                    "description",
                    "version",
                    "execution_id",
                    "created_at",
                ],
                vec![vec![task_sequence.clone()]],
                vec![task_row],
            ),
            table(
                "workspace_executions",
                &[
                    "rowid",
                    "execution_id",
                    "task_id",
                    "runtime_task_id",
                    "acp_session_id",
                    "owner_epoch",
                    "version",
                    "bound_at",
                ],
                vec![vec![execution_rowid.clone()]],
                vec![execution_row],
            ),
        ]);
        Ok(rows)
    }
}

/// Stage the journal, open-command deletion, sealed output and Workspace
/// invalidation in the same delta. None leaves the caller on its usual
/// transaction path and no rows have been published.
pub(super) fn stage(
    write: ExitedReceipt<'_>,
    committed: CommittedSettlement<'_>,
) -> CoreResult<Option<Batch>> {
    let Some(reference) = write.handle["reference"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let Some(output) = write.handle["id"]
        .as_str()
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let Some(filename) = write.handle["output"].as_str().filter(|value| {
        !value.is_empty() && *value != "." && *value != ".." && !value.contains(['/', '\0'])
    }) else {
        return Ok(None);
    };
    let Some(exit_code) = write.receipt["exit_code"]
        .as_i64()
        .filter(|code| (0..=255).contains(code))
    else {
        return Ok(None);
    };
    if !committed.worker
        || committed.has_other_request_or_outcome
        || committed.has_output
        || committed.open_commands_dirty
        || write.handle["profile"] != "read_only"
        || !write.handle["checkout"].is_null()
        || !write.handle["work_set"].is_null()
        || write.receipt["large_output_id"] != output
        || write.receipt["byte_count"] != write.size
        || !write.receipt["checkout"].is_null()
        || write.observation["argv"] != write.receipt["argv"]
        || write.observation["large_output_id"] != output
        || write.observation.get("output").is_some()
        || [write.receipt, write.observation].into_iter().any(|value| {
            value["tool_call_ref"] != reference
                || value["complete"] != true
                || value["settled"] != true
                || value["exit_code"] != exit_code
                || !value["failure"].is_null()
                || !value["signal"].is_null()
                || value["launched"] == false
                || value["outcome"] == "not_started"
        })
        || write.sha256.len() != 64
        || !write
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        || write.blocks.len() as u64 != write.size.div_ceil(BLOCK_BYTES)
    {
        return Ok(None);
    }

    let [request_rowid @ Cell::Integer(_), Cell::Text(task), Cell::Text(key), Cell::Text(actor), Cell::Text(operation), Cell::Text(_), Cell::Text(prior)] =
        committed.request
    else {
        return Err(INVALID);
    };
    let [Cell::Integer(start_id), Cell::Text(start_task), Cell::Text(kind), Cell::Text(start_actor), Cell::Text(start), Cell::Text(_)] =
        committed.start
    else {
        return Err(INVALID);
    };
    let [Cell::Text(open_task), Cell::Integer(open_id), Cell::Text(open_ref)] = committed.open
    else {
        return Err(INVALID);
    };
    let prior: Value = serde_json::from_str(prior)?;
    let start: Value = serde_json::from_str(start)?;
    if task != write.task
        || actor != write.channel
        || key != write.request
        || operation != "command_run"
        || prior["settled"] == true
        || prior["complete"] == true
        || prior["tool_call_ref"] != reference
        || prior["handle"] != *write.handle
        || start_task != task
        || start_actor != "runtime"
        || kind != "NATIVE_COMMAND_STARTED"
        || start["ref"] != reference
        || start["channel_id"] != write.channel
        || open_task != task
        || open_id != start_id
        || open_ref != reference
        || committed.max_event_id < *start_id
    {
        return Ok(None);
    }
    let Some(mut sequences) = committed.sequences.clone() else {
        return Err(INVALID);
    };
    let event_id = next_sequence(&mut sequences, committed.max_event_id)?;
    let output_rowid = committed
        .max_output_rowid
        .unwrap_or(0)
        .checked_add(1)
        .ok_or(INVALID)?;
    let size = i64::try_from(write.size).map_err(|_| INVALID)?;
    let payload = json!({"receipt":{
        "channel_id":actor,
        "request_key":key,
        "tool_call_ref":reference,
        "argv":write.receipt["argv"],
        "observation":write.observation,
    }});
    let mut request = committed.request.to_vec();
    request[6] = Cell::Text(serde_json::to_string(write.receipt)?);

    let mut blocks = vec![vec![
        text(output),
        Cell::Integer(-1),
        Cell::Blob(write.sha256.as_bytes().to_vec()),
    ]];
    for (index, digest) in write.blocks.iter().enumerate() {
        blocks.push(vec![
            text(output),
            Cell::Integer(index as i64),
            Cell::Blob(digest.to_vec()),
        ]);
    }
    let mut tables = vec![
        table(
            "large_output_blocks",
            &["output_id", "block_index", "digest"],
            vec![],
            blocks,
        ),
        table(
            "large_outputs",
            &[
                "rowid",
                "id",
                "task_id",
                "owner_scope",
                "source_kind",
                "source_ref",
                "filename",
                "byte_count",
                "truncated",
                "exit_code",
                "signal",
                "failure",
                "created_at",
            ],
            vec![],
            vec![vec![
                Cell::Integer(output_rowid),
                text(output),
                text(task),
                text(actor),
                text("terminal"),
                text(write.sha256),
                text(filename),
                Cell::Integer(size),
                Cell::Integer(0),
                Cell::Integer(exit_code),
                Cell::Null,
                Cell::Null,
                text(write.created_at),
            ]],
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
                text(task),
                text("NATIVE_COMMAND_FINISHED"),
                text("runtime"),
                Cell::Text(serde_json::to_string(&payload)?),
                text(write.created_at),
            ]],
        ),
        table(
            "runtime_open_commands",
            &["task_id", "start_id", "command_ref"],
            vec![vec![text(task), Cell::Integer(*start_id)]],
            vec![],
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
            vec![vec![request_rowid.clone()]],
            vec![request],
        ),
    ];
    if let Some(workspace) = committed.workspace {
        tables.extend(workspace.rows(task)?);
    }
    tables.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(Some(Batch {
        snapshot: false,
        tables,
        sequences: Some(sequences),
    }))
}

const REQUEST_COLUMNS: &[&str] = &[
    "rowid",
    "task_id",
    "request_key",
    "actor",
    "operation",
    "digest",
    "result_json",
];
const EVENT_COLUMNS: &[&str] = &[
    "id",
    "task_id",
    "type",
    "actor",
    "payload_json",
    "created_at",
];
const PROJECT_COLUMNS: &[&str] = &[
    "rowid",
    "project_id",
    "project_root",
    "activated_by",
    "activated_at",
    "version",
];
const TASK_COLUMNS: &[&str] = &[
    "sequence",
    "task_id",
    "project_id",
    "description",
    "version",
    "execution_id",
    "created_at",
];
const EXECUTION_COLUMNS: &[&str] = &[
    "rowid",
    "execution_id",
    "task_id",
    "runtime_task_id",
    "acp_session_id",
    "owner_epoch",
    "version",
    "bound_at",
];

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, field: &str) -> CoreResult<&Cell> {
        column(self.0, field)
            .and_then(|index| self.1.get(index))
            .ok_or(INVALID)
    }

    fn text(&self, field: &str) -> CoreResult<&str> {
        match self.get(field)? {
            Cell::Text(value) => Ok(value),
            _ => Err(INVALID),
        }
    }

    fn id(&self, field: &str) -> CoreResult<i64> {
        match self.get(field)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }

    fn fields(&self, fields: &[&str]) -> CoreResult<Record> {
        fields.iter().map(|name| self.get(name).cloned()).collect()
    }
}

struct Captured {
    reference: String,
    row: Record,
}

#[derive(Default)]
struct Candidates(BTreeMap<i64, Captured>);

impl Candidates {
    fn insert(&mut self, key: i64, reference: &str, row: Record, uncertain: &mut Seen) {
        self.0.insert(
            key,
            Captured {
                reference: reference.to_owned(),
                row,
            },
        );
        if self.0.len() > CACHED_COMMANDS {
            if let Some((_, candidate)) = self.0.pop_first() {
                uncertain.insert(&candidate.reference);
            }
        }
    }

    fn remove(&mut self, key: i64) {
        self.0.remove(&key);
    }

    fn one(&self, reference: &str) -> Option<&[Cell]> {
        let mut found = self
            .0
            .values()
            .filter(|candidate| candidate.reference == reference);
        let row = found.next()?;
        found.next().is_none().then_some(row.row.as_slice())
    }
}

#[derive(Default)]
struct Facts {
    request: Candidates,
    start: Candidates,
    open: Candidates,
    uncertain_references: Seen,
    dirty: bool,
    worker: BTreeMap<i64, String>,
    runtime_task: BTreeSet<i64>,
    max_event_seen: i64,
    output_keys: HighestKeys,
    output_ids: Seen,
    project: BTreeMap<i64, Record>,
    task: BTreeMap<i64, Record>,
    execution: BTreeMap<i64, Record>,
    workspace_untracked: bool,
}

struct Scope<'a> {
    task: &'a str,
    workspace: Option<&'a RuntimeInvalidation>,
}

impl Fields<'_> {
    fn bounded_fields(&self, fields: &[&str]) -> CoreResult<Option<Record>> {
        let mut size = 0usize;
        for field in fields {
            size = size.saturating_add(match self.get(field)? {
                Cell::Text(text) => text.len(),
                Cell::Blob(blob) => blob.len(),
                _ => 8,
            });
        }
        if size > MAX_CAPTURE_BYTES {
            return Ok(None);
        }
        self.fields(fields).map(Some)
    }

    fn candidate<'r>(
        &self,
        reference: Option<&'r str>,
        columns: &[&str],
    ) -> CoreResult<Option<(&'r str, Record)>> {
        let Some(reference) = reference else {
            return Ok(None);
        };
        Ok(self
            .bounded_fields(columns)?
            .map(|fields| (reference, fields)))
    }
}

fn save_workspace_row(
    rows: &mut BTreeMap<i64, Record>,
    key: i64,
    row: Fields<'_>,
    columns: &[&str],
    untracked: &mut bool,
) -> CoreResult<()> {
    if rows.len() >= 2 {
        *untracked = true;
    } else if let Some(fields) = row.bounded_fields(columns)? {
        rows.insert(key, fields);
    } else {
        *untracked = true;
    }
    Ok(())
}

impl Facts {
    fn insert(&mut self, table: &str, row: Fields<'_>, scope: &Scope<'_>) -> CoreResult<()> {
        match table {
            "runtime_requests" if row.text("task_id")? == scope.task => {
                let operation = row.text("operation")?;
                if !matches!(operation, "command_run" | "outside_command" | "project_git") {
                    return Ok(());
                }
                let result = recorded_identity(row.text("result_json")?)?;
                let direct_reference = result.tool_call_ref.as_str();
                let wrapped = result.reply.and_then(|reply| reply.content);
                let wrapped_reference = wrapped
                    .as_ref()
                    .and_then(|inner| inner.tool_call_ref.as_str());
                let active = operation == "command_run"
                    && result.complete != true
                    && result.settled != true
                    && wrapped_reference.is_none();
                if let Some((reference, fields)) =
                    row.candidate(direct_reference.filter(|_| active), REQUEST_COLUMNS)?
                {
                    self.request.insert(
                        row.id("rowid")?,
                        reference,
                        fields,
                        &mut self.uncertain_references,
                    );
                } else {
                    for reference in direct_reference.into_iter().chain(wrapped_reference) {
                        self.uncertain_references.insert(reference);
                    }
                }
            }
            "runtime_events" => {
                let id = row.id("id")?;
                self.max_event_seen = self.max_event_seen.max(id);
                if row.text("task_id")? != scope.task {
                    return Ok(());
                }
                let kind = row.text("type")?;
                if matches!(
                    kind,
                    "NATIVE_COMMAND_STARTED"
                        | "NATIVE_COMMAND_FINISHED"
                        | "NATIVE_COMMAND_RECOVERED"
                ) {
                    let event = recorded_identity(row.text("payload_json")?)?;
                    let direct = event.reference.as_str();
                    let nested = event
                        .receipt
                        .as_ref()
                        .and_then(|inner| inner.tool_call_ref.as_str());
                    let active = kind == "NATIVE_COMMAND_STARTED" && nested.is_none();
                    if let Some((reference, fields)) =
                        row.candidate(direct.filter(|_| active), EVENT_COLUMNS)?
                    {
                        self.start
                            .insert(id, reference, fields, &mut self.uncertain_references);
                    } else {
                        for reference in direct.into_iter().chain(nested) {
                            self.uncertain_references.insert(reference);
                        }
                    }
                }
            }
            "runtime_open_commands" if row.text("task_id")? == scope.task => {
                if let Cell::Text(reference) = row.get("command_ref")? {
                    if let Some(fields) =
                        row.bounded_fields(&["task_id", "start_id", "command_ref"])?
                    {
                        self.open.insert(
                            row.id("start_id")?,
                            reference,
                            fields,
                            &mut self.uncertain_references,
                        );
                    } else {
                        self.uncertain_references.insert(reference);
                    }
                }
            }
            "runtime_open_commands_dirty" if row.text("task_id")? == scope.task => {
                self.dirty = true
            }
            "trusted_channels" if row.text("task_id")? == scope.task => {
                if row.text("role")? == "worker" && matches!(row.get("revoked_at")?, Cell::Null) {
                    let channel = row.text("channel_id")?;
                    if channel.len() <= MAX_CAPTURE_BYTES {
                        self.worker.insert(row.id("rowid")?, channel.to_owned());
                        if self.worker.len() > CACHED_COMMANDS {
                            self.worker.pop_first();
                        }
                    }
                }
            }
            "runtime_tasks" if row.text("task_id")? == scope.task => {
                if self.runtime_task.len() >= 2 {
                    self.workspace_untracked = true;
                } else {
                    self.runtime_task.insert(row.id("rowid")?);
                }
            }
            "large_outputs" => {
                self.output_keys.insert(row.id("rowid")?);
                self.output_ids.insert(row.text("id")?);
            }
            "large_output_blocks" => self.output_ids.insert(row.text("output_id")?),
            "workspace_projects"
                if scope.workspace.is_some_and(|workspace| {
                    row.text("project_id")
                        .is_ok_and(|id| id == workspace.project)
                }) =>
            {
                save_workspace_row(
                    &mut self.project,
                    row.id("rowid")?,
                    row,
                    PROJECT_COLUMNS,
                    &mut self.workspace_untracked,
                )?;
            }
            "workspace_tasks"
                if scope.workspace.is_some_and(|workspace| {
                    row.text("task_id").is_ok_and(|id| id == workspace.task)
                }) =>
            {
                save_workspace_row(
                    &mut self.task,
                    row.id("sequence")?,
                    row,
                    TASK_COLUMNS,
                    &mut self.workspace_untracked,
                )?;
            }
            "workspace_executions" if row.text("runtime_task_id")? == scope.task => {
                save_workspace_row(
                    &mut self.execution,
                    row.id("rowid")?,
                    row,
                    EXECUTION_COLUMNS,
                    &mut self.workspace_untracked,
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, keys: &[Record], scope: &Scope<'_>) -> CoreResult<()> {
        for key in keys {
            match (table, key.as_slice()) {
                ("runtime_requests", [Cell::Integer(key)]) => self.request.remove(*key),
                ("runtime_events", [Cell::Integer(key)]) => self.start.remove(*key),
                ("runtime_open_commands", [Cell::Text(task), Cell::Integer(id)])
                    if task == scope.task =>
                {
                    self.open.remove(*id)
                }
                ("runtime_open_commands_dirty", [Cell::Text(task)]) if task == scope.task => {
                    self.dirty = false
                }
                ("trusted_channels", [Cell::Integer(key)]) => {
                    self.worker.remove(key);
                }
                ("runtime_tasks", [Cell::Integer(key)]) => {
                    self.runtime_task.remove(key);
                }
                ("large_outputs", [Cell::Integer(key)]) => self.output_keys.remove(*key),
                ("workspace_projects", [Cell::Integer(key)]) => {
                    self.project.remove(key);
                }
                ("workspace_tasks", [Cell::Integer(key)]) => {
                    self.task.remove(key);
                }
                ("workspace_executions", [Cell::Integer(key)]) => {
                    self.execution.remove(key);
                }
                (
                    "runtime_requests"
                    | "runtime_events"
                    | "trusted_channels"
                    | "runtime_tasks"
                    | "large_outputs"
                    | "workspace_projects"
                    | "workspace_tasks"
                    | "workspace_executions",
                    _,
                ) => return Err(INVALID),
                _ => {}
            }
        }
        Ok(())
    }

    fn apply(&mut self, change: Change<'_>, scope: &Scope<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(table, Fields(columns, row), scope)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                self.remove(table, touched, scope)?;
                for row in rows {
                    self.insert(table, Fields(columns, row), scope)?;
                }
            }
            // The notification and key readers account for activity-derived
            // versions, outbox records and transcript AUTOINCREMENT counters.
            Change::Activity(_) | Change::Sequences(_) => {}
        }
        Ok(())
    }
}

fn one(rows: &BTreeMap<i64, Record>) -> Option<&[Cell]> {
    if rows.len() == 1 {
        rows.values().next().map(Vec::as_slice)
    } else {
        None
    }
}

#[derive(Default)]
struct Metadata {
    keys: DraftKeys,
    notifications: NotificationReader,
}

#[derive(Default)]
struct TaskPrefix {
    generation: Option<(PathBuf, String, String, Option<[String; 3]>)>,
    binding: Binding,
    cursor: log::Cursor,
    facts: Facts,
}

impl TaskPrefix {
    fn refresh(
        &mut self,
        root: &Path,
        generation: &str,
        project_root: &str,
        scope: &Scope<'_>,
    ) -> CoreResult<()> {
        let workspace = scope.workspace.map(|workspace| {
            [
                workspace.project.clone(),
                workspace.task.clone(),
                workspace.execution.clone(),
            ]
        });
        if !self
            .generation
            .as_ref()
            .is_some_and(|(path, id, project, attached)| {
                path == root
                    && id == generation
                    && project == project_root
                    && attached == &workspace
            })
        {
            *self = Self::default();
            self.generation = Some((
                root.to_owned(),
                generation.to_owned(),
                project_root.to_owned(),
                workspace,
            ));
        }
        let facts = &mut self.facts;
        let result = scan_changes(
            root,
            generation,
            &self.cursor,
            &mut self.binding,
            |change| facts.apply(change, scope),
        )
        .and_then(|next| {
            if let Some(next) = next {
                self.binding.validate(project_root)?;
                self.cursor.advance(next);
            } else if self.cursor.position().0 == 0 {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            Ok(())
        });
        if result.is_err() {
            *self = Self::default();
        }
        result
    }
}

#[derive(Default)]
struct WriterCache {
    metadata: Option<Metadata>,
    tasks: VecDeque<(String, Arc<Mutex<TaskPrefix>>)>,
}

/// The outer mutex only transfers cache ownership. All file I/O runs with
/// owned metadata and, for the matching task, its own cursor lock.
#[derive(Clone, Default)]
pub(in crate::store) struct ReceiptWriter(Arc<Mutex<WriterCache>>);

impl ReceiptWriter {
    fn metadata<T>(&self, body: impl FnOnce(&mut Metadata) -> CoreResult<T>) -> CoreResult<T> {
        let mut metadata = self
            .0
            .lock()
            .map_err(|_| INVALID)?
            .metadata
            .take()
            .unwrap_or_default();
        let result = body(&mut metadata);
        if result.is_ok() {
            self.0
                .lock()
                .map_err(|_| INVALID)?
                .metadata
                .get_or_insert(metadata);
        }
        result
    }

    fn task(&self, task: &str) -> CoreResult<Arc<Mutex<TaskPrefix>>> {
        let mut cache = self.0.lock().map_err(|_| INVALID)?;
        let index = cache.tasks.iter().position(|(id, _)| id == task);
        let entry = index
            .and_then(|index| cache.tasks.remove(index))
            .unwrap_or_else(|| (task.to_owned(), Arc::new(Mutex::new(TaskPrefix::default()))));
        let result = entry.1.clone();
        if cache.tasks.len() == CACHED_TASKS {
            cache.tasks.pop_front();
        }
        cache.tasks.push_back(entry);
        Ok(result)
    }
}

/// Independent observations only. Launch and queue transactions still
/// commit their event alongside authorization and their request row.
#[derive(Clone, Copy)]
pub enum CommandObservationEvent {
    Process,
    PendingReply,
}

impl CommandObservationEvent {
    fn kind(self) -> &'static str {
        match self {
            Self::Process => "NATIVE_COMMAND_PROCESS",
            Self::PendingReply => "NATIVE_COMMAND_PENDING_REPLY",
        }
    }
}

struct CommandCommit<'a> {
    id: &'a str,
    cursor: &'a log::Cursor,
    facts: &'a Facts,
    sequences: &'a Sequences,
    workspace: Option<WorkspaceInvalidation<'a>>,
}

impl Store {
    fn with_command_commit(
        &self,
        task: &str,
        commit: impl FnOnce(CommandCommit<'_>) -> CoreResult<bool>,
    ) -> CoreResult<bool> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(false);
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
        let project_root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let (shared, id) = {
            let replica = state.replica.lock().map_err(|_| INVALID)?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };

        let writer = shared
            .lock()
            .map_err(|_| INVALID)?
            .as_ref()
            .ok_or(INVALID)?
            .receipt_writer
            .clone();
        writer.metadata(|metadata| {
            metadata.keys.refresh(&root, &id, project_root)?;
            metadata.notifications.refresh(&root, &id, project_root)?;
            let notifications = &metadata.notifications;
            let workspace = notifications.runtime_invalidation(task)?;
            let scope = Scope {
                task,
                workspace: workspace.as_ref(),
            };
            let task = writer.task(task)?;
            let mut prefix = task.lock().map_err(|_| INVALID)?;
            if let Err(error) = prefix.refresh(&root, &id, project_root, &scope) {
                if error.code() == "command_record_shape" {
                    return Ok(false);
                }
                return Err(error);
            }
            let facts = &prefix.facts;
            let cursor = prefix.cursor.clone();
            if cursor.position() != metadata.keys.cursor().position()
                || cursor.position() != notifications.cursor().position()
            {
                return Ok(false);
            }
            let sequences = metadata.keys.sequences();
            if facts.workspace_untracked
                || sequences
                    .as_ref()
                    .and_then(|rows| rows.iter().find(|(_, name, _)| name == "runtime_events"))
                    .map_or(facts.max_event_seen > 0, |(_, _, seq)| {
                        *seq < facts.max_event_seen
                    })
            {
                return Ok(false);
            }
            let (mut project, mut workspace_task, mut execution);
            let invalidation = if let Some(workspace) = workspace {
                let (Some(committed_project), Some(committed_task), Some(committed_execution)) =
                    (one(&facts.project), one(&facts.task), one(&facts.execution))
                else {
                    return Ok(false);
                };
                project = committed_project.to_vec();
                workspace_task = committed_task.to_vec();
                execution = committed_execution.to_vec();
                project[5] = Cell::Integer(notifications.project_version(&workspace.project)?);
                workspace_task[4] = Cell::Integer(workspace.task_version);
                execution[6] = Cell::Integer(workspace.execution_version);
                Some(WorkspaceInvalidation {
                    project: &project,
                    task: &workspace_task,
                    execution: &execution,
                    notifications,
                })
            } else if facts.execution.is_empty() {
                None
            } else {
                return Ok(false);
            };
            commit(CommandCommit {
                id: &id,
                cursor: &cursor,
                facts,
                sequences,
                workspace: invalidation,
            })
        })
    }

    /// Append a standalone command observation. Both supported kinds have
    /// only the runtime-event insert and its Workspace invalidation.
    pub fn append_command_observation(
        &self,
        task: &str,
        event: CommandObservationEvent,
        payload: Value,
    ) -> CoreResult<()> {
        let kind = event.kind();
        if self
            .publish_runtime_observation(task, kind, &payload, None, None)?
            .is_some()
        {
            return Ok(());
        }
        self.write(|db| crate::lifecycle::event_tx(db, task, kind, payload).map(|_| ()))
    }

    pub(super) fn append_guarded_event(
        &self,
        task: &str,
        kind: &str,
        payload: &Value,
        id: &str,
        cursor: &log::Cursor,
    ) -> CoreResult<bool> {
        self.publish_runtime_observation(task, kind, payload, Some((id, cursor)), None)
            .map(|id| id.is_some())
    }

    /// Record the loss of a known open handle once. An ambiguous reference
    /// must be reconciled by the caller's full settlement transaction.
    pub fn record_unknown_command(
        &self,
        task: &str,
        reference: &str,
        identity: &Value,
    ) -> CoreResult<bool> {
        if self.file_state.is_none() {
            return Ok(false);
        }
        if self.command_recovered_unknown(task, reference)? {
            return Ok(true);
        }
        self.publish_runtime_observation(
            task,
            "NATIVE_COMMAND_RECOVERED",
            &json!({"ref":reference,"process_identity":identity,"handle_state":"unknown",
                    "outcome":"unknown","replayed":false}),
            None,
            Some(reference),
        )
        .map(|id| id.is_some())
    }

    /// The start counter delimits the worker's later change observations.
    /// Return it only after both event and workspace notification commit.
    pub fn record_writer_turn_start(
        &self,
        credential: &crate::channels::Credential,
        turn: &str,
        checkout: Option<Value>,
    ) -> CoreResult<i64> {
        let task = credential.display_task();
        let mut payload = json!({"channel_id": credential.channel_id, "turn": turn});
        if let Some(binding) = checkout {
            payload["checkout"] = binding;
        }
        let kind = "NATIVE_WRITER_TURN_STARTED";
        if !task.is_empty() {
            if let Some(id) = self.publish_runtime_observation(task, kind, &payload, None, None)? {
                return Ok(id);
            }
        }
        self.write(|db| {
            let bound: String = db.query_row(
                "SELECT task_id FROM trusted_channels WHERE channel_id=?",
                [&credential.channel_id],
                |r| r.get(0),
            )?;
            crate::lifecycle::event_tx(db, &bound, kind, payload)
        })
    }

    fn publish_runtime_observation(
        &self,
        task: &str,
        kind: &str,
        payload: &Value,
        guard: Option<(&str, &log::Cursor)>,
        settle: Option<&str>,
    ) -> CoreResult<Option<i64>> {
        let mut published = None;
        let committed = self.with_command_commit(task, |commit| {
            if guard.is_some_and(|(id, cursor)| {
                id != commit.id || cursor.position() != commit.cursor.position()
            }) {
                return Ok(false);
            }
            if commit.facts.runtime_task.len() != 1 {
                return Ok(false);
            }
            let Some(mut sequences) = commit.sequences.clone() else {
                return Ok(false);
            };
            let event_id = next_sequence(&mut sequences, commit.facts.max_event_seen)?;
            if kind == "NATIVE_WRITER_TURN_STARTED"
                && !commit
                    .facts
                    .worker
                    .values()
                    .any(|channel| Some(channel.as_str()) == payload["channel_id"].as_str())
            {
                return Ok(false);
            }
            published = Some(event_id);
            let mut tables = vec![table(
                "runtime_events",
                EVENT_COLUMNS,
                vec![],
                vec![vec![
                    Cell::Integer(event_id),
                    text(task),
                    text(kind),
                    text("runtime"),
                    Cell::Text(serde_json::to_string(&payload)?),
                    Cell::Text(crate::now()),
                ]],
            )];
            if let Some(reference) = settle {
                let facts = commit.facts;
                if facts.dirty || facts.uncertain_references.might_contain(reference) {
                    return Ok(false);
                }
                let (Some([Cell::Integer(start), ..]), Some([_, Cell::Integer(open), _])) =
                    (facts.start.one(reference), facts.open.one(reference))
                else {
                    return Ok(false);
                };
                if start != open || *start >= event_id {
                    return Ok(false);
                }
                tables.push(table(
                    "runtime_open_commands",
                    &["task_id", "start_id", "command_ref"],
                    vec![vec![text(task), Cell::Integer(*start)]],
                    vec![],
                ));
            }
            if let Some(workspace) = commit.workspace {
                tables.extend(workspace.rows(task)?);
            }
            tables.sort_by(|left, right| left.name.cmp(&right.name));
            self.publish_file_change(
                commit.id,
                commit.cursor,
                &Batch {
                    snapshot: false,
                    tables,
                    sequences: Some(sequences),
                },
            )
        })?;
        Ok(if committed { published } else { None })
    }

    /// Commit a supported live supervisor exit directly at the selected
    /// generation head. A false result leaves the SQL settlement available.
    pub fn commit_exited_command_receipt(&self, write: ExitedReceipt<'_>) -> CoreResult<bool> {
        let handle = write.handle;
        let (Some(reference), Some(output)) = (handle["reference"].as_str(), handle["id"].as_str())
        else {
            return Ok(false);
        };
        self.with_command_commit(write.task, |commit| {
            let facts = commit.facts;
            let (Some(request), Some(start), Some(open), Some(max_output_rowid)) = (
                facts.request.one(reference),
                facts.start.one(reference),
                facts.open.one(reference),
                facts.output_keys.largest(),
            ) else {
                return Ok(false);
            };
            let exactly_one_worker = facts
                .worker
                .values()
                .filter(|actor| *actor == write.channel)
                .count()
                == 1;
            let Some(batch) = stage(
                write,
                CommittedSettlement {
                    request,
                    start,
                    open,
                    worker: exactly_one_worker && facts.runtime_task.len() == 1,
                    has_other_request_or_outcome: facts
                        .uncertain_references
                        .might_contain(reference),
                    has_output: facts.output_ids.might_contain(output),
                    open_commands_dirty: facts.dirty,
                    max_event_id: facts.max_event_seen,
                    max_output_rowid,
                    sequences: commit.sequences,
                    workspace: commit.workspace,
                },
            )?
            else {
                return Ok(false);
            };
            self.publish_file_change(commit.id, commit.cursor, &batch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::event_tx;
    use crate::store::{
        file_state::{
            log, memory, project,
            rows::{record, Catalog},
        },
        journal::tests::Scratch,
        outbox,
    };
    use rusqlite::Connection;

    fn seed(db: &Connection, handle: &Value, checkout: &str) -> CoreResult<()> {
        db.execute("INSERT INTO tasks VALUES ('runtime',?,'now')", [checkout])?;
        db.execute(
            "INSERT INTO workspace_projects VALUES ('project',?,'owner','now',7)",
            [checkout],
        )?;
        db.execute_batch(
            r#"INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at)
                    VALUES ('runtime','CREATED','goal','now','now');
               INSERT INTO trusted_channels
                    (channel_id,secret_hash,task_id,principal_thread_id,role,owner_epoch,issued_at)
                    VALUES ('worker','fixture','runtime','fixture','worker',1,'now');
               INSERT INTO workspace_tasks VALUES (1,'task','project','description',5,'exec','now');
               INSERT INTO workspace_executions VALUES ('exec','task','runtime','session',1,3,'now');
               INSERT INTO workspace_outbox_state VALUES ('project',10000,0);
               INSERT INTO workspace_outbox VALUES ('project',1,'old','task','task',1,'now','old');"#,
        )?;
        db.execute(
            "INSERT INTO runtime_requests VALUES ('runtime','request','worker','command_run','digest',?)",
            [json!({"tool_call_ref":"reference","handle":handle,"complete":false}).to_string()],
        )?;
        event_tx(
            db,
            "runtime",
            "NATIVE_COMMAND_STARTED",
            json!({"channel_id":"worker","ref":"reference","argv":["true"]}),
        )?;
        db.execute_batch("UPDATE sqlite_sequence SET seq=20 WHERE name='runtime_events';")?;
        Ok(())
    }

    fn fixture(handle: &Value) -> CoreResult<Connection> {
        let mut db = memory()?;
        seed(&db, handle, "/checkout")?;
        outbox::install(&mut db)?;
        Ok(db)
    }

    fn queried(db: &Connection, sql: &str) -> CoreResult<Vec<Record>> {
        Ok(db
            .prepare(sql)?
            .query_map([], record)?
            .collect::<Result<_, _>>()?)
    }

    #[test]
    fn exited_receipt_delta_matches_sql_and_outbox_trigger() -> CoreResult<()> {
        for exit_code in [0, 7, 126, 127, 255] {
            assert_sql_parity(exit_code)?;
        }
        Ok(())
    }

    fn assert_sql_parity(exit_code: i64) -> CoreResult<()> {
        let handle = json!({"id":"output","output":"file.bin","reference":"reference","profile":"read_only"});
        let receipt = json!({"tool_call_ref":"reference","argv":["true"],"exit_code":exit_code,
            "complete":true,"settled":true,"failure":null,"signal":null,"large_output_id":"output",
            "byte_count":1,"output":"x"});
        let mut observation = receipt.clone();
        observation.as_object_mut().unwrap().remove("output");
        let sha = "a".repeat(64);
        let digest = [7; 32];
        let reference = fixture(&handle)?;
        let native = fixture(&handle)?;
        let catalog = Catalog::load(&native)?;
        let snapshot = catalog.snapshot(&native)?;
        let root = Scratch::new();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        log::create(&root.0, &generation, &snapshot)?;
        let mut notifications = NotificationReader::default();
        notifications.refresh(&root.0, &generation, "/checkout")?;

        let request = queried(&native, "SELECT rowid,* FROM runtime_requests")?.remove(0);
        let start = queried(&native, "SELECT * FROM runtime_events")?.remove(0);
        let open = queried(&native, "SELECT * FROM runtime_open_commands")?.remove(0);
        let project_row = queried(&native, "SELECT rowid,* FROM workspace_projects")?.remove(0);
        let workspace_task = queried(&native, "SELECT * FROM workspace_tasks")?.remove(0);
        let execution = queried(&native, "SELECT rowid,* FROM workspace_executions")?.remove(0);
        let sequences = catalog.sequences(&native)?;
        let batch = stage(
            ExitedReceipt {
                task: "runtime",
                channel: "worker",
                request: "request",
                handle: &handle,
                receipt: &receipt,
                observation: &observation,
                sha256: &sha,
                size: 1,
                blocks: &[digest],
                created_at: "finished",
            },
            CommittedSettlement {
                request: &request,
                start: &start,
                open: &open,
                worker: true,
                has_other_request_or_outcome: false,
                has_output: false,
                open_commands_dirty: false,
                max_event_id: 1,
                max_output_rowid: None,
                sequences: &sequences,
                workspace: Some(WorkspaceInvalidation {
                    project: &project_row,
                    task: &workspace_task,
                    execution: &execution,
                    notifications: &notifications,
                }),
            },
        )?
        .expect("bound command can use the native reducer");
        project(&native, |db| {
            catalog.apply(db, &serde_json::to_vec(&batch)?)
        })?;

        let tx = reference.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO large_outputs VALUES ('output','runtime','worker','terminal',?,
                'file.bin',1,0,?,NULL,NULL,'finished')",
            (&sha, exit_code),
        )?;
        tx.execute(
            "INSERT INTO large_output_blocks VALUES ('output',-1,?)",
            [sha.as_bytes()],
        )?;
        tx.execute(
            "INSERT INTO large_output_blocks VALUES ('output',0,?)",
            [digest.as_slice()],
        )?;
        tx.execute(
            "UPDATE runtime_requests SET result_json=?",
            [receipt.to_string()],
        )?;
        let seq = event_tx(
            &tx,
            "runtime",
            "NATIVE_COMMAND_FINISHED",
            json!({"receipt":{
                "channel_id":"worker","request_key":"request","tool_call_ref":"reference",
                "argv":["true"],"observation":observation,
            }}),
        )?;
        tx.commit()?;
        assert_eq!(seq, 21);

        for query in [
            "SELECT rowid,* FROM large_outputs",
            "SELECT * FROM large_output_blocks ORDER BY output_id,block_index",
            "SELECT id,task_id,type,actor,payload_json FROM runtime_events ORDER BY id",
            "SELECT * FROM runtime_open_commands",
            "SELECT rowid,* FROM runtime_requests",
            "SELECT rowid,* FROM workspace_projects",
            "SELECT * FROM workspace_tasks",
            "SELECT rowid,* FROM workspace_executions",
            "SELECT rowid,project_id,sequence,entity_id,kind,entity_version,payload_digest
             FROM workspace_outbox ORDER BY sequence",
            "SELECT rowid,* FROM workspace_outbox_state",
            "SELECT rowid,* FROM sqlite_sequence ORDER BY rowid",
        ] {
            assert!(
                queried(&native, query)? == queried(&reference, query)?,
                "{query} for exit code {exit_code}"
            );
        }

        Ok(())
    }

}
