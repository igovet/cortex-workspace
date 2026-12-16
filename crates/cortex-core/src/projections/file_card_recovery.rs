//! File-state helpers for task-card recovery and liveness presentation.
//!
//! These functions intentionally consume decoded rows. They keep the direct
//! reader independent of the temporary SQLite projection while preserving the
//! conservative evidence rules used by the SQL reader.

use super::FileCardFacts;
use serde_json::Value;

fn text<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}
fn num(row: &Value, key: &str) -> i64 {
    row.get(key).and_then(Value::as_i64).unwrap_or_default()
}
fn payload(row: &Value) -> Option<Value> {
    let value = row.get("payload_json")?;
    value.as_object().cloned().map(Value::Object).or_else(|| {
        value
            .as_str()
            .and_then(|raw| serde_json::from_str(raw).ok())
    })
}

/// Returns the owner-facing liveness notice represented by the newest
/// recovery event after the latest progress event.
pub(crate) fn exposed_liveness(events: &[Value]) -> Option<Value> {
    use crate::lifecycle::liveness::{exposed_payload, PROGRESS, RECOVERY_EVENT};
    let mut newest = events.iter().rev();
    let event = newest.find(|row| matches!(text(row, "type"), Some(kind) if kind == RECOVERY_EVENT || PROGRESS.contains(&kind)))?;
    if text(event, "type") != Some(RECOVERY_EVENT) {
        return None;
    }
    payload(event).map(|payload| exposed_payload(&payload))
}

/// Native recovery has a recorded blocker, or is an interrupted turn once all
/// host-owned provisioning and reservations have settled.
pub(crate) fn native_recovery_reason(
    events: &[Value],
    task_row: &Value,
    provisioning: &[Value],
    reservations: &[Value],
) -> Option<String> {
    let native = events.iter().any(|row| {
        matches!(
            text(row, "type"),
            Some("TASK_CREATED" | "NATIVE_TASK_ADOPTED")
        ) && payload(row).and_then(|v| {
            v.get("execution_host")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }) == Some("rust".to_owned())
    });
    if !native {
        return None;
    }
    if let Some(blocker) = text(task_row, "blocker").filter(|v| !v.is_empty()) {
        return Some(blocker.chars().take(1000).collect());
    }
    let live = provisioning
        .iter()
        .any(|r| text(r, "status") != Some("terminated"))
        || reservations
            .iter()
            .any(|r| text(r, "state") != Some("released"));
    (!live).then(|| "turn_interrupted".to_owned())
}

/// Distinguishes a live native exit from one whose evidence is ambiguous.
pub(crate) fn native_exit_hold(
    events: &[Value],
    provisioning: &[Value],
    reservations: &[Value],
) -> Option<&'static str> {
    let native = events.iter().any(|row| {
        matches!(
            text(row, "type"),
            Some("TASK_CREATED" | "NATIVE_TASK_ADOPTED")
        ) && payload(row).and_then(|v| {
            v.get("execution_host")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }) == Some("rust".to_owned())
    });
    if !native {
        return None;
    }
    let held = provisioning
        .iter()
        .any(|r| text(r, "status") != Some("terminated"))
        || reservations
            .iter()
            .any(|r| text(r, "state") != Some("released"));
    if !held {
        return None;
    }
    let live = provisioning
        .iter()
        .any(|r| !matches!(text(r, "status"), Some("terminated" | "ambiguous")))
        || reservations
            .iter()
            .any(|r| !matches!(text(r, "state"), Some("released" | "ambiguous")));
    Some(if live {
        "process_exit_pending"
    } else {
        "process_exit_unconfirmed"
    })
}

/// Detects cancelled workers whose host process has not settled yet.
pub(crate) fn cancelled_worker_roles(
    events: &[Value],
    provisioning: &[Value],
    reservations: &[Value],
) -> Option<String> {
    let cancel = events
        .iter()
        .filter(|r| text(r, "type") == Some("LIVE_ASSIGNMENTS_CANCELLED"))
        .filter(|r| {
            payload(r).and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_owned))
                == Some("replanning".to_owned())
        })
        .max_by_key(|r| num(r, "id"))?;
    let settled = events.iter().any(|r| {
        text(r, "type") == Some("LIVE_CANCELLATIONS_SETTLED")
            && num(r, "id") > num(cancel, "id")
            && payload(r)
                .and_then(|v| v["through"].as_i64())
                .unwrap_or_else(|| num(r, "id"))
                >= num(cancel, "id")
    });
    if settled {
        return None;
    }
    let cancel_body = payload(cancel)?;
    let refs = cancel_body.get("assignment_refs")?.as_array()?;
    let mut roles = Vec::new();
    for reference in refs.iter().filter_map(Value::as_str) {
        let active = provisioning.iter().any(|r| {
            text(r, "idempotency_key") == Some(reference)
                && !matches!(text(r, "status"), Some("terminated" | "ambiguous"))
        }) || reservations.iter().any(|r| {
            text(r, "assignment_ref") == Some(reference)
                && !matches!(text(r, "state"), Some("released" | "ambiguous"))
        });
        if active {
            if let Some(role) = provisioning
                .iter()
                .find(|r| text(r, "idempotency_key") == Some(reference))
                .and_then(|r| text(r, "role_id"))
            {
                let role = role.strip_prefix("worker-").unwrap_or(role);
                if !roles.iter().any(|v: &String| v == role) {
                    roles.push(role.to_owned());
                }
            }
        }
    }
    roles.sort_unstable();
    (!roles.is_empty()).then(|| roles.join(",").chars().take(200).collect())
}

/// File-state adapter for the liveness helper. The caller supplies the task's
/// runtime event rows from the same committed card cursor.
pub(crate) fn exposed_liveness_facts(facts: &FileCardFacts, task: &str) -> Option<Value> {
    let rows = facts
        .rows("runtime_events", task)
        .cloned()
        .collect::<Vec<_>>();
    exposed_liveness(&rows)
}

pub(crate) fn native_recovery_reason_facts(
    facts: &FileCardFacts,
    task: &str,
    task_row: &Value,
) -> Option<String> {
    let events = facts
        .rows("runtime_events", task)
        .cloned()
        .collect::<Vec<_>>();
    let provisioning = facts
        .rows("delegation_provisioning", task)
        .cloned()
        .collect::<Vec<_>>();
    let reservations = facts
        .rows("capacity_reservations", task)
        .cloned()
        .collect::<Vec<_>>();
    native_recovery_reason(&events, task_row, &provisioning, &reservations)
}

pub(crate) fn native_exit_hold_facts(facts: &FileCardFacts, task: &str) -> Option<&'static str> {
    let events = facts
        .rows("runtime_events", task)
        .cloned()
        .collect::<Vec<_>>();
    let provisioning = facts
        .rows("delegation_provisioning", task)
        .cloned()
        .collect::<Vec<_>>();
    let reservations = facts
        .rows("capacity_reservations", task)
        .cloned()
        .collect::<Vec<_>>();
    native_exit_hold(&events, &provisioning, &reservations)
}

pub(crate) fn cancelled_worker_roles_facts(facts: &FileCardFacts, task: &str) -> Option<String> {
    let events = facts
        .rows("runtime_events", task)
        .cloned()
        .collect::<Vec<_>>();
    let provisioning = facts
        .rows("delegation_provisioning", task)
        .cloned()
        .collect::<Vec<_>>();
    let reservations = facts
        .rows("capacity_reservations", task)
        .cloned()
        .collect::<Vec<_>>();
    cancelled_worker_roles(&events, &provisioning, &reservations)
}

/// Startup state is only considered stopped when a durable task_stopped row is
/// present. This prevents a stale start marker from claiming a stop.
pub(crate) fn starter_stopped(facts: &FileCardFacts, task: &str) -> bool {
    facts.rows("task_stopped", task).next().is_some()
}

/// Whether an owner-routing question is still being authored at the current
/// runtime revision. A pending question or a later settlement closes it.
pub(crate) fn owner_question_authoring_pending(
    facts: &FileCardFacts,
    task: &str,
    revision: i64,
) -> bool {
    let requested = facts.rows("runtime_events", task).rev().find(|row| {
        text(row, "actor") == Some("runtime")
            && text(row, "type") == Some("OWNER_ROUTING_QUESTION_REQUESTED")
    });
    let Some(requested) = requested else {
        return false;
    };
    let basis = num(requested, "id");
    if payload(requested).and_then(|v| v["revision"].as_i64()) != Some(revision)
        || facts
            .rows("runtime_events", task)
            .rev()
            .take_while(|r| num(r, "id") > basis)
            .any(|r| text(r, "type") == Some("TASK_REOPENED"))
    {
        return false;
    }
    let settled = facts.rows("runtime_events", task).any(|row| {
        text(row, "type") == Some("OWNER_ROUTING_QUESTION_SETTLED")
            && num(row, "id") > basis
            && payload(row).is_some_and(|v| {
                v["basis"] == basis && matches!(text(&v, "outcome"), Some("retry" | "ask_owner"))
            })
    });
    let open_question = facts
        .rows("pending_questions", task)
        .any(|row| text(row, "status") == Some("open") && text(row, "assignment_ref").is_none());
    !settled && !open_question
}

pub(crate) fn owner_resolution_current(facts: &FileCardFacts, task: &str) -> bool {
    let reopened = facts
        .rows("runtime_events", task)
        .filter(|row| text(row, "type") == Some("TASK_REOPENED"))
        .map(|row| num(row, "id"))
        .max()
        .unwrap_or_default();
    facts.rows("runtime_events", task).any(|row| {
        num(row, "id") > reopened
            && matches!(
                text(row, "type"),
                Some("OWNER_TASK_RESOLVED" | "USER_FORCE_FINISHED")
            )
    })
}
