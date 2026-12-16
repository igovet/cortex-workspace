use super::{column, scan::scan_generation_through, Cell, Change, Record};
use crate::{projections::FileCardFacts, CoreError, CoreResult};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Default)]
struct Table {
    by_task: HashMap<String, BTreeMap<i64, Value>>,
    keys: HashMap<Vec<u8>, (String, i64)>,
    synthetic_key: i64,
}

impl Table {
    fn remove(&mut self, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let key = serde_json::to_vec(key)?;
            if let Some((task, row)) = self.keys.remove(&key) {
                let rows = self.by_task.get_mut(&task).ok_or(INVALID)?;
                rows.remove(&row).ok_or(INVALID)?;
                if rows.is_empty() {
                    self.by_task.remove(&task);
                }
            }
        }
        Ok(())
    }

    fn insert(
        &mut self,
        table: &str,
        columns: &[String],
        row: &[Cell],
        wanted: &HashSet<&str>,
        project: &str,
        project_metadata: bool,
    ) -> CoreResult<()> {
        let get = |field| column(columns, field).and_then(|index| row.get(index));
        let identity = match table {
            "workspace_requests" | "workspace_projects" => "project_id",
            "native_worktree_starts" => "runtime_task_id",
            "tasks" => "id",
            "editions" => "report_id",
            _ => "task_id",
        };
        let project_global = matches!(table, "code_owner_file_leases" | "code_editor_epoch");
        let task = match get(identity) {
            _ if project_global => project,
            Some(Cell::Text(task)) => task,
            _ => return Ok(()),
        };
        if table == "workspace_requests" {
            let Some(Cell::Text(operation)) = get("operation") else {
                return Err(INVALID);
            };
            if task != project
                || !(operation == "tasks.close_unconfirmed"
                    || (project_metadata
                        && matches!(
                            operation.as_str(),
                            "internal.sprint.materialize"
                                | "internal.sprint.revision"
                                | "internal.task.rename"
                        )))
            {
                return Ok(());
            }
        } else if table == "workspace_projects" {
            if task != project {
                return Ok(());
            }
        } else if !project_global
            && !wanted.contains(task)
            && !matches!(
                table,
                "runtime_tasks"
                    | "runtime_nodes"
                    | "workspace_tasks"
                    | "delegation_provisioning"
                    | "capacity_reservations"
                    | "pending_deletions"
                    | "tasks"
                    | "task_workspaces"
                    | "runtime_events"
            )
        {
            return Ok(());
        }
        if table == "runtime_events" {
            let Some(Cell::Text(kind)) = get("type") else {
                return Err(INVALID);
            };
            if !(wanted.contains(task) && card_event(kind)
                || matches!(
                    kind.as_str(),
                    "ACCESS_GRANTED"
                        | "WORKER_RELEASED"
                        | "SPRINT_PARALLEL_ADMITTED"
                        | "SPRINT_PARALLEL_WRITER_RELEASED"
                        | "ASSIGNMENT_WORKTREE_SELECTED"
                ))
            {
                return Ok(());
            }
        }
        if table == "task_events" {
            if !matches!(get("event_type"), Some(Cell::Text(kind)) if kind == "progress")
                || get("assignment_ref") != Some(&Cell::Null)
            {
                return Ok(());
            }
            let Some(Cell::Text(raw)) = get("payload_json") else {
                return Ok(());
            };
            if !serde_json::from_str::<Value>(raw)
                .ok()
                .is_some_and(|payload| {
                    matches!(
                        payload["message_key"].as_str(),
                        Some(
                            "engine_retry.launch"
                                | "engine_retry.gave_up"
                                | "engine_retry.recovered"
                        )
                    )
                })
            {
                return Ok(());
            }
        }
        let keys = match table {
            "workspace_tasks" => &["sequence"][..],
            "editions" => &["sequence"][..],
            "code_editor_epoch" => &["singleton"][..],
            "review_worktrees" => &["task_id", "revision", "assignment_ref"][..],
            _ if get("rowid").is_some() => &["rowid"][..],
            _ => &["id"][..],
        };
        let key = keys
            .iter()
            .map(|name| get(*name).ok_or(INVALID))
            .collect::<CoreResult<Vec<_>>>()?;
        let order = match key.as_slice() {
            [Cell::Integer(value)] => *value,
            _ => {
                self.synthetic_key = self.synthetic_key.checked_add(1).ok_or(INVALID)?;
                self.synthetic_key
            }
        };
        let key = serde_json::to_vec(&key)?;
        if self.keys.insert(key, (task.to_owned(), order)).is_some() {
            return Err(INVALID);
        }
        let selected = columns
            .iter()
            .zip(row)
            .filter(|(name, _)| keep_field(table, name))
            .map(|(name, cell)| {
                let value = match (table, name.as_str(), cell) {
                    ("workspace_tasks", "description", Cell::Text(text)) => Value::String(
                        text.lines()
                            .map(str::trim)
                            .find(|line| !line.is_empty())
                            .unwrap_or_default()
                            .chars()
                            .take(61)
                            .collect(),
                    ),
                    ("runtime_nodes", "result_json", Cell::Text(_)) if !wanted.contains(task) => {
                        Value::Bool(true)
                    }
                    ("runtime_tasks", "plan_json", Cell::Text(raw)) if wanted.contains(task) => {
                        let plan = serde_json::from_str::<Value>(raw).unwrap_or_default();
                        serde_json::json!({
                            "_retained_execution": plan["_retained_execution"],
                            "verification": plan["verification"],
                        })
                    }
                    ("runtime_tasks", "plan_json", _) => Value::Null,
                    _ => super::board::json_cell(cell),
                };
                (name.clone(), value)
            })
            .collect::<Map<_, _>>();
        self.by_task
            .entry(task.to_owned())
            .or_default()
            .insert(order, Value::Object(selected));
        Ok(())
    }
}

fn keep_field(table: &str, name: &str) -> bool {
    match table {
        "runtime_tasks" => matches!(
            name,
            "rowid"
                | "task_id"
                | "state"
                | "revision"
                | "blocker"
                | "updated_at"
                | "goal"
                | "plan_json"
        ),
        "runtime_nodes" => name != "objective",
        "reports" => matches!(name, "rowid" | "id" | "kind"),
        "editions" => matches!(name, "sequence" | "digest"),
        "workspace_tasks" => matches!(name, "sequence" | "description" | "project_id" | "task_id"),
        "code_owner_file_leases" => matches!(
            name,
            "rowid" | "checkout" | "path" | "device" | "inode" | "epoch" | "expires_at" | "state"
        ),
        "workspace_requests" => matches!(
            name,
            "rowid"
                | "project_id"
                | "actor_id"
                | "request_id"
                | "operation"
                | "digest"
                | "receipt_json"
        ),
        "runtime_requests" => matches!(
            name,
            "rowid"
                | "id"
                | "task_id"
                | "actor"
                | "request_key"
                | "operation"
                | "result_json"
                | "created_at"
        ),
        _ => true,
    }
}

fn card_event(kind: &str) -> bool {
    kind.starts_with("AUTOMATIC_")
        || kind.starts_with("NATIVE_")
        || kind.starts_with("RELEASE_QUALIFICATION_")
        || matches!(
            kind,
            "TASK_CREATED"
                | "TASK_STATE_CHANGED"
                | "TASK_REOPENED"
                | "OWNER_TASK_RESOLVED"
                | "USER_FORCE_FINISHED"
                | "TASK_OWNER_REACQUIRED"
                | "USER_STEERING"
                | "USER_ANSWER_RECEIVED"
                | "USER_QUESTION_REQUESTED"
                | "OWNER_TASK_RESUMED"
                | "PLAN_ACCEPTED"
                | "ASSIGNMENT_CREATED"
                | "ASSIGNMENT_RETRIED"
                | "REVIEW_STARTED"
                | "REVIEW_PACKET"
                | "OUTCOME_EVIDENCE_INVALIDATED"
                | "VERIFICATION_STARTED"
                | "REVIEW_DEAD_END_ROUTED"
                | "WORKER_WAIT_CHANGED"
                | "LIVE_ASSIGNMENTS_CANCELLED"
                | "LIVE_CANCELLATIONS_SETTLED"
                | "HANDOFF_COORDINATOR_REQUIRED"
                | "HANDOFF_COORDINATOR_FALLBACK"
                | "TASK_LIVENESS_RECOVERY"
                | "WORKER_COMPLETED"
                | "VERIFICATION_PASSED"
                | "TASK_PROGRESS"
                | "SPRINT_PLANNING_BOUND"
                | "OWNER_RETRY_REQUESTED"
                | "OWNER_ACTION_REQUIRED"
                | "OWNER_ACTION_RESOLVED"
                | "OWNER_DECISION_REQUIRED"
                | "OWNER_DECISION_CONSULTATION_UNRESOLVED"
                | "EXTERNAL_WAIT_STARTED"
                | "EXTERNAL_WAIT_ENDED"
                | "EXTERNAL_WAIT_RECHECKED"
                | "WORKER_USER_ANSWER_RECEIVED"
                | "REPLAN_REQUEST_ACCEPTED"
                | "WORKER_FAILED"
                | "RUNTIME_UNCERTAINTY_RECORDED"
                | "OWNER_REPLAN_REQUESTED"
                | "OWNER_ROUTING_QUESTION_REQUESTED"
                | "OWNER_ROUTING_QUESTION_SETTLED"
                | "PLAN_AMENDED"
                | "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED"
                | "WORKER_RELEASED"
                | "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED"
                | "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED"
                | "ASSIGNMENT_WORKTREE_RETIRED"
                | "ASSIGNMENT_WORKTREE_INTEGRATED"
        )
}

fn selected(table: &str) -> bool {
    matches!(
        table,
        "runtime_events"
            | "task_events"
            | "task_owners"
            | "runtime_tasks"
            | "runtime_nodes"
            | "task_orchestration"
            | "task_stopped"
            | "pending_questions"
            | "runtime_requests"
            | "workspace_requests"
            | "workspace_projects"
            | "tasks"
            | "reports"
            | "delegation_provisioning"
            | "trusted_channels"
            | "capacity_reservations"
            | "configuration_revisions"
            | "configuration_route_extras"
            | "attempt_route_audit"
            | "native_worktree_starts"
            | "task_workspaces"
            | "pending_deletions"
            | "workspace_integrations"
            | "assignment_worktrees"
            | "review_worktrees"
            | "task_language"
            | "work_assignments"
            | "work_assignment_attempts"
            | "peer_task_waits"
            | "attempt_process_registry"
            | "workspace_tasks"
            | "code_owner_file_leases"
            | "code_editor_epoch"
    )
}

pub(super) fn collect(
    root: &Path,
    generation: &str,
    logical_root: &str,
    tip: &super::super::log::Cursor,
    project: &str,
    cards: &[Value],
    facts: &mut FileCardFacts,
    project_metadata: bool,
) -> CoreResult<()> {
    let wanted = cards
        .iter()
        .filter_map(|row| row["runtime_task_id"].as_str())
        .collect::<HashSet<_>>();
    if !cards.iter().any(|row| row["execution_id"].is_string()) && !project_metadata {
        return Ok(());
    }
    let mut tables = HashMap::<String, Table>::new();
    scan_generation_through(root, generation, logical_root, tip, |change| {
        match change {
            Change::Reset => tables.clear(),
            Change::Row {
                table,
                columns,
                row,
            } if selected(table) => {
                tables.entry(table.to_owned()).or_default().insert(
                    table,
                    columns,
                    row,
                    &wanted,
                    project,
                    project_metadata,
                )?;
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if selected(table) => {
                let selected = tables.entry(table.to_owned()).or_default();
                selected.remove(touched)?;
                for row in rows {
                    selected.insert(table, columns, row, &wanted, project, project_metadata)?;
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    let retained = tables.get("runtime_tasks").is_some_and(|table| {
        table
            .by_task
            .values()
            .flat_map(BTreeMap::values)
            .any(|row| row["plan_json"]["_retained_execution"].is_object())
    });
    if retained {
        let report_ids = tables
            .get("reports")
            .into_iter()
            .flat_map(|table| table.by_task.values().flat_map(BTreeMap::values))
            .filter_map(|row| row["id"].as_str())
            .collect::<HashSet<_>>();
        let mut editions = Table::default();
        scan_generation_through(root, generation, logical_root, tip, |change| {
            match change {
                Change::Reset => editions = Table::default(),
                Change::Row {
                    table: "editions",
                    columns,
                    row,
                } => {
                    editions.insert("editions", columns, row, &report_ids, project, false)?;
                }
                Change::Delta {
                    table: "editions",
                    columns,
                    touched,
                    rows,
                } => {
                    editions.remove(touched)?;
                    for row in rows {
                        editions.insert("editions", columns, row, &report_ids, project, false)?;
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        facts.set_rows("editions".into(), editions.by_task);
    }
    for (name, table) in tables {
        facts.set_rows(name, table.by_task);
    }
    Ok(())
}
