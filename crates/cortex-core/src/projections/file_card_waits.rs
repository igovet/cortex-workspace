use super::{
    field, file_card_checkout, file_card_owner, file_card_recovery, file_card_resources, number,
    ver, FileCardFacts,
};
use crate::CoreResult;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use workspace_protocol::read::OrchestrationWait;

fn text(row: &Value, key: &str) -> Option<String> {
    field(row, key).map(str::to_owned)
}

fn payload(row: &Value) -> Value {
    file_card_owner::payload(row)
}

fn events_of<'a>(
    facts: &'a FileCardFacts,
    task: &str,
    kind: &'a str,
) -> impl DoubleEndedIterator<Item = &'a Value> + Clone {
    facts
        .rows("runtime_events", task)
        .filter(move |row| row["type"] == kind)
}

fn open<'a>(
    facts: &'a FileCardFacts,
    task: &str,
    start: &'a str,
    end: &'a str,
) -> impl Iterator<Item = Value> + 'a {
    let task = task.to_owned();
    events_of(facts, &task, start).filter_map(move |row| {
        let wait = payload(row);
        (!file_card_resources::ended(facts, &task, row, &wait, end, "id")).then_some(wait)
    })
}

pub(super) fn project(
    facts: &FileCardFacts,
    task: &str,
    revision: i64,
) -> CoreResult<Vec<OrchestrationWait>> {
    let Some(runtime) = facts.rows("runtime_tasks", task).next() else {
        return Ok(Vec::new());
    };
    let state = field(runtime, "state").unwrap_or("");
    if revision < 1
        || runtime["revision"] != revision
        || matches!(state, "COMPLETED" | "FAILED" | "CANCELLED")
    {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |node: Option<String>,
                   assignment: Option<String>,
                   rev: i64,
                   reason: &str,
                   actor: &str,
                   resume: &str,
                   recheck_at: Option<String>| {
        if rev > 0 && seen.insert((node.clone(), assignment.clone(), reason.to_owned())) {
            out.push(OrchestrationWait {
                node,
                revision: ver(rev).expect("positive revision"),
                assignment_ref: assignment,
                reason: reason.into(),
                next_actor: actor.into(),
                resume_when: resume.into(),
                recheck_at,
            });
        }
    };
    if let Some(assignment) = file_card_owner::file_checkout_consultation(facts, task, revision) {
        add(
            None,
            Some(assignment),
            revision,
            "checkout_consultation",
            "agent",
            "The coordinator is reviewing how to handle the retained checkout.",
            None,
        );
    }
    let events = facts.rows("runtime_events", task);
    let nodes = facts
        .rows("runtime_nodes", task)
        .filter(|row| row["revision"] == revision);
    let epoch = facts
        .rows("task_owners", task)
        .next()
        .map(|row| number(row, "epoch"));
    let stopped = facts.rows("task_stopped", task).next().is_some();
    let write_floor = events
        .clone()
        .rev()
        .find(|row| {
            row["type"] == "NATIVE_WRITE_CONFLICT_WAIT_ENDED"
                || (row["type"] == "PLAN_ACCEPTED" && payload(row)["revision"] == revision)
        })
        .map_or(0, |row| number(row, "id"));
    for row in events_of(facts, task, "NATIVE_WRITE_CONFLICT_WAITING")
        .rev()
        .take_while(|row| number(row, "id") > write_floor)
    {
        let wait = payload(row);
        let sprint = wait["sprint_settlement"] == true;
        if !wait["node"].is_string()
            || !nodes
                .clone()
                .any(|node| node["node_id"] == wait["node"] && node["status"] == "pending")
        {
            continue;
        }
        let holder = field(&wait, "holder_task");
        if sprint {
            if holder.is_none_or(|holder| {
                !file_card_checkout::live_task(facts, holder)
                    && !facts
                        .rows("capacity_reservations", holder)
                        .any(|row| row["state"] != "released")
            }) || events
                .clone()
                .rev()
                .take_while(|later| number(later, "id") > number(row, "id"))
                .any(|later| {
                    matches!(
                        field(later, "type"),
                        Some(
                            "ASSIGNMENT_CREATED"
                                | "NATIVE_WRITE_CONFLICT_WAITING"
                                | "USER_STEERING"
                                | "USER_ANSWER_RECEIVED"
                        )
                    )
                })
            {
                continue;
            }
        } else if holder.is_some_and(|holder| !file_card_checkout::live_task(facts, holder)) {
            continue;
        }
        add(
            text(&wait, "node"),
            text(&wait, "assignment_ref"),
            revision,
            if sprint {
                "sprint_settlement"
            } else {
                "file_scope"
            },
            "runtime",
            if sprint {
                "sprint_peer_settled"
            } else {
                "file_holder_releases"
            },
            None,
        );
    }
    for row in events_of(facts, task, "NATIVE_WORKER_CAPACITY_WAITING").rev() {
        let wait = payload(row);
        if wait["assignment_ref"].is_string()
            && nodes.clone().any(|node| {
                node["assignment_ref"] == wait["assignment_ref"] && node["status"] == "running"
            })
            && !file_card_resources::ended(
                facts,
                task,
                row,
                &wait,
                "NATIVE_WORKER_CAPACITY_WAIT_ENDED",
                "assignment_ref",
            )
        {
            add(
                text(&wait, "node"),
                text(&wait, "assignment_ref"),
                revision,
                "engine_capacity",
                "runtime",
                "engine_slot_released",
                None,
            );
        }
    }
    if let Some(epoch) = epoch {
        for (node, assignment, reason, detail) in file_card_resources::project_resource_waits(
            facts, task, state, revision, epoch, stopped,
        ) {
            let resume = if reason.starts_with("memory_") {
                "memory_recovers"
            } else if reason == "service_upgrade_hold" {
                "service_upgrade_finished"
            } else {
                "resource_slot_released"
            };
            add(
                node,
                assignment,
                revision,
                detail.as_deref().unwrap_or(&reason),
                "runtime",
                resume,
                None,
            );
        }
    }
    for node in nodes.clone().filter(|row| row["status"] == "pending") {
        let Some(dependencies) = field(node, "dependencies_json")
            .map(serde_json::from_str::<Vec<String>>)
            .transpose()?
        else {
            continue;
        };
        for predecessor in dependencies {
            if !nodes
                .clone()
                .any(|row| row["node_id"] == predecessor && row["status"] == "completed")
            {
                add(
                    text(node, "node_id"),
                    None,
                    revision,
                    &format!("dependency:{predecessor}"),
                    "task",
                    "dependency_completed",
                    None,
                );
            }
        }
    }
    let mut waits = BTreeMap::new();
    for row in events_of(facts, task, "WORKER_WAIT_CHANGED") {
        let wait = payload(row);
        let Some(id) = text(&wait, "wait_id") else {
            continue;
        };
        waits.insert(id, (number(row, "id"), wait));
    }
    let mut waits = waits.into_values().collect::<Vec<_>>();
    waits.sort_by_key(|(id, _)| *id);
    for (_, wait) in waits.iter().filter(|(_, wait)| {
        wait["kind"] == "dependency" && wait["status"] == "parked" && wait["revision"] == revision
    }) {
        if let Some(producer) = field(wait, "producer") {
            add(
                text(wait, "node_id"),
                text(wait, "assignment_ref"),
                revision,
                &format!("dependency:{producer}"),
                "task",
                "dependency_completed",
                None,
            );
        } else {
            add(
                text(wait, "node_id"),
                text(wait, "assignment_ref"),
                revision,
                "handoff",
                "runtime",
                "coordinator_handoff",
                None,
            );
        }
    }
    if state == "EXECUTING" {
        for row in events_of(facts, task, "HANDOFF_COORDINATOR_REQUIRED").rev() {
            let wait = payload(row);
            if wait["node"].is_string()
                && wait["assignment_ref"].is_string()
                && nodes.clone().any(|node| {
                    node["node_id"] == wait["node"]
                        && node["assignment_ref"] == wait["assignment_ref"]
                        && node["status"] == "failed"
                })
                && !events
                    .clone()
                    .rev()
                    .take_while(|next| number(next, "id") > number(row, "id"))
                    .any(|next| {
                        let replacement = payload(next);
                        replacement["node"] == wait["node"]
                            && replacement["revision"] == revision
                            && (next["type"] == "ASSIGNMENT_RETRIED"
                                || (next["type"] == "HANDOFF_COORDINATOR_FALLBACK"
                                    && replacement["assignment_ref"] == wait["assignment_ref"]))
                    })
            {
                add(
                    text(&wait, "node"),
                    text(&wait, "assignment_ref"),
                    revision,
                    "handoff",
                    "runtime",
                    "coordinator_handoff",
                    None,
                );
            }
        }
    }
    if let Some(epoch) = epoch {
        for row in events_of(facts, task, "NATIVE_PROVIDER_ROUTE_WAITING").rev() {
            let wait = payload(row);
            if (wait["revision"].is_null() || wait["revision"] == revision)
                && (wait["owner_epoch"].is_null() || wait["owner_epoch"] == epoch)
                && !file_card_resources::ended(
                    facts,
                    task,
                    row,
                    &wait,
                    "NATIVE_PROVIDER_ROUTE_WAIT_ENDED",
                    "wait_id",
                )
            {
                add(
                    text(&wait, "node"),
                    text(&wait, "assignment_ref"),
                    revision,
                    field(&wait, "reason").unwrap_or("provider_capacity"),
                    "runtime",
                    "provider_recheck",
                    None,
                );
            }
        }
    }
    for wait in open(
        facts,
        task,
        "OWNER_ACTION_REQUIRED",
        "OWNER_ACTION_RESOLVED",
    ) {
        add(
            text(&wait, "node"),
            text(&wait, "assignment_ref"),
            wait["revision"].as_i64().unwrap_or(revision),
            field(&wait, "kind").unwrap_or("owner_action"),
            "owner",
            "owner_action",
            None,
        );
    }
    let questions = facts.rows("pending_questions", task);
    for row in events_of(facts, task, "OWNER_DECISION_REQUIRED") {
        let wait = payload(row);
        if events_of(facts, task, "OWNER_DECISION_CONSULTATION_UNRESOLVED")
            .any(|row| payload(row)["obstacle"] == wait["id"])
        {
            continue;
        }
        let dedup = format!("obstacle:{}", field(&wait, "id").unwrap_or(""));
        let question = questions.clone().find(|row| row["dedup_key"] == dedup);
        let active = match question {
            Some(question) => {
                question["status"] == "open"
                    && question["assignment_ref"].is_string()
                    && nodes.clone().any(|row| {
                        row["assignment_ref"] == question["assignment_ref"]
                            && row["status"] == "failed"
                    })
            }
            None if wait["assignment_ref"].is_string() => {
                wait["revision"] == revision
                    && nodes.clone().any(|row| {
                        row["assignment_ref"] == wait["assignment_ref"] && row["status"] == "failed"
                    })
            }
            None => !events
                .clone()
                .rev()
                .take_while(|later| number(later, "id") > number(row, "id"))
                .any(|later| {
                    matches!(
                        field(later, "type"),
                        Some(
                            "USER_ANSWER_RECEIVED"
                                | "USER_STEERING"
                                | "WORKER_USER_ANSWER_RECEIVED"
                                | "TASK_REOPENED"
                                | "REPLAN_REQUEST_ACCEPTED"
                        )
                    )
                }),
        };
        if active {
            add(
                text(&wait, "node"),
                text(&wait, "assignment_ref"),
                wait["revision"].as_i64().unwrap_or(revision),
                "owner_decision",
                "owner",
                "owner_decision",
                None,
            );
        }
    }
    let obsolete = obsolete_worker_questions(facts, task, runtime, epoch, stopped, &waits);
    let mut questions = questions
        .filter(|row| row["status"] == "open")
        .collect::<Vec<_>>();
    questions.sort_by(|a, b| field(a, "id").cmp(&field(b, "id")));
    for row in questions {
        if row["assignment_ref"].is_string()
            && field(row, "id").is_some_and(|id| obsolete.contains(id))
        {
            continue;
        }
        let node = row["assignment_ref"]
            .is_string()
            .then(|| {
                facts
                    .rows("runtime_nodes", task)
                    .find(|node| node["assignment_ref"] == row["assignment_ref"])
            })
            .flatten();
        add(
            node.and_then(|n| text(n, "node_id")),
            node.and_then(|n| text(n, "assignment_ref")),
            revision,
            "owner_question",
            "owner",
            "owner_answer",
            None,
        );
    }
    for wait in open(facts, task, "EXTERNAL_WAIT_STARTED", "EXTERNAL_WAIT_ENDED") {
        if wait["revision"].as_i64().is_some_and(|r| r != revision) {
            continue;
        }
        let recheck = events_of(facts, task, "EXTERNAL_WAIT_RECHECKED")
            .rev()
            .map(payload)
            .find(|row| row["id"] == wait["id"]);
        let next_recheck = recheck.as_ref().unwrap_or(&wait)["next_check_at"]
            .as_i64()
            .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
            .map(|at| at.to_rfc3339());
        add(
            text(&wait, "node"),
            None,
            wait["revision"].as_i64().unwrap_or(revision),
            "external_outage",
            "runtime",
            "external_recheck",
            next_recheck,
        );
    }
    if let Some(missing) = file_card_recovery::exposed_liveness_facts(facts, task) {
        let owner = missing["owner"] == true;
        add(
            None,
            None,
            revision,
            "no_live_attempt",
            if owner { "owner" } else { "agent" },
            if owner {
                "owner_review_or_next_recovery"
            } else {
                "coordinator_recovery"
            },
            None,
        );
    }
    if crate::lifecycle::effects::file_recovery_blocked(facts, task)? {
        add(
            None,
            None,
            revision,
            "effect_uncertain",
            "runtime",
            "effect_settlement",
            None,
        );
    }
    Ok(out)
}

fn obsolete_worker_questions(
    facts: &FileCardFacts,
    task: &str,
    runtime: &Value,
    epoch: Option<i64>,
    stopped: bool,
    waits: &[(i64, Value)],
) -> BTreeSet<String> {
    use crate::lifecycle::{
        transition::question::{self, Binding, Member, QuestionFacts, RestartDecision},
        waits::{question_ids, restart_question},
    };
    let mut obsolete = BTreeSet::new();
    for (_, wait) in waits.iter().filter(|(_, wait)| restart_question(wait)) {
        let ids = question_ids(wait);
        let questions = facts.rows("pending_questions", task);
        let members = ids
            .iter()
            .map(|id| {
                let status = questions
                    .clone()
                    .find(|row| {
                        row["id"] == *id
                            && (row["status"] == "answered"
                                || row["assignment_ref"] == wait["assignment_ref"])
                    })
                    .and_then(|row| field(row, "status"));
                match status {
                    Some("open") => Member::Open,
                    Some("answered") => Member::Answered,
                    _ => Member::Invalid,
                }
            })
            .collect::<Vec<_>>();
        let current_node = facts
            .rows("runtime_nodes", task)
            .find(|row| row["revision"] == wait["revision"] && row["node_id"] == wait["node_id"]);
        let binding = current_node
            .filter(|row| {
                row["status"] == "running" && row["assignment_ref"] == wait["assignment_ref"]
            })
            .and_then(|_| {
                facts.rows("delegation_provisioning", task).find(|row| {
                    row["idempotency_key"] == wait["assignment_ref"]
                        && row["status"] == "terminated"
                })
            })
            .map_or(Binding::Recovering, |row| {
                if row["attempt_id"] == wait["attempt_id"]
                    && row["channel_id"] == wait["channel_id"]
                    && row["engine_session_ref"] == wait["engine_session_ref"]
                {
                    Binding::Terminated
                } else {
                    Binding::Mismatch
                }
            });
        let current = !stopped
            && epoch == wait["owner_epoch"].as_i64()
            && runtime["revision"] == wait["revision"]
            && matches!(
                field(runtime, "state"),
                Some("EXECUTING" | "REVIEWING" | "RECOVERING" | "WAITING_USER")
            )
            && current_node.is_some_and(|row| {
                matches!(field(row, "status"), Some("running" | "pending"))
                    && row["result_json"].is_null()
            });
        let opened = events_of(facts, task, "WORKER_WAIT_CHANGED")
            .find(|row| payload(row)["wait_id"] == wait["wait_id"])
            .map_or(i64::MAX, |row| number(row, "id"));
        let replacement_reported = events_of(facts, task, "ASSIGNMENT_CREATED")
            .filter(|row| number(row, "id") > opened && row["actor"] == "runtime")
            .any(|row| {
                let assignment = payload(row);
                assignment["revision"] == wait["revision"]
                    && assignment["node"] == wait["node_id"]
                    && facts
                        .rows("runtime_events", task)
                        .rev()
                        .take_while(|result| number(result, "id") > number(row, "id"))
                        .any(|result| {
                            result["actor"] == "runtime"
                                && matches!(
                                    field(result, "type"),
                                    Some("WORKER_FAILED" | "WORKER_COMPLETED")
                                )
                                && {
                                    let report = payload(result);
                                    report["result"].is_object()
                                        && report["assignment_ref"] == assignment["assignment_ref"]
                                }
                        })
            });
        if matches!(
            question::decide(QuestionFacts::Lost {
                current,
                replacement_reported,
                binding,
                members: &members
            }),
            RestartDecision::Replaced | RestartDecision::Superseded
        ) {
            obsolete.extend(ids);
        }
    }
    obsolete
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts(state: &str) -> FileCardFacts {
        let mut facts = FileCardFacts::default();
        for (table, rows) in [
            (
                "runtime_tasks",
                vec![json!({"task_id":"task","state":state,"revision":1})],
            ),
            (
                "runtime_nodes",
                vec![
                    json!({"task_id":"task","node_id":"a","revision":1,"status":"pending","dependencies_json":"[\"b\"]"}),
                    json!({"task_id":"task","node_id":"b","revision":1,"status":"running","assignment_ref":"assigned"}),
                ],
            ),
            (
                "runtime_events",
                vec![
                    json!({"id":1,"type":"NATIVE_WORKER_CAPACITY_WAITING","payload_json":"{\"node\":\"b\",\"assignment_ref\":\"assigned\"}"}),
                    json!({"id":2,"type":"NATIVE_WORKER_CAPACITY_WAITING","payload_json":"{\"node\":\"b\",\"assignment_ref\":\"assigned\"}"}),
                ],
            ),
        ] {
            let rows = rows
                .into_iter()
                .enumerate()
                .map(|(index, row)| ((index + 1) as i64, row))
                .collect();
            facts.set_rows(table.into(), [("task".into(), rows)].into());
        }
        facts
    }

    #[test]
    fn terminal_tasks_have_no_waits() -> CoreResult<()> {
        assert!(project(&facts("COMPLETED"), "task", 1)?.is_empty());
        Ok(())
    }

    #[test]
    fn dependency_and_capacity_waits_are_deduplicated() -> CoreResult<()> {
        let waits = project(&facts("EXECUTING"), "task", 1)?;
        assert_eq!(waits.len(), 2);
        assert_eq!(waits[0].reason, "engine_capacity");
        assert_eq!(waits[0].assignment_ref.as_deref(), Some("assigned"));
        assert_eq!(waits[1].reason, "dependency:b");
        assert_eq!(waits[1].node.as_deref(), Some("a"));
        Ok(())
    }
}
