use super::{field, number, FileCardFacts, CLOSE_UNCONFIRMED};
use serde_json::Value;

pub(super) fn payload(row: &Value) -> Value {
    field(row, "payload_json")
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or(Value::Null)
}

pub(super) fn file_owner_completed_externally(facts: &FileCardFacts, runtime: &str) -> bool {
    facts
        .rows("runtime_events", runtime)
        .rev()
        .take_while(|row| field(row, "type") != Some("TASK_REOPENED"))
        .any(|row| {
            field(row, "type") == Some("OWNER_TASK_RESOLVED")
                && payload(row)["disposition"] == "external"
        })
}

pub(super) fn file_external_close_blocker(
    facts: &FileCardFacts,
    task: &str,
) -> Option<(String, Option<String>)> {
    let candidate = |rows, status, retired, role, assignment| -> Option<_> {
        facts
            .rows(rows, task)
            .filter(|row| field(row, status).is_some_and(|status| status != retired))
            .filter_map(|row| {
                Some((
                    field(row, role)?.to_owned(),
                    field(row, assignment)
                        .or_else(|| field(row, "attempt_id"))
                        .map(str::to_owned),
                ))
            })
            .min()
    };
    candidate(
        "delegation_provisioning",
        "status",
        "terminated",
        "role_id",
        "assignment_id",
    )
    .or_else(|| {
        candidate(
            "capacity_reservations",
            "state",
            "released",
            "kind",
            "assignment_ref",
        )
    })
}

pub(super) fn file_checkout_consultation(
    facts: &FileCardFacts,
    task: &str,
    revision: i64,
) -> Option<String> {
    let events = facts
        .rows("runtime_events", task)
        .filter(|row| field(row, "actor") == Some("runtime"));
    let plan = events
        .clone()
        .rev()
        .find(|row| {
            matches!(field(row, "type"), Some("PLAN_ACCEPTED" | "PLAN_AMENDED"))
                && payload(row)["revision"] == revision
        })
        .map_or(0, |row| number(row, "id"));
    events.clone().rev().find_map(|request| {
        if field(request, "type") != Some("ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED") {
            return None;
        }
        let body = payload(request);
        let subject = &body["subject"];
        let assignment = field(subject, "assignment_ref")?;
        let current = subject["current_revision"] == revision
            && subject["current_plan_event"] == plan
            && facts.rows("assignment_worktrees", task).any(|row| {
                field(row, "assignment_ref") == Some(assignment)
                    && matches!(field(row, "state"), Some("bound" | "integrating"))
            })
            && !events.clone().any(|event| {
                let body = payload(event);
                (field(event, "type") == Some("ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED")
                    && body["request_event"] == number(request, "id")
                    && matches!(field(&body, "outcome"), Some("ask_owner" | "basis_changed")))
                    || (field(event, "type") == Some("ASSIGNMENT_WORKTREE_RETIRED")
                        && field(&body, "assignment_ref") == Some(assignment))
            });
        current.then(|| assignment.to_owned())
    })
}

/// A close receipt binds to the displayed execution and the current rework generation.
pub fn file_unconfirmed_close_at(
    facts: &FileCardFacts,
    project: &str,
    task: &str,
    execution: &str,
    runtime: Option<&str>,
) -> Option<String> {
    let generation = runtime
        .and_then(|runtime| {
            facts.rows("runtime_events", runtime).rev().find(|row| {
                field(row, "type") == Some("TASK_REOPENED")
                    && payload(row)["origin"] == "owner_rework"
            })
        })
        .map(|row| number(row, "id").to_string())
        .unwrap_or_default();
    let request_id = format!("/close-unconfirmed/{task}/{generation:0>129}");
    let owner = facts
        .rows("workspace_projects", project)
        .next()
        .and_then(|row| field(row, "activated_by"))?;
    facts.rows("workspace_requests", project).find_map(|row| {
        if field(row, "operation") != Some(CLOSE_UNCONFIRMED)
            || field(row, "request_id") != Some(request_id.as_str())
            || field(row, "actor_id") != Some(owner)
        {
            return None;
        }
        let receipt: Value = serde_json::from_str(field(row, "receipt_json")?).ok()?;
        (field(&receipt, "executionId") == Some(execution))
            .then(|| field(&receipt, "closedAt").map(str::to_owned))
            .flatten()
    })
}
