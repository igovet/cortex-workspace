//! SQL-free resource wait projection helpers.
use super::file_card_owner::payload;
use super::FileCardFacts;
use super::{field, number};
use crate::CoreResult;
use serde_json::Value;

type ResourceWait = (Option<String>, Option<String>, String, Option<String>);

/// Resource waits for a card at one committed file head.
pub(crate) fn project_resource_waits(
    facts: &FileCardFacts,
    task: &str,
    state: &str,
    revision: i64,
    owner_epoch: i64,
    stopped: bool,
) -> Vec<ResourceWait> {
    if stopped
        || !matches!(
            state,
            "PLANNING" | "EXECUTING" | "REVIEWING" | "VERIFYING" | "RECONCILING"
        )
    {
        return Vec::new();
    }
    let now = chrono::Utc::now();
    let events = facts.rows("runtime_events", task);
    let mut waits: Vec<_> = events
        .clone()
        .rev()
        .filter(|row| row["type"] == "NATIVE_RESOURCE_WAITING")
        .filter_map(|row| {
            let at = event_time(row)?;
            let wait = payload(row);
            let reason = field(&wait, "reason")?;
            if wait["revision"] != revision
                || wait["owner_epoch"] != owner_epoch
                || now.timestamp_millis().saturating_sub(at.timestamp_millis()) < 2_000
                || ended(
                    facts,
                    task,
                    row,
                    &wait,
                    "NATIVE_RESOURCE_WAIT_ENDED",
                    "wait_id",
                )
                || !matches!(
                    reason,
                    "memory_critical"
                        | "memory_headroom"
                        | "heavy_command_slot"
                        | "engine_start_slot"
                        | "cpu_busy"
                        | "memory_reserve"
                        | "memory_psi"
                        | "memory_hard_limit"
                        | "memory_recovering"
                        | "command_launch_cycle"
                        | "service_upgrade_hold"
                )
            {
                return None;
            }
            let node = field(&wait, "assignment_ref").and_then(|assignment| {
                facts.rows("runtime_nodes", task).find(|node| {
                    field(node, "assignment_ref") == Some(assignment)
                        && node["revision"] == revision
                        && node["status"] == "running"
                })
            });
            if wait["assignment_ref"].is_string() && node.is_none() {
                return None;
            }
            let detail = matches!(
                reason,
                "memory_reserve"
                    | "memory_psi"
                    | "memory_hard_limit"
                    | "memory_recovering"
                    | "command_launch_cycle"
            )
            .then(|| {
                field(&wait, "detail")
                    .filter(|detail| detail.chars().count() <= 256)
                    .map(str::to_owned)
            })
            .flatten();
            Some((
                node.and_then(|n| field(n, "node_id")).map(str::to_owned),
                node.and_then(|n| field(n, "assignment_ref"))
                    .map(str::to_owned),
                reason.to_owned(),
                detail,
            ))
        })
        .collect();
    waits.sort_by_key(|(_, _, reason, _)| !reason.starts_with("memory_"));
    waits.truncate(32);
    waits
}

fn event_time(row: &Value) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(field(row, "created_at")?).ok()
}

pub(super) fn ended(
    facts: &FileCardFacts,
    task: &str,
    row: &Value,
    body: &Value,
    kind: &str,
    key: &str,
) -> bool {
    !body[key].is_null()
        && facts
            .rows("runtime_events", task)
            .rev()
            .take_while(|later| number(later, "id") > number(row, "id"))
            .any(|later| later["type"] == kind && payload(later)[key] == body[key])
}

pub(super) fn russian(facts: &FileCardFacts, task: &str) -> bool {
    let events = facts.rows("runtime_events", task);
    let settings = events
        .clone()
        .rev()
        .find(|row| row["type"] == "NATIVE_TASK_SETTINGS")
        .map(payload);
    if let Some(language @ ("en" | "ru")) = settings
        .as_ref()
        .and_then(|row| field(&row["settings"], "language"))
    {
        return language == "ru";
    }
    let Some(admission) = events
        .clone()
        .find(|row| row["type"] == "NATIVE_START_ADMITTED")
        .map(payload)
    else {
        return facts
            .rows("task_language", task)
            .any(|row| row["language"] == "ru");
    };
    if let Some(language @ ("en" | "ru")) = field(&admission["options"], "sprintChatLanguage") {
        return language == "ru";
    }
    let goal = field(&admission, "goal").unwrap_or("");
    use crate::lifecycle::{domain, sprint_planning};
    if goal.starts_with(sprint_planning::PROMPT_PREFIX)
        && events.clone().any(|row| {
            row["type"] == "SPRINT_PLANNING_BOUND"
                && row["actor"] == "runtime"
                && payload(row)["policy"] == sprint_planning::POLICY
        })
    {
        if let Some(language) = sprint_planning::prompt_language(goal) {
            return language == "ru";
        }
    }
    domain::infer_language(goal) == "ru"
}

fn active_node<'a>(
    facts: &'a FileCardFacts,
    task: &str,
    state: &str,
    revision: i64,
    assignment: &Value,
    outcome: bool,
) -> Option<&'a Value> {
    facts.rows("runtime_nodes", task).find(|node| {
        !assignment.is_null()
            && node["assignment_ref"] == *assignment
            && node["revision"] == revision
            && node["status"] == "running"
            && node["result_json"].is_null()
            && (matches!(
                (state, field(node, "stage")),
                ("EXECUTING", Some("execution")) | ("REVIEWING", Some("review"))
            ) || (outcome && state == "EXECUTING" && node["stage"] == "outcome_review"))
    })
}

pub(super) fn provider_route_wait(
    facts: &FileCardFacts,
    task: &str,
) -> CoreResult<Option<&'static str>> {
    let Some(live) = facts.rows("runtime_tasks", task).next() else {
        return Ok(None);
    };
    let Some(owner) = facts.rows("task_owners", task).next() else {
        return Ok(None);
    };
    if facts.rows("task_stopped", task).next().is_some() {
        return Ok(None);
    }
    let state = field(live, "state").unwrap_or("");
    let reason = facts
        .rows("runtime_events", task)
        .rev()
        .filter(|row| row["type"] == "NATIVE_PROVIDER_ROUTE_WAITING")
        .map(|row| (row, payload(row)))
        .find(|(row, body)| {
            body["owner_epoch"] == owner["epoch"]
                && ((body["assignment_ref"].is_null()
                    && matches!(state, "PLANNING" | "RECONCILING"))
                    || active_node(
                        facts,
                        task,
                        state,
                        number(live, "revision"),
                        &body["assignment_ref"],
                        false,
                    )
                    .is_some())
                && !ended(
                    facts,
                    task,
                    row,
                    body,
                    "NATIVE_PROVIDER_ROUTE_WAIT_ENDED",
                    "wait_id",
                )
        });
    Ok(
        match (
            reason.as_ref().and_then(|(_, body)| field(body, "reason")),
            russian(facts, task),
        ) {
            (Some("provider_rate_limited"), false) => {
                Some("Waiting for the provider's rate limit to reset")
            }
            (Some("provider_rate_limited"), true) => {
                Some("Ожидаем сброса ограничения частоты запросов у провайдера")
            }
            (Some("provider_quota_limited"), false) => {
                Some("Waiting for the provider's usage quota to reset")
            }
            (Some("provider_quota_limited"), true) => {
                Some("Ожидаем сброса квоты использования у провайдера")
            }
            _ => None,
        },
    )
}

pub(super) fn worker_capacity_wait(facts: &FileCardFacts, task: &str) -> bool {
    let Some(live) = facts.rows("runtime_tasks", task).next() else {
        return false;
    };
    if facts.rows("task_stopped", task).next().is_some() {
        return false;
    }
    let state = field(live, "state").unwrap_or("");
    facts
        .rows("runtime_events", task)
        .rev()
        .filter(|row| row["type"] == "NATIVE_WORKER_CAPACITY_WAITING")
        .map(|row| (row, payload(row)))
        .any(|(row, body)| {
            active_node(
                facts,
                task,
                state,
                number(live, "revision"),
                &body["assignment_ref"],
                false,
            )
            .is_some()
                && !ended(
                    facts,
                    task,
                    row,
                    &body,
                    "NATIVE_WORKER_CAPACITY_WAIT_ENDED",
                    "assignment_ref",
                )
        })
}

pub(super) fn engine_capacity_notice(facts: &FileCardFacts, task: &str) -> &'static str {
    if russian(facts, task) {
        "Ожидаем свободного места для подключения к движку"
    } else {
        "Waiting for an engine connection slot"
    }
}

pub(super) fn checkout_work_continues(
    facts: &FileCardFacts,
    task: &str,
    state: &str,
    revision: i64,
    epoch: i64,
    blocked: &[&str],
    require_delivery: bool,
) -> bool {
    if facts.rows("task_stopped", task).next().is_some() {
        return false;
    }
    let now = crate::now();
    let events = facts.rows("runtime_events", task);
    let provisioning = facts.rows("delegation_provisioning", task);
    let channels = facts.rows("trusted_channels", task);
    facts
        .rows("runtime_nodes", task)
        .filter_map(|node| field(node, "assignment_ref"))
        .any(|assignment| {
            if blocked.contains(&assignment) {
                return false;
            }
            let Some(node) =
                active_node(facts, task, state, revision, &Value::from(assignment), true)
            else {
                return false;
            };
            provisioning
                .clone()
                .filter(|provision| {
                    field(provision, "idempotency_key") == Some(assignment)
                        && provision["step"] == "ready"
                        && provision["status"] == "ready"
                        && provision["role_id"] == node["role"]
                        && provision["owner_epoch"] == epoch
                        && field(provision, "engine_session_ref")
                            .is_some_and(|session| !session.is_empty())
                })
                .any(|provision| {
                    let Some(channel) = channels.clone().find(|channel| {
                        channel["channel_id"] == provision["channel_id"]
                            && channel["attempt_id"] == provision["attempt_id"]
                            && field(channel, "assignment_id") == Some(assignment)
                            && channel["owner_epoch"] == epoch
                            && channel["role"] == "worker"
                            && channel["revoked_at"].is_null()
                            && field(channel, "expires_at")
                                .is_none_or(|expires| expires > now.as_str())
                    }) else {
                        return false;
                    };
                    let delivery = events.clone().rev().find(|row| {
                        row["type"] == "NATIVE_ATTEMPT_DELIVERY"
                            && payload(row)["attempt"] == provision["attempt_id"]
                    });
                    if require_delivery
                        && delivery.is_none_or(|delivery| {
                            events
                                .clone()
                                .rev()
                                .take_while(|row| number(row, "id") > number(delivery, "id"))
                                .any(|row| {
                                    row["type"] == "NATIVE_TURN_SETTLED"
                                        && payload(row)["channel_id"] == channel["channel_id"]
                                })
                        })
                    {
                        return false;
                    }
                    let mut waits = std::collections::BTreeSet::new();
                    !events
                        .clone()
                        .rev()
                        .filter(|row| row["type"] == "WORKER_WAIT_CHANGED")
                        .map(|row| (row, payload(row)))
                        .any(|(row, wait)| {
                            let Some(id) = field(&wait, "wait_id") else {
                                return false;
                            };
                            waits.insert(id.to_owned())
                                && field(&wait, "assignment_ref") == Some(assignment)
                                && wait["channel_id"] == channel["channel_id"]
                                && matches!(
                                    field(&wait, "status"),
                                    Some("open" | "ready" | "resuming" | "checkpoint" | "parked")
                                )
                                && !(wait["status"] == "resuming"
                                    && delivery.is_some_and(|delivery| {
                                        number(delivery, "id") > number(row, "id")
                                    }))
                        })
                })
        })
}
