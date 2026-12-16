//! Deliberate owner rework, separate from the late-message and result-review paths.
use super::{
    context, git,
    native::*,
    settings::{self, Lock},
};
use cortex_core::{
    workspace::control::{self, Binding, ReworkDisposition},
    CoreError, CoreResult, Store,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};

pub(crate) fn error(code: &'static str) -> Refused {
    let message = match code {
        "task_archived" => "Restore the task first.",
        "task_not_closed" => "Only a closed task can be returned for rework.",
        "stale_result" => "This result changed. Refresh it before requesting changes.",
        "stale_version" | "stale_epoch" => "The task changed. Refresh it before sending.",
        "merge_in_progress" => "Finish or abort the current merge first.",
        "rework_pending" => "A task returned for rework is not closed yet.",
        "invalid_message" => "Write a rework message first, within the message size limit.",
        "invalid_attachments" | "invalid_attachment" => "The attachments could not be read.",
        "write_rule_conflict" => "One message cannot both allow and deny writes to the same path.",
        "rework_target_unavailable" => "The task's target branch is unavailable.",
        "rework_target_not_checked_out" => {
            "Check out the task's target branch in the project folder first."
        }
        "rework_target_changed" => "The target branch changed. Refresh before sending.",
        "worktree_unavailable" => {
            "Cortex cannot verify the original task checkout or its retained branch. The task was not reopened."
        }
        "native_execution_binding_invalid" | "contradictory_evidence" => {
            "Cortex cannot confirm which execution to reopen."
        }
        "lost_worker_termination_unconfirmed" | "native_shutdown_unconfirmed" => {
            "Wait for every worker of this task to stop first."
        }
        "native_outside_outcome_unknown" => {
            "A previous action has an unknown outcome. Check the task activity first."
        }
        "project_inactive" => "Activate the project before returning a task for rework.",
        "native_task_route_unavailable" | "native_route_unavailable" => {
            "The task's coordinator could not be started. Check its model settings and try again."
        }
        "payload_conflict" => "This send already has different content.",
        "worktree_removed" => {
            "This task was merged and its worktree folder was deleted, so it is closed for good. Start a new task for further changes."
        }
        _ => "The task could not be returned for rework.",
    };
    refuse(code, message)
}

fn closed(record: &Value) -> bool {
    matches!(
        record["status"].as_str(),
        Some("done" | "closed_unverified")
    )
}

/// Merged by Finish with its worktree folder deleted: closed for good, never reopened.
pub(crate) fn finished_for_good(record: &Value) -> bool {
    record["status"] == "done"
        && record["integration"]["method"] == "squash"
        && record["integration"]["worktreeCleanup"] == "removed"
}

fn archived(record: &Value) -> bool {
    record["archive"].is_object()
}

fn active_merge(record: &Value) -> bool {
    let merge = &record["merge"];
    if super::integration::beside::unresolved(&merge["queuedSquash"]) {
        return true;
    }
    merge.is_object()
        && !super::integration::beside::history_only(record)
        && !(merge["finished"] == true
            && merge["gitState"] == "completed"
            && record["conflict"] == "none")
}

fn normalize(record: &mut Value, event: Option<i64>) -> bool {
    let Some(event) = event.map(|id| id.to_string()) else {
        return false;
    };
    if record["reworkEvent"] == event {
        return false;
    }
    if !record.is_object() {
        *record = json!({});
    }
    for key in [
        "status",
        "doneAt",
        "closedAs",
        "alreadyInTargetBranch",
        "notVerifiedByCortex",
        "acceptance",
        "automaticReady",
        "acceptedRevision",
        "workspaceDigest",
        "integration",
        "work",
        "worktreeCleanup",
        "archiveQuestion",
        "archiveAskAfter",
        "merge",
        "conflict",
        "result",
        "reviewActions",
        "comparisonBaseRevision",
        "baseRevision",
        "reworkAvailable",
        "resultReworkAvailable",
        "reworkUnavailableReason",
        "reworkWarnings",
        "reworkVersion",
        "reworkOwnerEpoch",
        "reworkExecutionId",
    ] {
        record.as_object_mut().unwrap().remove(key);
    }
    record["reworkEvent"] = json!(event);
    true
}

/// The previous squash, if any, that covered this member. A member's own
/// commit on the shared branch has not yet reached the sprint's target.
fn landed_in<'a>(sprint: &'a Value, task: &str) -> Option<&'a Value> {
    if sprint["merge"]["state"] == "merged" {
        Some(&sprint["merge"])
    } else if sprint["landedMembers"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|id| id == task))
    {
        Some(&sprint["previousMerge"])
    } else {
        None
    }
}

fn reopen_sprint(product: &mut Value, task: &str, prior: &Value) {
    let id = product["tasks"][task]["sprintId"].clone();
    if id.is_null() {
        return;
    }
    for sprint in product["sprints"].as_array_mut().into_iter().flatten() {
        if sprint["id"] != id {
            continue;
        }
        if sprint["checkout"]["kind"] == "worktree" && sprint["checkout"]["shared"] == true {
            // A squash closes only the members that landed in that round. Their
            // removed worktrees are not inputs to the next sprint merge.
            super::sprint_materialize::reopen_shared_round(sprint);
            let landed = sprint
                .get_mut("landedMembers")
                .and_then(Value::as_array_mut)
                .is_some_and(|members| {
                    let before = members.len();
                    members.retain(|member| member != task);
                    members.len() != before
                });
            if !landed && prior["method"] == "commit" {
                // This member's earlier commit is still on the same sprint branch.
                let commits = sprint
                    .as_object_mut()
                    .unwrap()
                    .entry("reworkedCommits")
                    .or_insert_with(|| json!([]));
                if let Some(commits) = commits.as_array_mut() {
                    commits.push(
                        json!({"method":"commit","targetBranch":prior["targetBranch"],
                        "sourceHead":prior["sourceHead"]}),
                    );
                }
            }
        }
        if sprint["queueState"] == "complete" || sprint["automaticQueue"]["taskId"] == task {
            sprint["queueState"] = json!("paused");
            sprint["pauseReason"] = json!("A task was returned for rework.");
            sprint.as_object_mut().unwrap().remove("automaticQueue");
        }
    }
}

#[cfg(test)]
mod shared_sprint_tests {
    use super::*;

    fn shared() -> Value {
        json!({"tasks":{"a":{"sprintId":"s"},"b":{"sprintId":"s"}},
            "sprints":[{"id":"s","checkout":{"kind":"worktree","shared":true},
                "taskIds":["a","b"],"queueState":"complete"}]})
    }

    #[test]
    fn shared_sprint_rework_preserves_the_unmerged_member_commit() {
        let mut saved = shared();
        let prior = json!({"method":"commit","targetBranch":"cw/shared","sourceHead":"abc"});
        assert!(landed_in(&saved["sprints"][0], "b").is_none());
        reopen_sprint(&mut saved, "b", &prior);
        let sprint = &saved["sprints"][0];
        assert!(landed_in(sprint, "b").is_none());
        assert_eq!(sprint["reworkedCommits"], json!([prior]));
        assert_eq!(sprint["queueState"], "paused");
    }

    #[test]
    fn shared_sprint_rework_of_prior_member_keeps_new_members_unmerged() {
        let mut saved = shared();
        let sprint = &mut saved["sprints"][0];
        sprint["merge"] = json!({"state":"merged","branch":"cw/prior","target":"main"});
        super::super::sprint_materialize::before_adding_members(sprint);
        sprint["taskIds"]
            .as_array_mut()
            .unwrap()
            .push(json!("later"));
        saved["tasks"]["later"] = json!({"sprintId":"s"});
        reopen_sprint(&mut saved, "a", &Value::Null);
        let sprint = &saved["sprints"][0];
        assert!(landed_in(sprint, "later").is_none());
        assert_eq!(sprint["landedMembers"], json!(["b"]));
    }

    #[test]
    fn shared_sprint_rework_reopens_a_landed_sprint_once_for_all_returning_members() {
        let mut saved = shared();
        let merge = json!({"state":"merged","branch":"cw/shared","target":"main","commit":"def"});
        saved["sprints"][0]["merge"] = merge.clone();
        assert_eq!(landed_in(&saved["sprints"][0], "b"), Some(&merge));
        let prior = json!({"method":"commit","targetBranch":"cw/shared","sourceHead":"abc"});
        reopen_sprint(&mut saved, "b", &prior);
        let sprint = &saved["sprints"][0];
        assert!(sprint.get("merge").is_none());
        assert_eq!(sprint["queueState"], "paused");
        assert_eq!(sprint["landedMembers"], json!(["a"]));
        assert!(landed_in(sprint, "b").is_none());
        assert_eq!(landed_in(sprint, "a"), Some(&merge));
        reopen_sprint(&mut saved, "a", &prior);
        let sprint = &saved["sprints"][0];
        assert_eq!(sprint["landedMembers"], json!([]));
        assert!(sprint["reworkedCommits"].is_null());
        assert_eq!(sprint["previousMerge"], merge);
    }
}

fn started_dependents(
    product: &Value,
    task: &str,
    mut started: impl FnMut(&str) -> CoreResult<bool>,
) -> CoreResult<bool> {
    let id = &product["tasks"][task]["sprintId"];
    if id.is_null() {
        return Ok(false);
    }
    let Some(members) = product["sprints"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["id"] == *id)
        .and_then(|s| s["taskIds"].as_array())
    else {
        return Ok(false);
    };
    // Walk reverse edges, including transitive dependents, without trusting the
    // saved graph to be acyclic. A task itself is never its own warning.
    let mut reached = BTreeSet::from([task]);
    let mut pending = vec![task];
    while let Some(parent) = pending.pop() {
        for id in members.iter().filter_map(Value::as_str) {
            if !reached.contains(id)
                && product["tasks"][id]["dependencies"]
                    .as_array()
                    .is_some_and(|deps| deps.iter().any(|dep| dep == parent))
            {
                if started(id)? {
                    return Ok(true);
                }
                reached.insert(id);
                pending.push(id);
            }
        }
    }
    Ok(false)
}

/// Shared by the board, detailed product read, and changed-task admission.
/// Read-only fall back to the durable event if the private overlay save was lost.
pub(super) fn project(
    store: &Store,
    project: &str,
    product: &mut Value,
    decorate: bool,
) -> Result<()> {
    project_scoped(store, project, product, decorate, None)
}

pub(super) fn project_scoped(
    store: &Store,
    project: &str,
    product: &mut Value,
    decorate: bool,
    scope: Option<&str>,
) -> Result<()> {
    let root = store.key().checkout_root().to_string_lossy();
    store
        .read(|db| project_on_scoped(db, project, &root, product, decorate, scope))
        .map_err(context::core)
}

pub(super) fn project_on(
    db: &rusqlite::Connection,
    project: &str,
    root: &str,
    product: &mut Value,
    decorate: bool,
) -> CoreResult<()> {
    project_on_scoped(db, project, root, product, decorate, None)
}

/// Apply the display-only rework fields for a card assembled by the native
/// file reader.  The file board has already validated the task/project
/// binding and supplies the terminal facts from its committed event rows.
/// Decorate task records from the same committed facts as their cards.
pub(crate) fn project_file_board(
    rows: &[Value],
    facts: &cortex_core::projections::FileCardFacts,
    root: &str,
    project: &str,
    product: &mut Value,
    worktree: impl Fn(&str) -> Option<cortex_core::workspace::worktrees::Worktree>,
) -> CoreResult<()> {
    for row in rows {
        let task = row["task_id"].as_str().ok_or(CoreError::Refused("invalid_task"))?;
        let Some(runtime) = row["runtime_task_id"].as_str() else { continue };
        for event in facts.rows("runtime_events", runtime).rev() {
            if event["type"] != "TASK_REOPENED" {
                continue;
            }
            let payload = file_event(event)?;
            if payload["origin"] != "owner_rework" {
                continue;
            }
            let record = &mut product["tasks"][task];
            let prior = record["integration"].clone();
            if normalize(record, event["id"].as_i64()) {
                apply_rework_baseline(
                    record,
                    payload["baseRevision"].as_str(),
                    payload["targetBranch"].as_str(),
                    payload["resetChangesBase"] == true || payload["resetChangesBase"] == 1,
                    payload["worktree"]["branch"].as_str(),
                    payload["closed"].get("prAttempt"),
                );
                if let Some(tree) = worktree(runtime) {
                    context::set_worktree(record, &tree);
                }
                reopen_sprint(product, task, &prior);
            }
            break;
        }
    }
    let started: BTreeSet<_> = rows
        .iter()
        .filter(|row| row["execution_id"].is_string())
        .filter_map(|row| row["task_id"].as_str())
        .collect();
    for row in rows {
        let task = row["task_id"].as_str().ok_or(CoreError::Refused("invalid_task"))?;
        let execution = row["execution_id"].as_str();
        let runtime = row["runtime_task_id"].as_str();
        let state = row["state"].as_str();
        let record = &product["tasks"][task];
        let recorded_close = execution.is_some_and(|execution| {
            cortex_core::projections::file_unconfirmed_close_at(facts, project, task, execution, runtime).is_some()
        });
        let closed = closed(record) || recorded_close;
        let resolved = state == Some("COMPLETED") && runtime.is_some_and(|runtime| {
            facts.rows("runtime_events", runtime).rev()
                .find(|event| matches!(event["type"].as_str(),
                    Some("OWNER_TASK_RESOLVED" | "USER_FORCE_FINISHED" | "TASK_REOPENED")))
                .is_some_and(|event| event["type"] != "TASK_REOPENED")
        });
        let allowed = |closed| file_rework_allowed(row, facts, root, closed, resolved);
        let version = row["version"].as_i64();
        if !closed && !resolved && state == Some("COMPLETED") {
            if !archived(record) && record["purged"] != true && !active_merge(record) {
                if let (Some(execution), Ok(Some(epoch))) = (execution, allowed(true)) {
                    let record = &mut product["tasks"][task];
                    record["resultReworkAvailable"] = json!(true);
                    record["reworkVersion"] = json!(version.map(|v| v.to_string()));
                    record["reworkOwnerEpoch"] = json!(epoch.to_string());
                    record["reworkExecutionId"] = json!(execution);
                }
            }
            continue;
        }
        if !closed && !archived(record) && record["reworkEvent"].is_null()
            && !resolved && !matches!(state, Some("CANCELLED" | "FAILED"))
        {
            continue;
        }
        let decision = if archived(record) {
            Err("task_archived")
        } else if record["purged"] == true {
            Err("invalid_task")
        } else if finished_for_good(record) {
            Err("worktree_removed")
        } else if active_merge(record) {
            Err("merge_in_progress")
        } else {
            allowed(closed)
        };
        let warns = decision.is_ok()
            && started_dependents(product, task, |dependent| Ok(started.contains(dependent)))?;
        let record = &mut product["tasks"][task];
        record["reworkAvailable"] = json!(decision.is_ok());
        record["reworkWarnings"] = if warns { json!(["dependents_started"]) } else { json!([]) };
        match decision {
            Ok(epoch) => {
                record["reworkUnavailableReason"] = Value::Null;
                record["reworkVersion"] = json!(version.map(|v| v.to_string()));
                record["reworkOwnerEpoch"] = json!(epoch.map(|n| n.to_string()));
                record["reworkExecutionId"] = json!(execution);
            }
            Err(code) => {
                record["reworkUnavailableReason"] = json!(code);
                for key in ["reworkVersion", "reworkOwnerEpoch", "reworkExecutionId"] {
                    record.as_object_mut().unwrap().remove(key);
                }
            }
        }
    }
    Ok(())
}

fn file_event(event: &Value) -> CoreResult<Value> {
    Ok(serde_json::from_str(event["payload_json"].as_str()
        .ok_or(CoreError::Refused("unsupported_storage"))?)?)
}

fn file_rework_allowed(
    row: &Value,
    facts: &cortex_core::projections::FileCardFacts,
    root: &str,
    closed: bool,
    resolved: bool,
) -> std::result::Result<Option<i64>, &'static str> {
    let bad_binding = "native_execution_binding_invalid";
    let runtime = match (row["execution_id"].as_str(), row["runtime_task_id"].as_str()) {
        (Some(_), Some(runtime)) => runtime,
        (None, None) if closed => return Ok(None),
        _ => return Err(bad_binding),
    };
    let epoch = row["owner_epoch"].as_i64().filter(|n| *n > 0).ok_or(bad_binding)?;
    let state = row["state"].as_str().ok_or(bad_binding)?;
    if row["session_root"] != root || row["session_task"] != runtime
        || row["project_root"] != root || row["execution_epoch"] != epoch
        || row["revision"].as_i64().is_none_or(|rev| rev < 0)
        || row["start_state"] == "unknown"
        || (state == "COMPLETED" && row["blocker"].as_str().is_some_and(|s| !s.is_empty()))
        || !facts.rows("runtime_events", runtime).any(|event| {
            matches!(event["type"].as_str(), Some("TASK_CREATED" | "NATIVE_TASK_ADOPTED"))
                && file_event(event).is_ok_and(|event| event["execution_host"] == "rust")
        })
    {
        return Err(bad_binding);
    }
    if !(matches!(state, "CANCELLED" | "FAILED")
        || state == "COMPLETED" && (closed || resolved)
        || state == "PAUSED" && closed)
    {
        return Err("task_not_closed");
    }
    if facts.rows("delegation_provisioning", runtime).any(|row| row["status"] != "terminated")
        || facts.rows("capacity_reservations", runtime).any(|row| row["state"] != "released")
    {
        return Err("lost_worker_termination_unconfirmed");
    }
    if cortex_core::lifecycle::effects::has_unsettled_execution_receipts(
        facts.rows("runtime_requests", runtime),
    ) {
        return Err("native_outside_outcome_unknown");
    }
    Ok(Some(epoch))
}

fn project_on_scoped(
    db: &rusqlite::Connection,
    project: &str,
    root: &str,
    product: &mut Value,
    decorate: bool,
    scope: Option<&str>,
) -> CoreResult<()> {
    let filter = super::task_scope_sql(scope, 4);
    let mut query = db.prepare(&format!(
        "SELECT t.task_id,t.version,t.execution_id,e.runtime_task_id,r.state FROM workspace_tasks t
         JOIN workspace_projects p USING(project_id)
         LEFT JOIN workspace_executions e ON e.execution_id=t.execution_id AND e.task_id=t.task_id
         LEFT JOIN runtime_tasks r ON r.task_id=e.runtime_task_id
         WHERE t.project_id=? AND p.project_root=? AND p.activated_by=?
         {filter} ORDER BY t.sequence LIMIT 10001",
    ))?;
    let rows = query
        .query_map((project, root, crate::actor(), scope), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.len() > 10000 {
        return Err(CoreError::Refused("machine_reply_too_large"));
    }
    for (task, _, _, runtime, _) in &rows {
        if let Some(runtime) = runtime {
            normalize_on(db, project, product, task, runtime)?;
        }
    }
    if !decorate {
        return Ok(());
    }
    let started: BTreeSet<_> = rows
        .iter()
        .filter(|r| r.2.is_some())
        .map(|r| r.0.clone())
        .collect();
    let mut other_started = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM workspace_tasks WHERE task_id=? AND project_id=? AND execution_id IS NOT NULL)",
    )?;
    for (task, version, execution, runtime, state) in rows {
        let record = &product["tasks"][&task];
        let recorded_close = match &execution {
            Some(execution) => {
                control::unconfirmed_close_current(db, project, root, &task, execution)?
            }
            None => false,
        };
        let closed = closed(record) || recorded_close;
        let resolved = match (&state, &runtime) {
            (Some(state), Some(runtime)) if state == "COMPLETED" => {
                control::owner_resolution_current(db, runtime)?
            }
            _ => false,
        };
        if !closed && !resolved && state.as_deref() == Some("COMPLETED") {
            if let (Some(execution), Some(runtime)) = (&execution, &runtime) {
                if !archived(record) && record["purged"] != true && !active_merge(record) {
                    let promotion = control::rework_binding_for_execution(
                        db,
                        root,
                        project,
                        &crate::actor(),
                        execution,
                    )
                    .and_then(|b| {
                        control::rework_allowed(db, runtime, true, false).map(|_| b.owner.epoch)
                    });
                    if let Ok(epoch) = promotion {
                        let record = &mut product["tasks"][&task];
                        record["resultReworkAvailable"] = json!(true);
                        record["reworkVersion"] = json!(version.to_string());
                        record["reworkOwnerEpoch"] = json!(epoch.to_string());
                        record["reworkExecutionId"] = json!(execution);
                    }
                }
            }
            continue;
        }
        if !closed
            && !archived(record)
            && record["reworkEvent"].is_null()
            && !resolved
            && !matches!(state.as_deref(), Some("CANCELLED" | "FAILED"))
        {
            continue;
        }
        let decision = if archived(record) {
            Err(CoreError::Refused("task_archived"))
        } else if record["purged"] == true {
            Err(CoreError::Refused("invalid_task"))
        } else if finished_for_good(record) {
            Err(CoreError::Refused("worktree_removed"))
        } else if active_merge(record) {
            Err(CoreError::Refused("merge_in_progress"))
        } else {
            match (&execution, &runtime) {
                (Some(execution), Some(runtime)) => control::rework_binding_for_execution(
                    db,
                    root,
                    project,
                    &crate::actor(),
                    execution,
                )
                .and_then(|b| {
                    control::rework_allowed(db, runtime, closed, false).map(|_| Some(b.owner.epoch))
                }),
                (None, None) if closed => Ok(None),
                _ => Err(CoreError::Refused("native_execution_binding_invalid")),
            }
        };
        let warns = decision.is_ok()
            && started_dependents(product, &task, |dependent| {
                if started.contains(dependent) || scope.is_none() {
                    return Ok(started.contains(dependent));
                }
                Ok(other_started.query_row((dependent, project), |r| r.get(0))?)
            })?;
        let record = &mut product["tasks"][&task];
        record["reworkAvailable"] = json!(decision.is_ok());
        record["reworkWarnings"] = if warns {
            json!(["dependents_started"])
        } else {
            json!([])
        };
        match decision {
            Ok(epoch) => {
                record["reworkUnavailableReason"] = Value::Null;
                record["reworkVersion"] = json!(version.to_string());
                record["reworkOwnerEpoch"] = json!(epoch.map(|n| n.to_string()));
                record["reworkExecutionId"] = json!(execution);
            }
            Err(CoreError::Refused(code)) => {
                record["reworkUnavailableReason"] = json!(code);
                for key in ["reworkVersion", "reworkOwnerEpoch", "reworkExecutionId"] {
                    record.as_object_mut().unwrap().remove(key);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) fn open_rework(task: &Value) -> bool {
    task["reworkEvent"].is_string() && !closed(task) && task["purged"] != true
}

pub(super) fn normalize_on(
    db: &Connection,
    project: &str,
    product: &mut Value,
    task: &str,
    runtime: &str,
) -> CoreResult<()> {
    let event = control::owner_rework_event(db, runtime)?;
    let record = &mut product["tasks"][task];
    let prior = if event.is_some() {
        record["integration"].clone()
    } else {
        Value::Null
    };
    if normalize(record, event) {
        let (base, target, reset_changes_base, replacement, previous_pr):
            (Option<String>, Option<String>, bool, Option<String>, Option<String>) = db.query_row(
            "SELECT json_extract(payload_json,'$.baseRevision'),json_extract(payload_json,'$.targetBranch'),
                    COALESCE(json_extract(payload_json,'$.resetChangesBase'),0),
                    json_extract(payload_json,'$.worktree.branch'),
                    json_extract(payload_json,'$.closed.prAttempt')
             FROM runtime_events WHERE id=? AND task_id=?",
            (event, runtime), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let previous_pr = previous_pr.and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        apply_rework_baseline(
            record,
            base.as_deref(),
            target.as_deref(),
            reset_changes_base,
            replacement.as_deref(),
            previous_pr.as_ref(),
        );
        if let Some(tree) = cortex_core::workspace::worktrees::owned_on(db, project, task)? {
            context::set_worktree(record, &tree);
        }
        reopen_sprint(product, task, &prior);
    }
    Ok(())
}

fn apply_rework_baseline(
    record: &mut Value,
    base: Option<&str>,
    target: Option<&str>,
    reset_changes_base: bool,
    replacement: Option<&str>,
    previous_pr: Option<&Value>,
) {
    // Only a durable replacement branch can leave a confirmed PR behind.
    let attempt = &record["prAttempt"];
    if reset_changes_base
        && attempt["state"] == "confirmed"
        && previous_pr == Some(attempt)
        && attempt["head"].as_str().zip(replacement).is_some_and(|(previous, new)| previous != new)
    {
        record.as_object_mut().unwrap().remove("prAttempt");
    }
    if reset_changes_base {
        record.as_object_mut().unwrap().remove("changesBaseRevision");
    }
    if let Some(base) = base {
        record["baseRevision"] = json!(base);
        if let Some(target) = target {
            record["targetBranch"] = json!(target);
        }
    }
}

/// Old overlay-only dispositions did not record a runtime close event. Do not
/// let a plain owner message reopen one of those, including archived tasks.
#[derive(Clone)]
pub(crate) struct SprintPlanningPrompt {
    pub observed: Value,
    pub run: Value,
}

pub(crate) fn with_plain_prompt_guard<T>(
    store: &Store,
    state: &Path,
    project: &str,
    execution: &str,
    held_lock: Option<&Lock>,
    planning: Option<&SprintPlanningPrompt>,
    action: impl FnOnce() -> CoreResult<T>,
) -> CoreResult<T> {
    let _lock = if held_lock.is_none() {
        Some(Lock::new(state, "machine.lock").map_err(|e| CoreError::Refused(e.code))?)
    } else {
        None
    };
    let mut product = product(state, project).map_err(|e| CoreError::Refused(e.code))?;
    store.read(|db| {
        let root = store.key().checkout_root().to_string_lossy();
        let b =
            control::rework_binding_for_execution(db, &root, project, &crate::actor(), execution)?;
        if let Some(planning) = planning {
            let stale = || CoreError::Refused("planning_observation_stale");
            let sprint = planning.observed["id"].as_str().ok_or_else(stale)?;
            let index = super::sprint_live::sprint_index(&product, project, sprint).map_err(|_| stale())?;
            let current = &product["sprints"][index];
            if *current != planning.observed
                || current["planningTaskId"] != b.draft
                || planning.run["runtimeTask"] != b.task
                || !current["archivedAt"].is_null()
                || (!current["deleting"].is_null() && current["deleting"] != false)
                || !current["materializedVersion"].is_null()
                || !matches!(current["planning"].as_str(), Some("planning" | "question" | "ready"))
                || !cortex_core::lifecycle::sprint_planning::enabled(db, &b.task)?
            {
                return Err(stale());
            }
            let completed: Option<i64> = db.query_row(
                "SELECT max(e.id) FROM runtime_tasks t JOIN runtime_events e ON t.task_id=e.task_id
                 WHERE t.task_id=? AND t.state='COMPLETED' AND e.actor='runtime'
                 AND e.type='TASK_STATE_CHANGED' AND json_extract(e.payload_json,'$.state')='COMPLETED'",
                [&b.task],
                |row| row.get(0),
            )?;
            if completed.is_none() || completed != planning.run["handled"].as_i64() {
                return Err(stale());
            }
        }
        normalize_on(db, project, &mut product, &b.draft, &b.task)?;
        let record = &product["tasks"][&b.draft];
        if closed(record)
            || archived(record)
            || control::unconfirmed_close_current(db, project, &root, &b.draft, execution)?
            || control::owner_resolution_current(db, &b.task)?
        {
            return Err(CoreError::Refused("task_not_resumable"));
        }
        Ok(())
    })?;
    action()
}

pub(crate) fn with_plain_start_guard(
    state: &Path,
    project: &str,
    request: &Value,
    queued: Option<(&Store, &super::sprint_live::Expectation)>,
    start: impl FnOnce(Option<&cortex_core::workspace::SprintParallelStart>) -> CoreResult<Value>,
) -> CoreResult<Value> {
    let _lock = Lock::new(state, "machine.lock").map_err(|e| CoreError::Refused(e.code))?;
    let task = request["target"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_task"))?;
    let mut saved = product(state, project).map_err(|e| CoreError::Refused(e.code))?;
    let parallel = queued
        .map(|(store, expected)| {
            super::sprint_live::check_start(store, &saved, project, expected, task)
        })
        .transpose()?
        .flatten();
    if closed(&saved["tasks"][task]) || archived(&saved["tasks"][task]) {
        return Err(CoreError::Refused("task_not_resumable"));
    }
    let admitted = start(parallel.as_ref())?;
    // A rejected or replayed Start never lifts a hold. Fresh Start already
    // owns the machine lock for admission, including the worktree path.
    if admitted["fresh"] == true && remove_archive_hold(&mut saved["tasks"][task]) {
        let path = product_path(state, project).map_err(|e| CoreError::Refused(e.code))?;
        settings::write_json(&path, &saved).map_err(|e| CoreError::Refused(e.code))?;
    }
    Ok(admitted)
}

pub(crate) fn remove_archive_hold(record: &mut Value) -> bool {
    record
        .as_object_mut()
        .is_some_and(|record| record.remove("archiveHold").is_some())
}

pub(crate) fn preflight(
    store: &Store,
    state: &Path,
    project: &str,
    request: &Value,
) -> CoreResult<(Option<Binding>, Option<Value>)> {
    let _lock = Lock::new(state, "machine.lock").map_err(|e| CoreError::Refused(e.code))?;
    let mut product = product(state, project).map_err(|e| CoreError::Refused(e.code))?;
    let root = store.key().checkout_root().to_string_lossy();
    let task = request["taskId"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_task"))?;
    if archived(&product["tasks"][task]) {
        return Err(CoreError::Refused("task_archived"));
    }
    if request["executionId"].is_null() {
        let prior = cortex_core::workspace::initial_rework_replay(
            store,
            project,
            &crate::actor(),
            request,
        )?;
        if prior.is_none() {
            let record = &product["tasks"][task];
            if !closed(record) || record["purged"] == true {
                return Err(CoreError::Refused("task_not_closed"));
            }
            if finished_for_good(record) {
                return Err(CoreError::Refused("worktree_removed"));
            }
            if active_merge(record) {
                return Err(CoreError::Refused("merge_in_progress"));
            }
            store.read(|db| {
                let (version, execution): (i64, Option<String>) = db.query_row(
                    "SELECT t.version,t.execution_id FROM workspace_tasks t JOIN workspace_projects p USING(project_id)
                     WHERE t.project_id=? AND t.task_id=? AND p.project_root=? AND p.activated_by=?",
                    (project, task, &*root, crate::actor()), |r| Ok((r.get(0)?, r.get(1)?)),
                ).optional()?.ok_or(CoreError::Refused("invalid_task"))?;
                if version.to_string() != request["expectedVersion"] || execution.is_some() {
                    return Err(CoreError::Refused("stale_version"));
                }
                Ok(())
            })?;
        }
        return Ok((None, prior));
    }
    store.read(|db| {
        let b = control::rework_binding(db, &root, project, &crate::actor(), request)?;
        let replay = control::replay_rework(db, &b, request)?;
        if replay.is_none() {
            normalize_on(db, project, &mut product, &b.draft, &b.task)?;
            let record = &product["tasks"][&b.draft];
            let result_bound = control::rework_result_current(db, &b.task, request)?;
            if b.version.to_string() != request["expectedVersion"] {
                return Err(CoreError::Refused("stale_version"));
            }
            if record["purged"] == true {
                return Err(CoreError::Refused("invalid_task"));
            }
            if finished_for_good(record) {
                return Err(CoreError::Refused("worktree_removed"));
            }
            if active_merge(record) {
                return Err(CoreError::Refused("merge_in_progress"));
            }
            let closed = closed(record)
                || control::unconfirmed_close_current(
                    db,
                    project,
                    &root,
                    &b.draft,
                    request["executionId"].as_str().unwrap(),
                )?;
            control::rework_allowed(db, &b.task, closed || result_bound, archived(record))?;
        }
        Ok((Some(b), replay))
    })
}

pub(crate) fn admit(
    store: &Store,
    state: &Path,
    project: &str,
    request: &Value,
    capture: Option<&cortex_core::input::Capture>,
    result_witness: Option<&super::side_chat::ResultWitness>,
) -> Result<(Value, Option<Binding>)> {
    let _repo = Lock::long(
        state,
        &git::repo_lock(store.key().checkout_root()),
        "git_in_progress",
        "Cortex is preparing the checkout for rework.",
    )?;
    let lock = Lock::new(state, "machine.lock")?;
    let mut product = product(state, project)?;
    let root = store.key().checkout_root().to_string_lossy();
    let task = string(request, "taskId")?;
    let actor = crate::actor();
    let at = store.key().checkout_root();
    if super::pull_handoff::active(&super::pull_handoff::read(state, project, at)?)
        && !cortex_core::workspace::draft_worktree_selected(store, project, &actor, task)
            .map_err(|e| error(e.code()))?
    {
        return Err(super::pull_handoff::busy());
    }
    settings::idle(state, project, task, &lock)?;
    let binding = if request["executionId"].is_null() {
        None
    } else {
        Some(
            store
                .read(|db| {
                    let b = control::rework_binding(db, &root, project, &actor, request)?;
                    normalize_on(db, project, &mut product, &b.draft, &b.task)?;
                    Ok(b)
                })
                .map_err(|e| error(e.code()))?,
        )
    };
    let record = &product["tasks"][task];
    if archived(record) {
        return Err(error("task_archived"));
    }
    if record["purged"] == true {
        return Err(error("invalid_task"));
    }
    if active_merge(record) {
        return Err(error("merge_in_progress"));
    }
    let history = json!({"status":record["status"],"closedAs":record["closedAs"],
        "doneAt":record["doneAt"],"notVerifiedByCortex":record["notVerifiedByCortex"],
        "acceptance":record["acceptance"],"integration":record["integration"],"prAttempt":record["prAttempt"],
        "alreadyInTargetBranch":record["alreadyInTargetBranch"],
        "worktreeCleanup":record["worktreeCleanup"],"baseRevision":record["baseRevision"]});
    let (mut receipt, b) = if let Some(b) = binding {
        let contained_target = record["alreadyInTargetBranch"].as_str();
        let mut integrated = contained_target.is_some()
            || record["work"] == "merged"
            || (record["integration"].is_object() && record["integration"]["method"] != "pr");
        let mut target = contained_target
            .or_else(|| record["integration"]["targetBranch"].as_str())
            .or_else(|| record["targetBranch"].as_str())
            .or_else(|| {
                (record["checkout"]["kind"] == "main")
                    .then(|| record["checkout"]["branch"].as_str())
                    .flatten()
            })
            .filter(|name| !name.is_empty());
        if let Some(sprint) = product["sprints"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|s| {
                s["id"] == record["sprintId"]
                    && s["checkout"]["kind"] == "worktree"
                    && s["checkout"]["shared"] == true
            })
        {
            // A member's own commit lands on the sprint branch. Until the sprint
            // itself lands it must reuse that witnessed checkout. After landing,
            // start the next shared round at the actual sprint target.
            let merge = landed_in(sprint, task);
            integrated = merge.is_some();
            if let Some(merge) = merge {
                target = merge["target"].as_str().filter(|name| !name.is_empty());
            }
        }
        let directory = if cortex_core::workspace::worktrees::owned(store, project, &b.draft)
            .map_err(|e| error(e.code()))?
            .is_some()
        {
            super::worktree_directory(state).map_err(|e| error(e.code()))?
        } else {
            std::path::PathBuf::new()
        };
        if let Some(witness) = result_witness {
            super::side_chat::verify_promotion(store, project, task, request, record, witness)
                .map_err(|_| error("stale_result"))?;
        } else if request.get("resultVersion").is_some() {
            return Err(error("stale_result"));
        }
        let receipt = control::rework(
            store,
            project,
            &actor,
            request,
            capture,
            ReworkDisposition {
                archived: false,
                closed: closed(record),
                integrated,
                target,
                history,
                worktree_root: &directory,
            },
        )
        .map_err(|e| error(e.code()))?;
        (receipt, b)
    } else {
        if !closed(record) {
            return Err(error("task_not_closed"));
        }
        let needs_worktree =
            cortex_core::workspace::draft_worktree_selected(store, project, &actor, task)
                .map_err(|e| error(e.code()))?;
        let directory = needs_worktree
            .then(|| super::worktree_directory(state))
            .transpose()
            .map_err(|e| error(e.code()))?;
        let started = cortex_core::workspace::start_native_rework(
            store,
            project,
            &actor,
            request,
            capture,
            history,
            directory.as_deref(),
        )
        .map_err(|e| error(e.code()))?;
        let receipt = started["receipt"].clone();
        if started["fresh"] != true {
            return Ok((receipt, None));
        }
        let execution = string(&receipt, "target")?;
        let b = store
            .read(|db| control::binding(db, &root, project, &actor, execution))
            .map_err(|e| error(e.code()))?;
        (receipt, b)
    };
    // Core is authoritative. If the file cannot be replaced, reads still mask
    // the old disposition using the committed event. Do not claim the send failed.
    let saved = store
        .read(|db| normalize_on(db, project, &mut product, &b.draft, &b.task))
        .map_err(context::core)
        .and_then(|()| {
            remove_archive_hold(&mut product["tasks"][&b.draft]);
            product_path(state, project)
        })
        .and_then(|path| settings::write_json(&path, &product));
    if saved.is_err() {
        receipt["overlayPending"] = json!(true);
    }
    Ok((receipt, Some(b)))
}
