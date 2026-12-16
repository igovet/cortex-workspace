//! Commit a worker permission decision, its receipt, and notification together.

use super::{Receipt, INVALID, TABLE};
use crate::{
    access,
    channels::{Credential, Identity},
    store::file_state::{
        generation,
        rows::{
            column,
            notifications::{NotificationReader, RuntimeInvalidation},
            receipt_write::{next_sequence, table, WorkspaceInvalidation},
            scan_generation, Batch, Cell, Change, Record, Sequences,
        },
    },
    CoreError, CoreResult, OpenMode, Store,
};
use serde_json::Value;
use std::collections::BTreeMap;

pub struct PermissionReceipt<'a> {
    pub credential: &'a Credential,
    pub identity: &'a Identity,
    pub access: &'a str,
    pub reference: &'a str,
    pub subject: &'a str,
    pub host_outcome: &'a str,
    pub cancelled: bool,
    pub decision: &'a Value,
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl Fields<'_> {
    fn get(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|i| self.1.get(i))
            .ok_or(INVALID)
    }

    fn text(&self, name: &str) -> CoreResult<Option<&str>> {
        match self.get(name)? {
            Cell::Text(value) => Ok(Some(value)),
            Cell::Null => Ok(None),
            _ => Err(INVALID),
        }
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }

    fn is(&self, name: &str, value: &str) -> CoreResult<bool> {
        Ok(self.text(name)? == Some(value))
    }
}

type Rows = BTreeMap<i64, (Vec<String>, Record)>;

#[derive(Default)]
struct Facts {
    rows: BTreeMap<String, Rows>,
    highest_receipt: i64,
    highest_event: i64,
    sequences: Sequences,
}

const SELECT: &[&str] = &[
    "trusted_channels",
    "task_owners",
    "task_stopped",
    "delegation_provisioning",
    "runtime_nodes",
    "runtime_tasks",
    "runtime_events",
    "workspace_projects",
    "workspace_tasks",
    "workspace_executions",
];

fn authority_event(kind: Option<&str>) -> bool {
    matches!(
        kind,
        Some(
            "NATIVE_ACCESS_INITIALIZED"
                | "NATIVE_ACCESS_SWITCHED"
                | "WORKER_RESULTS_CHANNEL"
                | "PLAN_ACCEPTED"
                | "PLAN_AMENDED"
                | "SHARED_CONFLICT_ASSIGNED"
                | "REVIEW_EVIDENCE_RETURNED"
        )
    )
}

fn worker_stage(stage: Option<&str>) -> Option<&str> {
    match stage {
        Some("outcome_review") => Some("review"),
        stage => stage,
    }
}

fn canonical_authority_json(raw: &str, payload: &Value) -> bool {
    // Restrict the direct reader to the writer's unambiguous JSON encoding.
    // SQLite's JSON extraction can differ for duplicate keys, strings with
    // NUL, and numbers represented as REAL.
    !raw.contains(r"\u0000")
        && serde_json::to_string(payload).is_ok_and(|canonical| canonical == raw)
        && ["channel_id", "node"]
            .into_iter()
            .all(|key| payload[key].is_null() || payload[key].is_string())
        && (payload["plan"]["tasks"].is_null()
            || payload["plan"]["tasks"].as_array().is_some_and(|tasks| {
                tasks.iter().all(|task| {
                    task["id"].is_string()
                        && (task["read_only"].is_null()
                            || task["read_only"].is_boolean()
                            || task["read_only"].as_i64().is_some())
                })
            }))
}

impl Facts {
    fn scan_row(
        &mut self,
        table: &str,
        columns: &[String],
        row: &[Cell],
        write: &PermissionReceipt<'_>,
        workspace: Option<&RuntimeInvalidation>,
    ) -> CoreResult<()> {
        let row_fields = Fields(columns, row);
        if table == TABLE {
            self.highest_receipt = self.highest_receipt.max(row_fields.integer("rowid")?);
            return Ok(());
        }
        if table == "runtime_events" {
            self.highest_event = self.highest_event.max(row_fields.integer("id")?);
        }
        if !SELECT.contains(&table) {
            return Ok(());
        }
        let identity = write.identity;
        let (key, selected) = match table {
            "trusted_channels" => (
                "rowid",
                row_fields.is("channel_id", &write.credential.channel_id)?,
            ),
            "delegation_provisioning" => (
                "rowid",
                row_fields.is("channel_id", &write.credential.channel_id)?,
            ),
            "workspace_projects" => (
                "rowid",
                workspace
                    .map(|binding| row_fields.is("project_id", &binding.project))
                    .transpose()?
                    .unwrap_or(false),
            ),
            "workspace_tasks" => (
                "sequence",
                workspace
                    .map(|binding| row_fields.is("task_id", &binding.task))
                    .transpose()?
                    .unwrap_or(false),
            ),
            "workspace_executions" => ("rowid", row_fields.is("runtime_task_id", &identity.task)?),
            "runtime_nodes" => (
                "rowid",
                identity
                    .assignment
                    .as_deref()
                    .map(|assignment| row_fields.is("assignment_ref", assignment))
                    .transpose()?
                    .unwrap_or(false),
            ),
            "runtime_events" => (
                "id",
                row_fields.is("task_id", &identity.task)?
                    && authority_event(row_fields.text("type")?),
            ),
            _ => ("rowid", row_fields.is("task_id", &identity.task)?),
        };
        if selected {
            self.insert(table, row_fields.integer(key)?, columns, row)?;
        }
        Ok(())
    }

    fn insert(
        &mut self,
        table: &str,
        key: i64,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        if self
            .rows
            .entry(table.to_owned())
            .or_default()
            .insert(key, (columns.to_vec(), row.to_vec()))
            .is_some()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn rows(&self, table: &str) -> impl DoubleEndedIterator<Item = Fields<'_>> {
        self.rows
            .get(table)
            .into_iter()
            .flat_map(|rows| rows.values())
            .map(|(columns, row)| Fields(columns, row))
    }

    fn one(&self, table: &str) -> CoreResult<Fields<'_>> {
        let mut rows = self.rows(table);
        match (rows.next(), rows.next()) {
            (Some(row), None) => Ok(row),
            _ => Err(CoreError::Refused("channel_authority_refused")),
        }
    }

    fn matching(&self, table: &str, field: &str, expected: &str) -> CoreResult<Fields<'_>> {
        let mut found = None;
        for row in self.rows(table) {
            if row.is(field, expected)? && found.replace(row).is_some() {
                return Err(CoreError::Refused("channel_authority_refused"));
            }
        }
        found.ok_or(CoreError::Refused("channel_authority_refused"))
    }

    fn authenticate(&self, write: &PermissionReceipt<'_>) -> CoreResult<bool> {
        Ok(self
            .worker_policy(write.credential, write.identity, false)?
            .is_some_and(|(read_only, mode)| {
                write.identity.read_only == read_only
                    && access::normalize(mode.as_deref().unwrap_or("")) == write.access
            }))
    }

    fn worker_policy(
        &self,
        credential: &Credential,
        identity: &Identity,
        check_json: bool,
    ) -> CoreResult<Option<(bool, Option<String>)>> {
        let channel = self.matching("trusted_channels", "channel_id", &credential.channel_id)?;
        let owner = self.one("task_owners")?;
        let task = self.one("runtime_tasks")?;
        let provision = self.matching(
            "delegation_provisioning",
            "channel_id",
            &credential.channel_id,
        )?;
        let Some(assignment) = identity.assignment.as_deref() else {
            return Ok(None);
        };
        let node = self.matching("runtime_nodes", "assignment_ref", assignment)?;
        let now = crate::now();
        let hash = crate::digest(credential.secret().as_bytes());
        let Some(stored_hash) = channel.text("secret_hash")? else {
            return Err(INVALID);
        };
        let matching_secret = stored_hash.len() == hash.len()
            && stored_hash
                .bytes()
                .zip(hash.bytes())
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0;
        let revision = task.integer("revision")?;
        let stage = worker_stage(node.text("stage")?);
        if !matching_secret
            || identity.task != credential.display_task()
            || !channel.is("task_id", &identity.task)?
            || !channel.is("attempt_id", &identity.attempt)?
            || !channel.is("principal_thread_id", &identity.principal)?
            || !channel.is("role", "worker")?
            || channel.text("assignment_id")? != identity.assignment.as_deref()
            || channel.integer("owner_epoch")? != identity.epoch
            || channel.text("revoked_at")?.is_some()
            || channel
                .text("expires_at")?
                .is_some_and(|at| at <= now.as_str())
            || owner.integer("epoch")? != identity.epoch
            || self.rows("task_stopped").next().is_some()
            || !provision.is("task_id", &identity.task)?
            || !provision.is("attempt_id", &identity.attempt)?
            || provision.integer("owner_epoch")? != identity.epoch
            || provision.text("idempotency_key")? != identity.assignment.as_deref()
            || provision.text("role_id")? != identity.profile.as_deref()
            || provision.text("engine_session_ref")? != identity.session.as_deref()
            || !provision.is("step", "ready")?
            || !provision.is("status", "ready")?
            || !node.is("task_id", &identity.task)?
            || node.integer("revision")? != revision
            || !node.is("status", "running")?
            || node.text("result_json")?.is_some()
            || node.text("role")? != identity.profile.as_deref()
            || stage != identity.stage.as_deref()
        {
            return Ok(None);
        }
        let state = task.text("state")?;
        if !matches!(
            (state, stage),
            (Some("EXECUTING"), Some("execution")) | (Some("REVIEWING"), Some("review"))
        ) {
            return Ok(None);
        }
        let node_id = node.text("node_id")?;
        let mut mode = None;
        let mut plan_read_only = None;
        let mut override_read_only = false;
        for event in self.rows("runtime_events").rev() {
            let Some(raw) = event.text("payload_json")? else {
                return Err(INVALID);
            };
            let payload: Value = serde_json::from_str(raw)?;
            if check_json && !canonical_authority_json(raw, &payload) {
                return Ok(None);
            }
            if !payload["revision"].is_null() && payload["revision"].as_i64().is_none() {
                return Ok(None);
            }
            let right_revision = payload["revision"] == revision;
            match event.text("type")? {
                Some("NATIVE_ACCESS_INITIALIZED" | "NATIVE_ACCESS_SWITCHED") if mode.is_none() => {
                    let Some(recorded_mode) = payload["mode"].as_str() else {
                        return Ok(None);
                    };
                    mode = Some(recorded_mode.to_owned());
                }
                Some("WORKER_RESULTS_CHANNEL")
                    if payload["channel_id"] == credential.channel_id
                        && (!right_revision || state != Some("EXECUTING")) =>
                {
                    return Ok(None)
                }
                Some("PLAN_ACCEPTED" | "PLAN_AMENDED")
                    if right_revision && plan_read_only.is_none() =>
                {
                    plan_read_only =
                        Some(payload["plan"]["tasks"].as_array().is_some_and(|tasks| {
                            tasks.iter().any(|entry| {
                                entry["id"].as_str() == node_id
                                    && (entry["read_only"] == true || entry["read_only"] == 1)
                            })
                        }));
                }
                Some("SHARED_CONFLICT_ASSIGNED" | "REVIEW_EVIDENCE_RETURNED")
                    if right_revision
                        && payload["node"].as_str() == node_id
                        && (!event.is("type", "REVIEW_EVIDENCE_RETURNED")?
                            || event.is("actor", "runtime")?) =>
                {
                    override_read_only = true;
                }
                _ => {}
            }
        }
        Ok(Some((
            plan_read_only.unwrap_or(false) || override_read_only,
            mode,
        )))
    }
}

#[path = "read.rs"]
mod read;
pub(in crate::store::file_state) use read::WorkerAuthorityReaders;

impl Store {
    /// Append the permission decision and receipt directly for a supported
    /// worker binding. False leaves the legacy authenticated transaction intact.
    pub fn commit_worker_permission_receipt(
        &self,
        write: PermissionReceipt<'_>,
    ) -> CoreResult<bool> {
        let Some(state) = self.file_state.as_ref() else {
            return Ok(false);
        };
        if write.identity.role != "worker"
            || write.identity.assignment.is_none()
            || write.identity.session.as_deref().is_none_or(str::is_empty)
            || !matches!(
                write.host_outcome,
                "allow_once" | "reject_once" | "cancelled"
            )
        {
            return Ok(false);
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
        let project_root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let id = generation(&state.replica.lock().map_err(|_| INVALID)?.selector)?;
        let mut notifications = NotificationReader::default();
        notifications.refresh(&root, &id, project_root)?;
        let task = &write.identity.task;
        let workspace = notifications.runtime_invalidation(task)?;
        let mut facts = Facts::default();
        let mut selected = Receipt {
            task,
            attempt: &write.identity.attempt,
            tool_call_ref: write.reference,
            row: None,
        };
        let (_, cursor) = scan_generation(&root, &id, project_root, |change| {
            match &change {
                Change::Reset => facts = Facts::default(),
                Change::Row {
                    table,
                    columns,
                    row,
                } => facts.scan_row(table, columns, row, &write, workspace.as_ref())?,
                Change::Delta {
                    table,
                    columns,
                    touched,
                    rows,
                } => {
                    if let Some(tracked) = facts.rows.get_mut(*table) {
                        for key in *touched {
                            let [Cell::Integer(key)] = key.as_slice() else {
                                return Err(INVALID);
                            };
                            tracked.remove(key);
                        }
                    }
                    for row in *rows {
                        facts.scan_row(table, columns, row, &write, workspace.as_ref())?;
                    }
                }
                Change::Sequences(sequences) => {
                    if sequences.is_some() {
                        facts.sequences = (*sequences).clone();
                    }
                }
                Change::Activity(_) => {}
            }
            selected.apply(change)
        })?;
        if cursor.position() != notifications.cursor().position() {
            return Ok(false);
        }
        let authorized = match facts.authenticate(&write) {
            Err(error) if error.code() == "channel_authority_refused" => false,
            result => result?,
        };
        if !authorized {
            return Ok(false);
        }
        let Some(mut sequences) = facts.sequences.take() else {
            return Err(INVALID);
        };
        let event_id = next_sequence(&mut sequences, facts.highest_event)?;
        let now = crate::now();
        let text = |value: &str| Cell::Text(value.to_owned());
        let mut tables = vec![table(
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
                text(if write.cancelled {
                    "NATIVE_PERMISSION_CANCELLED"
                } else {
                    "NATIVE_PERMISSION_DECIDED"
                }),
                text("runtime"),
                Cell::Text(serde_json::to_string(write.decision)?),
                text(&now),
            ]],
        )];
        if selected.row.is_none() {
            let Some(row_id) = facts.highest_receipt.checked_add(1) else {
                return Ok(false);
            };
            let subject: String = write.subject.chars().take(2000).collect();
            tables.push(table(
                TABLE,
                &[
                    "rowid",
                    "task_id",
                    "attempt_id",
                    "tool_call_ref",
                    "command_sha256",
                    "command_text",
                    "host_outcome",
                    "created_at",
                ],
                vec![],
                vec![vec![
                    Cell::Integer(row_id),
                    text(task),
                    text(&write.identity.attempt),
                    text(write.reference),
                    Cell::Text(crate::digest(subject.as_bytes())),
                    Cell::Text(subject),
                    text(write.host_outcome),
                    text(&now),
                ]],
            ));
        }
        if let Some(workspace) = workspace {
            let project = facts.one("workspace_projects")?;
            let task_row = facts.one("workspace_tasks")?;
            let execution = facts.one("workspace_executions")?;
            let fields = |row: Fields<'_>, names: &[&str]| -> CoreResult<Record> {
                names.iter().map(|name| row.get(name).cloned()).collect()
            };
            let mut project = fields(
                project,
                &[
                    "rowid",
                    "project_id",
                    "project_root",
                    "activated_by",
                    "activated_at",
                    "version",
                ],
            )?;
            let mut task_row = fields(
                task_row,
                &[
                    "sequence",
                    "task_id",
                    "project_id",
                    "description",
                    "version",
                    "execution_id",
                    "created_at",
                ],
            )?;
            let mut execution = fields(
                execution,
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
            )?;
            project[5] = Cell::Integer(notifications.project_version(&workspace.project)?);
            task_row[4] = Cell::Integer(workspace.task_version);
            execution[6] = Cell::Integer(workspace.execution_version);
            tables.extend(
                WorkspaceInvalidation {
                    project: &project,
                    task: &task_row,
                    execution: &execution,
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
        self.publish_file_change(&id, &cursor, &batch)
    }
}
