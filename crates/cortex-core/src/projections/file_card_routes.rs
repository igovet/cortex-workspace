//! Route and automatic-continuation facts reconstructed from committed rows.
use super::{field, number, FileCardFacts};
use serde_json::{json, Value};
use workspace_protocol::read::RouteLabel;

fn payload(row: &Value) -> Value {
    match row.get("payload_json") {
        Some(Value::String(raw)) => serde_json::from_str(raw).unwrap_or(Value::Null),
        Some(value) => value.clone(),
        None => row.clone(),
    }
}

fn latest(facts: &FileCardFacts, task: &str, kind: &str) -> Option<Value> {
    facts
        .rows("runtime_events", task)
        .rev()
        .find(|row| row.get("type").and_then(Value::as_str) == Some(kind))
        .map(payload)
}

fn effort(raw: &str) -> String {
    match raw {
        "engine_default" => String::new(),
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra high".into(),
        "minimal" => "Minimal".into(),
        "max" => "Max".into(),
        "none" => "None".into(),
        other => other.replace('_', " "),
    }
}

pub(super) fn route(facts: &FileCardFacts, task: &str) -> Option<RouteLabel> {
    let events = facts.rows("runtime_events", task).rev();
    let settings = events
        .clone()
        .find(|row| {
            row["type"] == "NATIVE_TASK_SETTINGS"
                && field(&payload(row)["settings"], "model").is_some_and(|model| !model.is_empty())
        })
        .map_or(0, |row| number(row, "id"));
    if let Some(model) = events
        .clone()
        .take_while(|row| number(row, "id") > settings)
        .find(|row| row["type"] == "NATIVE_ROUTE_FALLBACK")
        .map(payload)
        .and_then(|value| {
            let model = field(&value["to"], "model")?.to_owned();
            (!model.is_empty()).then(|| RouteLabel {
                model,
                effort: effort(field(&value["to"]["parameters"], "thought_level").unwrap_or("")),
            })
        })
    {
        return Some(model);
    }
    let configs = facts.rows("configuration_revisions", task);
    let extras = facts.rows("configuration_route_extras", task);
    let (active, extra) = configs
        .clone()
        .filter(|row| row["state"] == "active" && !row["confirmation_evidence_ref"].is_null())
        .filter_map(|row| {
            let extra = extras
                .clone()
                .find(|extra| extra["revision_id"] == row["id"])?;
            Some((row, extra))
        })
        .max_by_key(|(row, _)| number(row, "revision"))?;
    if field(active, "confirmation_evidence_ref").is_none_or(str::is_empty)
        || configs.clone().any(|row| {
            number(row, "revision") > number(active, "revision")
                && matches!(
                    field(row, "state"),
                    Some("pending_next_use" | "indeterminate")
                )
        })
    {
        return None;
    }
    let model =
        field(extra, "route_model").filter(|model| !model.is_empty() && *model != "unknown")?;
    let audit = facts.rows("attempt_route_audit", task);
    fn newest(row: &Value) -> (&str, i64) {
        (
            field(row, "recorded_at").unwrap_or(""),
            number(row, "rowid"),
        )
    }
    let attempt = facts
        .rows("task_orchestration", task)
        .next()
        .and_then(|row| field(row, "coordinator_attempt_ref"))
        .filter(|attempt| !attempt.is_empty());
    let audit = if let Some(attempt) = attempt {
        let row = audit
            .filter(|row| field(row, "attempt_id") == Some(attempt))
            .max_by(|a, b| newest(a).cmp(&newest(b)))?;
        if field(row, "model") != Some(model)
            || row["engine"] != active["route_engine"]
            || row["connection_id"] != active["route_connection_id"]
            || row["config_revision_id"] != active["id"]
        {
            return None;
        }
        Some(row)
    } else {
        audit
            .filter(|row| {
                row["role"] == "coordinator"
                    && row["config_revision_id"] == active["id"]
                    && field(row, "model") == Some(model)
            })
            .max_by(|a, b| newest(a).cmp(&newest(b)))
    };
    let detail = audit
        .and_then(|row| field(row, "decision_detail_json"))
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_default();
    let parameters = field(active, "parameters")
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_default();
    let raw = ["effort", "reasoning_effort", "thought_level"]
        .into_iter()
        .find_map(|key| field(&parameters, key).filter(|effort| !effort.is_empty()))
        .unwrap_or("");
    Some(RouteLabel {
        model: field(&detail, "model_name")
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{model} (alias)")),
        effort: effort(raw),
    })
}

pub(super) fn coordinator_resolution(facts: &FileCardFacts, task: &str) -> Option<Value> {
    let settings = latest(facts, task, "NATIVE_TASK_SETTINGS")?;
    let mode = &settings["settings"]["coordinator"];
    if mode["mode"] != "auto" {
        return None;
    }
    let events = facts.rows("runtime_events", task).rev();
    let pin = events
        .clone()
        .find(|row| row["type"] == "NATIVE_COORDINATOR_ROUTE");
    let pin_id = pin.map_or(0, |row| number(row, "id"));
    let switched = events
        .clone()
        .find(|row| {
            row["type"] == "NATIVE_TASK_SETTINGS"
                && payload(row)["settings"]["coordinator"]["mode"] != "auto"
        })
        .map_or(0, |row| number(row, "id"));
    let mut history = events
        .take_while(|row| number(row, "id") > switched)
        .filter(|row| row["type"] == "NATIVE_COORDINATOR_ESCALATED")
        .map(|row| (number(row, "id"), payload(row)))
        .filter(|(_, body)| body["auto"] == true || body["auto"] == 1)
        .take(6)
        .collect::<Vec<_>>();
    history.reverse();
    let mut resolution = pin.map(payload).unwrap_or_default()["resolution"].clone();
    if let Some((id, event)) = history.last() {
        if *id > pin_id && event["pin"]["resolution"].is_object() {
            resolution = event["pin"]["resolution"].clone();
        }
    }
    let mut result = json!({"mode":"auto","strategy":mode["strategy"],"adaptiveEscalation":mode["adaptiveEscalation"]});
    if resolution.is_object() && resolution.to_string().len() <= 4096 {
        result["resolution"] = resolution;
    }
    if !history.is_empty() {
        let label = |side: &Value| json!({"model":side["model"],"effort":side["effort"]});
        result["escalations"] = Value::Array(history.into_iter().map(|(_, event)| json!({
            "kind":event["kind"],"trigger":event["trigger"],"requestedBy":event["requested_by"],
            "reason":field(&event,"reason").map(|reason| reason.chars().take(240).collect::<String>()),
            "from":label(&event["from"]),"to":label(&event["to"]),
        })).collect());
    }
    Some(result)
}

pub(super) fn automatic_continuation(facts: &FileCardFacts, task: &str) -> Option<Value> {
    use crate::lifecycle::automatic::{owner_reason, POLICY, TECHNICAL_CONSULTATION};
    let events = facts.rows("runtime_events", task).rev();
    let policy = events.clone().any(|row| {
        row["type"] == "AUTOMATIC_POLICY_BOUND"
            && row["actor"] == "runtime"
            && payload(row)["policy"] == POLICY
    });
    let continuation = events
        .clone()
        .find(|row| row["type"] == "AUTOMATIC_CONTINUATION")
        .map(|row| (number(row, "id"), payload(row)));
    let count = events
        .clone()
        .filter(|row| row["type"] == "AUTOMATIC_CONTINUATION")
        .map(payload)
        .filter(|value| {
            field(value, "class").unwrap_or("technical") == "technical"
                && value["strategy"] != TECHNICAL_CONSULTATION
        })
        .count();
    let task_row = facts.rows("runtime_tasks", task).next();
    let state = task_row.and_then(|row| field(row, "state")).unwrap_or("");
    let blocker = task_row.and_then(|row| field(row, "blocker")).unwrap_or("");
    let paused = state == "RECOVERING" && blocker == "automatic_continuation_paused";
    let loop_answered = state == "RECOVERING"
        && blocker.is_empty()
        && continuation.as_ref().is_some_and(|(id, evidence)| {
            let Some(question) = field(evidence, "owner_question") else {
                return false;
            };
            !events
                .clone()
                .any(|row| row["type"] == "AUTOMATIC_RESUMED" && payload(row)["stop_event"] == *id)
                && events
                    .clone()
                    .find(|row| row["type"] == "TASK_STATE_CHANGED")
                    .is_some_and(|row| {
                        let body = payload(row);
                        number(row, "id") > *id
                            && body["previous"] == "WAITING_USER"
                            && body["state"] == "RECOVERING"
                    })
                && !facts
                    .rows("pending_questions", task)
                    .any(|row| row["id"] == question && row["status"] == "open")
        });
    let held = paused
        || loop_answered
        || state == "RECOVERING" && blocker == "automatic_continuation_pending";
    if !policy && count == 0 && !held {
        return None;
    }
    let pause = paused.then(|| events.clone().find(|row| row["type"] == "AUTOMATIC_PAUSED")).flatten().map(|row| {
        let body = payload(row);
        json!({"eventId": number(row,"id").to_string(), "kind":body["pause_kind"], "reason":owner_reason(&body)})
    });
    let reason = continuation.as_ref().map_or(Value::Null, |(id, evidence)| {
        if paused || !held {
            return evidence["reason"].clone();
        }
        if matches!(
            field(evidence, "reason"),
            Some("session_already_provisioned" | "native_shutdown_unconfirmed")
        ) && latest(facts, task, "NATIVE_EXIT_RECHECK_TIMEOUT")
            .is_some_and(|row| row["continuation_event"] == *id)
            && (facts
                .rows("delegation_provisioning", task)
                .any(|row| row["status"] != "terminated")
                || facts
                    .rows("capacity_reservations", task)
                    .any(|row| row["state"] != "released"))
        {
            return "native_exit_recheck_timeout".into();
        }
        if evidence["strategy"] == TECHNICAL_CONSULTATION {
            let unavailable = latest(facts, task, "AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED")
                .is_some_and(|row| row["continuation_event"] == *id && row["reason"].is_string());
            return (if unavailable {
                "technical_consultation_unavailable"
            } else {
                "technical_consultation_pending"
            })
            .into();
        }
        evidence["reason"].clone()
    });
    let strategy = continuation
        .as_ref()
        .map(|(_, evidence)| &evidence["strategy"]);
    let mut result = json!({"policy":POLICY, "continuationCount":count,
        "lastContinuationReason":reason, "pause":pause, "strategy":strategy});
    let floor = events
        .clone()
        .find(|row| {
            matches!(
                field(row, "type"),
                Some("AUTOMATIC_CAP_RENEWED" | "TASK_REOPENED")
            )
        })
        .map_or(0, |row| number(row, "id"));
    let mut spent = std::collections::BTreeMap::<String, (i64, i64)>::new();
    for row in events
        .clone()
        .take_while(|row| number(row, "id") > floor)
        .filter(|row| row["type"] == "AUTOMATIC_CONTINUATION")
    {
        if let Some(reason) = field(&payload(row), "reason") {
            let entry = spent.entry(reason.to_owned()).or_default();
            entry.0 += 1;
            entry.1 = number(row, "id");
        }
    }
    let mut spent = spent.into_iter().collect::<Vec<_>>();
    spent.sort_by_key(|(_, (count, first))| (std::cmp::Reverse(*count), *first));
    if !spent.is_empty() {
        result["spentOn"] = Value::Array(
            spent
                .into_iter()
                .take(8)
                .map(|(reason, (count, _))| json!({"reason":reason,"count":count}))
                .collect(),
        );
    }
    let review_stop = (matches!(state, "WAITING_USER" | "BLOCKED" | "FAILED")
        && blocker == "review_incomplete")
        || (matches!(
            field(&result["pause"], "kind"),
            Some("continuation_cap" | "owner_blocker")
        ) && result["pause"]["reason"] == "review_incomplete");
    if review_stop {
        let current_dead_end = events
            .clone()
            .find(|row| {
                matches!(
                    field(row, "type"),
                    Some(
                        "REVIEW_DEAD_END_ROUTED"
                            | "AUTOMATIC_CAP_RENEWED"
                            | "USER_STEERING"
                            | "USER_ANSWER_RECEIVED"
                            | "TASK_REOPENED"
                            | "AUTOMATIC_RESUMED"
                            | "OWNER_TASK_RESUMED"
                            | "PLAN_ACCEPTED"
                            | "ASSIGNMENT_CREATED"
                            | "REVIEW_STARTED"
                            | "VERIFICATION_STARTED"
                            | "NATIVE_TASK_CONTINUED"
                            | "NATIVE_COORDINATOR_CONTINUED"
                            | "NATIVE_RECOVERY_RESUMED"
                    )
                ) || (row["type"] == "TASK_STATE_CHANGED"
                    && matches!(
                        field(&payload(row), "state"),
                        Some(
                            "PLANNING"
                                | "PLAN_READY"
                                | "EXECUTING"
                                | "REVIEWING"
                                | "VERIFYING"
                                | "RECONCILING"
                                | "ANSWER_READY"
                        )
                    ))
            })
            .is_some_and(|row| row["type"] == "REVIEW_DEAD_END_ROUTED");
        if current_dead_end {
            let floor = events
                .clone()
                .find(|row| {
                    matches!(
                        field(row, "type"),
                        Some("AUTOMATIC_CAP_RENEWED" | "USER_STEERING" | "TASK_REOPENED")
                    )
                })
                .map_or(0, |row| number(row, "id"));
            let ends = events
                .clone()
                .take_while(|row| number(row, "id") > floor)
                .filter(|row| row["type"] == "REVIEW_DEAD_END_ROUTED")
                .map(payload)
                .filter(|body| !body.is_null())
                .take(64)
                .collect::<Vec<_>>();
            if let Some((item, count)) =
                crate::lifecycle::automatic::repeated_review_dead_end_payloads(&ends)
            {
                result["reviewDeadEnd"] = json!({"item":item,"count":count});
            }
        }
    }
    Some(result)
}
