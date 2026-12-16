use super::file_card_owner::payload;
use super::file_card_resources::russian;
use super::{field, number, render_file_wait, FileCardFacts};
use crate::CoreResult;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
use workspace_protocol::read::FilesWait;

type CheckoutWait = (String, Option<FilesWait>, &'static str);

fn open_write_notice<'a>(facts: &'a FileCardFacts, task: &str) -> Option<&'a Value> {
    facts
        .rows("runtime_events", task)
        .rev()
        .take_while(|row| {
            !matches!(
                field(row, "type"),
                Some(
                    "PLAN_ACCEPTED"
                        | "USER_STEERING"
                        | "USER_ANSWER_RECEIVED"
                        | "ASSIGNMENT_CREATED"
                        | "NATIVE_WRITE_CONFLICT_WAIT_ENDED"
                )
            )
        })
        .find(|row| row["type"] == "NATIVE_WRITE_CONFLICT_WAITING")
}

pub(super) fn live_task(facts: &FileCardFacts, task: &str) -> bool {
    facts.rows("runtime_tasks", task).next().is_some_and(|row| {
        !matches!(
            field(row, "state"),
            Some("COMPLETED" | "FAILED" | "CANCELLED")
        )
    }) && facts.rows("pending_deletions", task).next().is_none()
}

fn label(facts: &FileCardFacts, holder: &str) -> String {
    let source = facts
        .workspace_task(holder)
        .and_then(|task| facts.rows("workspace_tasks", task).next())
        .and_then(|row| field(row, "description"))
        .or_else(|| {
            facts
                .rows("runtime_tasks", holder)
                .next()
                .and_then(|row| field(row, "goal"))
        })
        .unwrap_or("");
    let first = source
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if first.chars().count() > 60 {
        format!("{}…", first.chars().take(60).collect::<String>())
    } else {
        first.to_owned()
    }
}

fn held_assignment(facts: &FileCardFacts, holder: &str, notice: &Value) -> bool {
    let assigned = field(notice, "holder_assignment");
    let node_id = field(notice, "holder_node");
    if assigned.is_none() && node_id.is_none() {
        return live_task(facts, holder);
    }
    let Some(runtime) = facts
        .rows("runtime_tasks", holder)
        .next()
        .filter(|_| live_task(facts, holder))
    else {
        return false;
    };
    let current = facts.rows("runtime_nodes", holder).find(|node| {
        node_id.is_none_or(|id| field(node, "node_id") == Some(id))
            && assigned.is_none_or(|id| field(node, "assignment_ref") == Some(id))
            && (node["assignment_ref"].is_string() || node["revision"] == runtime["revision"])
    });
    let Some(current) = current else { return false };
    let Some(assignment) = field(current, "assignment_ref") else {
        return current["status"] == "running"
            && matches!(field(runtime, "state"), Some("EXECUTING" | "REVIEWING"));
    };
    if facts.rows("runtime_events", holder).any(|event| {
        event["type"] == "WORKER_RELEASED"
            && field(&payload(event), "assignment_ref") == Some(assignment)
    }) {
        return false;
    }
    let processes = facts
        .rows("delegation_provisioning", holder)
        .filter(|row| field(row, "idempotency_key") == Some(assignment));
    let reservations = facts.rows("capacity_reservations", holder);
    if reservations.clone().any(|row| {
        row["kind"] == "worker"
            && row["state"] == "released"
            && processes
                .clone()
                .any(|process| process["attempt_id"] == row["attempt_id"])
            && !reservations.clone().any(|other| {
                other["attempt_id"] == row["attempt_id"]
                    && matches!(field(other, "state"), Some("reserved" | "ambiguous"))
            })
    }) {
        return false;
    }
    if processes.clone().any(|process| {
        process["status"] != "terminated"
            || reservations.clone().any(|row| {
                row["attempt_id"] == process["attempt_id"]
                    && matches!(field(row, "state"), Some("reserved" | "ambiguous"))
            })
    }) {
        return true;
    }
    processes.count() == 0
        && current["status"] == "running"
        && matches!(field(runtime, "state"), Some("EXECUTING" | "REVIEWING"))
}

fn node_scope(
    facts: &FileCardFacts,
    task: &str,
    node: &Value,
    fallback: &str,
) -> CoreResult<Vec<String>> {
    use crate::scheduler::policy;
    let root = task_root(facts, task, fallback);
    let assignment = field(node, "assignment_ref");
    let grants = facts
        .rows("runtime_events", task)
        .filter(|row| {
            row["type"] == "ACCESS_GRANTED"
                && assignment.is_some()
                && field(&payload(row), "assignment_ref") == assignment
        })
        .filter_map(|row| field(row, "payload_json").map(str::to_owned))
        .collect::<Vec<_>>();
    let paths = policy::effective_scope(field(node, "scope_json").unwrap_or("[]"), &grants, &[])?;
    Ok(policy::absolute(root, &paths))
}

fn task_root<'a>(facts: &'a FileCardFacts, task: &str, fallback: &'a str) -> &'a str {
    facts
        .rows("task_workspaces", task)
        .next()
        .and_then(|row| field(row, "workspace_root"))
        .or_else(|| {
            facts
                .rows("tasks", task)
                .next()
                .and_then(|row| field(row, "project_root"))
        })
        .unwrap_or(fallback)
}

fn current_overlap(
    facts: &FileCardFacts,
    task: &str,
    runtime: &Value,
    holder: &str,
    wait: &Value,
    root: &str,
) -> CoreResult<Option<Vec<String>>> {
    use crate::scheduler::policy;
    let nodes = facts
        .rows("runtime_nodes", task)
        .filter(|node| node["revision"] == runtime["revision"]);
    // The historical notice identifies a writer. The current plan and scopes
    // determine whether the recorded execution step still overlaps that writer.
    let Some(node) = nodes
        .clone()
        .find(|node| node["node_id"] == wait["node"] && node["status"] == "pending")
    else {
        return Ok(None);
    };
    let dependencies =
        serde_json::from_str::<Vec<String>>(field(node, "dependencies_json").unwrap_or("[]"))?;
    if dependencies.iter().any(|dependency| {
        !nodes.clone().any(|producer| {
            producer["node_id"] == dependency.as_str() && producer["status"] == "completed"
        })
    }) {
        return Ok(None);
    }
    let Some(holder_node) = facts.rows("runtime_nodes", holder).find(|node| {
        node["node_id"] == wait["holder_node"]
            && field(wait, "holder_assignment")
                .is_none_or(|assignment| field(node, "assignment_ref") == Some(assignment))
    }) else {
        return Ok(None);
    };
    let requested = node_scope(facts, task, node, root)?;
    let paths = node_scope(facts, holder, holder_node, root)?
        .into_iter()
        .filter(|held| requested.iter().any(|path| policy::overlaps(path, held)))
        .collect::<Vec<_>>();
    Ok((!paths.is_empty()).then_some(paths))
}

fn current_sprint_holder(
    facts: &FileCardFacts,
    task: &str,
    holder: &str,
    root: &str,
    review: bool,
) -> bool {
    let admission = |task: &str| {
        facts
            .rows("runtime_events", task)
            .rev()
            .find(|row| row["type"] == "SPRINT_PARALLEL_ADMITTED" && row["actor"] == "runtime")
    };
    let (Some(own), Some(peer)) = (admission(task), admission(holder)) else {
        return false;
    };
    let batch = payload(own);
    let peer_batch = payload(peer);
    let draft = facts.workspace_task(holder);
    if !batch["batch_id"].is_string()
        || batch["batch_id"] != peer_batch["batch_id"]
        || task_root(facts, task, root) != task_root(facts, holder, root)
        || draft.is_none_or(|draft| {
            !batch["members"]
                .as_array()
                .is_some_and(|members| members.iter().any(|member| member == draft))
        })
        || (batch["cohort"].is_null() && (review || number(peer, "id") >= number(own, "id")))
    {
        return false;
    }
    if facts.rows("runtime_events", holder).any(|row| {
        row["type"] == "SPRINT_PARALLEL_WRITER_RELEASED"
            && row["actor"] == "runtime"
            && number(row, "id") > number(peer, "id")
            && payload(row)["batch_id"] == batch["batch_id"]
            && field(&payload(row), "draft_id") == draft
    }) {
        return false;
    }
    live_task(facts, holder)
        || facts
            .rows("capacity_reservations", holder)
            .any(|row| row["state"] != "released")
}

fn review_paths(
    facts: &FileCardFacts,
    task: &str,
    runtime: &Value,
    root: &str,
) -> CoreResult<Vec<String>> {
    use crate::{lifecycle::sprint_planning, scheduler::policy};
    let current = facts
        .rows("runtime_nodes", task)
        .filter(|node| node["revision"] == runtime["revision"]);
    let events = facts.rows("runtime_events", task);
    let sprint_plan = events.clone().any(|row| {
        row["type"] == "SPRINT_PLANNING_BOUND"
            && row["actor"] == "runtime"
            && payload(row)["policy"] == sprint_planning::POLICY
    });
    match field(runtime, "state") {
        Some("EXECUTING") => {
            let execution = current.filter(|node| node["stage"] == "execution");
            if execution.clone().next().is_none()
                || execution.clone().any(|node| node["status"] != "completed")
            {
                return Ok(Vec::new());
            }
        }
        Some("REVIEWING") => {
            if let Some(node) = current.rev().find(|node| node["stage"] == "review") {
                if field(node, "node_id").is_some_and(sprint_planning::is_plan_review) {
                    return Ok(Vec::new());
                }
                if let Some(assignment) = field(node, "assignment_ref") {
                    if facts.rows("review_worktrees", task).any(|review| {
                        review["assignment_ref"] == assignment
                            && review["revision"] == runtime["revision"]
                            && !review["source_digest"].is_null()
                            && facts
                                .rows("task_owners", task)
                                .next()
                                .is_some_and(|owner| owner["epoch"] == review["owner_epoch"])
                    }) {
                        return Ok(Vec::new());
                    }
                    let checkout_bound = events
                        .clone()
                        .rev()
                        .filter(|row| row["type"] == "REVIEW_STARTED")
                        .map(payload)
                        .find(|started| started["assignment_ref"] == assignment)
                        .is_some_and(|started| {
                            field(&started, "binding").unwrap_or("checkout") == "checkout"
                        });
                    if !checkout_bound {
                        if let Some(packet) = events
                            .clone()
                            .rev()
                            .filter(|row| row["type"] == "REVIEW_PACKET")
                            .map(payload)
                            .find(|packet| packet["assignment_ref"] == assignment)
                            .filter(|packet| packet["binding"]["kind"] == "task_files")
                        {
                            let paths = serde_json::from_value::<Vec<String>>(
                                packet["binding"]["paths"].clone(),
                            )?;
                            return Ok(policy::absolute(root, &paths));
                        }
                    }
                }
            }
        }
        Some("VERIFYING") => {
            if runtime["plan_json"]["verification"]
                .as_array()
                .map_or(sprint_plan, |commands| {
                    if commands.is_empty() {
                        sprint_plan
                    } else {
                        commands
                            .iter()
                            .all(|argv| argv[0] == "cortex-verify-container")
                    }
                })
            {
                return Ok(Vec::new());
            }
            return Ok(vec![root.to_owned()]);
        }
        _ => return Ok(Vec::new()),
    }
    if sprint_plan {
        return Ok(Vec::new());
    }
    let mut paths = BTreeSet::new();
    for row in events.clone().filter(|row| {
        matches!(
            field(row, "type"),
            Some("NATIVE_PROJECT_WRITTEN" | "NATIVE_PROJECT_CHANGED")
        )
    }) {
        if let Some(path) = field(&payload(row), "path").filter(|path| !path.is_empty()) {
            paths.extend(policy::absolute(root, &[path.to_owned()]));
        }
    }
    for row in events.filter(|row| row["type"] == "ASSIGNMENT_WORKTREE_INTEGRATED") {
        let integrated = payload(row);
        if facts.rows("runtime_nodes", task).any(|node| {
            node["assignment_ref"].is_string()
                && node["assignment_ref"] == integrated["assignment_ref"]
        }) {
            let changed = serde_json::from_value::<Vec<String>>(integrated["paths"].clone())?;
            paths.extend(policy::absolute(root, &changed));
        }
    }
    if paths.is_empty() {
        paths.insert(root.to_owned());
    }
    Ok(paths.into_iter().collect())
}

fn current_review_overlap(
    facts: &FileCardFacts,
    task: &str,
    runtime: &Value,
    holder: &str,
    wait: &Value,
    root: &str,
) -> CoreResult<Vec<String>> {
    let own_root = task_root(facts, task, root);
    if own_root != task_root(facts, holder, root) {
        return Ok(Vec::new());
    }
    let mut paths = review_paths(facts, task, runtime, own_root)?;
    let holder_node = facts.rows("runtime_nodes", holder).find(|node| {
        node["node_id"] == wait["holder_node"]
            && field(wait, "holder_assignment")
                .is_none_or(|assignment| field(node, "assignment_ref") == Some(assignment))
    });
    if let Some(holder_node) = holder_node {
        let scope = node_scope(facts, holder, holder_node, root)?;
        paths.retain(|file| {
            scope.iter().any(|scope| {
                crate::scheduler::policy::scope_intersects_literal(scope, Path::new(file))
            })
        });
    } else {
        let recorded = serde_json::from_value::<Vec<String>>(wait["paths"].clone())?;
        paths.retain(|file| {
            recorded
                .iter()
                .any(|scope| crate::scheduler::policy::overlaps(scope, file))
        });
    }
    Ok(paths)
}

fn current_owner_path<'a>(
    facts: &'a FileCardFacts,
    project: &str,
    root: &str,
    path: &str,
) -> CoreResult<Option<&'a str>> {
    let Some(epoch) = facts
        .rows("code_editor_epoch", project)
        .next()
        .and_then(|row| field(row, "epoch"))
    else {
        return Ok(None);
    };
    let boot = crate::store::owner_file_leases::boot_id()?;
    if epoch
        .split_once(':')
        .is_none_or(|(prefix, _)| prefix != boot)
    {
        return Ok(None);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let mut leases = facts.rows("code_owner_file_leases", project).filter(|row| {
        row["state"] == "active"
            && field(row, "epoch") == Some(epoch)
            && number(row, "expires_at") > now
            && field(row, "checkout") == Some(root)
            && field(row, "path") == Some(path)
    });
    let Some(lease) = leases.next() else {
        return Ok(None);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(root)?;
        if u64::try_from(number(lease, "device")).ok() != Some(metadata.dev())
            || u64::try_from(number(lease, "inode")).ok() != Some(metadata.ino())
        {
            return Ok(None);
        }
    }
    Ok(field(lease, "path"))
}

pub(super) fn files_wait(
    facts: &FileCardFacts,
    project: &str,
    task: &str,
    root: &str,
) -> CoreResult<Option<CheckoutWait>> {
    let Some(runtime) = facts.rows("runtime_tasks", task).next() else {
        return Ok(None);
    };
    let state = field(runtime, "state").unwrap_or("");
    let Some(row) = open_write_notice(facts, task) else {
        return Ok(None);
    };
    let wait = payload(row);
    let node = field(&wait, "node");
    let worker_named_review = state == "EXECUTING"
        && facts.rows("runtime_nodes", task).any(|row| {
            row["revision"] == runtime["revision"]
                && row["node_id"] == "review"
                && row["stage"] == "execution"
                && row["status"] == "pending"
        });
    let review = node == Some("review") && !worker_named_review;
    if matches!(state, "REVIEWING" | "VERIFYING") && !review {
        return Ok(None);
    }

    let ru = russian(facts, task);
    if wait["reason"] == "owner_file_lease_held" {
        if let Some(path) = wait["paths"][0].as_str() {
            if current_owner_path(facts, project, root, path)?.is_some() {
                let message = if ru {
                    format!("Ожидаем, пока вы закончите редактировать {path} в Code")
                } else {
                    format!("Waiting for you to finish editing {path} in Code")
                };
                return Ok(Some(super::checkout_wait_notice(
                    message, None, review, state, ru,
                )));
            }
        }
        return Ok(None);
    }
    let Some(holder) = field(&wait, "holder_task") else {
        return Ok(None);
    };
    let sprint = wait["sprint_settlement"] == true;
    if if sprint {
        !current_sprint_holder(facts, task, holder, root, review)
    } else {
        !held_assignment(facts, holder, &wait)
    } {
        return Ok(None);
    }
    let binding = json!({
        "title": label(facts,holder),
        "workspace_holder": facts.workspace_task(holder),
        "holder_node": wait["holder_node"],
    });
    let paths = if review && !sprint {
        let paths = current_review_overlap(facts, task, runtime, holder, &wait, root)?;
        if paths.is_empty() {
            return Ok(None);
        }
        json!(paths)
    } else if !sprint && wait["holder_node"].is_string() {
        let Some(paths) = current_overlap(facts, task, runtime, holder, &wait, root)? else {
            return Ok(None);
        };
        json!(paths)
    } else {
        wait["paths"].clone()
    };
    render_file_wait(
        &binding,
        sprint,
        &paths.to_string(),
        root,
        state,
        ru,
        review,
    )
}

pub(super) fn integration_wait(
    facts: &FileCardFacts,
    task: &str,
) -> CoreResult<Option<(String, Option<FilesWait>)>> {
    let events = facts.rows("runtime_events", task).rev();
    let worktrees = facts.rows("assignment_worktrees", task);
    let mut observed = BTreeSet::new();
    for row in events.clone().filter(|row| {
        row["actor"] == "runtime" && row["type"] == "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED"
    }) {
        let wait = payload(row);
        let Some(assignment) = field(&wait, "assignment_ref") else {
            continue;
        };
        if !observed.insert(assignment.to_owned())
            || wait["reason"] != "assignment_worktree_target_busy"
        {
            continue;
        }
        let Some(worktree) = worktrees.clone().find(|tree| {
            tree["assignment_ref"] == assignment
                && tree["state"] == "bound"
                && tree["revision"] == wait["revision"]
        }) else {
            continue;
        };
        let plan = field(worktree, "plan_json")
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_default();
        if events.clone().any(|event| {
            event["type"] == "ASSIGNMENT_WORKTREE_RETIRED" && event["actor"] == "runtime" && {
                let retired = payload(event);
                retired["assignment_ref"] == assignment
                    && retired["revision"] == worktree["revision"]
                    && retired["checkout_id"] == plan["id"]
            }
        }) {
            continue;
        }
        let paths_of = |entry: &Value| {
            entry["paths"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        let mut owner = 0;
        for entry in wait["waiting_on"].as_array().into_iter().flatten() {
            let Some(holder) = field(entry, "holder_task") else {
                continue;
            };
            if holder == "owner" {
                owner += paths_of(entry).len();
            } else if holder != task && live_task(facts, holder) {
                let paths = paths_of(entry);
                let release_target = files(paths.len());
                let message = format!(
                    "Waiting for «{}» to finish writing {release_target}",
                    label(facts, holder)
                );
                let context = facts.workspace_task(holder).map(|id| FilesWait {
                    holder_task_id: id.into(),
                    release_target,
                    paths,
                });
                return Ok(Some((message, context)));
            }
        }
        if owner > 0 {
            return Ok(Some((
                format!("Waiting for you to finish editing {} in Code", files(owner)),
                None,
            )));
        }
    }
    Ok(None)
}

fn files(count: usize) -> String {
    if count == 1 {
        "1 file".into()
    } else {
        format!("{count} files")
    }
}

pub(super) fn stale_wait(
    facts: &FileCardFacts,
    project: &str,
    task: &str,
    root: &str,
    now: i64,
) -> CoreResult<Option<Value>> {
    let Some(runtime) = facts.rows("runtime_tasks", task).next() else {
        return Ok(None);
    };
    let state = field(runtime, "state").unwrap_or("");
    if !matches!(state, "EXECUTING" | "REVIEWING" | "VERIFYING") {
        return Ok(None);
    }
    let source = if let Some(row) = open_write_notice(facts, task) {
        if files_wait(facts, project, task, root)?.is_some() {
            Some((row, json!({"kind":"write_lease","blocker":payload(row)})))
        } else {
            None
        }
    } else {
        None
    };
    let source = source.or_else(|| {
        if state != "EXECUTING" {
            return None;
        }
        let mut waits = BTreeMap::new();
        for row in facts.rows("runtime_events",task).filter(|row| row["type"] == "WORKER_WAIT_CHANGED") {
            let wait = payload(row);
            if let Some(id) = field(&wait,"wait_id") {
                waits.insert(id.to_owned(),(row,wait));
            }
        }
        waits.into_values()
            .filter(|(_,wait)| wait["kind"] == "dependency" && wait["status"] == "parked" && wait["revision"] == runtime["revision"])
            .filter_map(|(row,wait)| {
                let producer = field(&wait,"producer").and_then(|producer| facts.rows("runtime_nodes",task)
                    .find(|node| field(node,"node_id") == Some(producer) && node["revision"] == runtime["revision"]));
                if producer.is_some_and(|node| dependency_result_ready(facts, task, runtime, node)) {
                    return None;
                }
                if producer.is_some_and(|node| active_dependency_producer(facts, task, node)) {
                    return None;
                }
                Some((row,json!({"kind":"dependency","blocker":{"node":wait["node_id"],"producer":wait["producer"],
                    "producer_status":producer.and_then(|node| field(node,"status")),"wait_id":wait["wait_id"]}})))
            }).min_by_key(|(row,_)| number(row,"id"))
    });
    let Some((source, mut wait)) = source else {
        return Ok(None);
    };
    let Some(at) =
        field(source, "created_at").and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
    else {
        return Ok(None);
    };
    let age = now.saturating_sub(at.timestamp());
    if age < crate::lifecycle::scheduling_watchdog::IDLE_SECS {
        return Ok(None);
    }
    wait["wait_seconds"] = age.into();
    Ok(Some(wait))
}

fn active_dependency_producer(facts: &FileCardFacts, task: &str, node: &Value) -> bool {
    let Some(assignment) = field(node, "assignment_ref").filter(|_| node["status"] == "running")
    else {
        return false;
    };
    let Some(owner) = facts.rows("task_owners", task).next() else {
        return false;
    };
    let now = crate::now();
    facts.rows("delegation_provisioning", task).any(|attempt| {
        attempt["idempotency_key"] == assignment
            && attempt["step"] == "ready"
            && attempt["status"] == "ready"
            && field(attempt, "engine_session_ref").is_some_and(|session| !session.is_empty())
            && facts.rows("trusted_channels", task).any(|channel| {
                channel["channel_id"] == attempt["channel_id"]
                    && channel["attempt_id"] == attempt["attempt_id"]
                    && channel["attempt_id"].is_string()
                    && channel["assignment_id"] == assignment
                    && channel["role"] == "worker"
                    && channel["owner_epoch"] == owner["epoch"]
                    && channel["revoked_at"].is_null()
                    && field(channel, "expires_at").is_none_or(|expires| expires > now.as_str())
            })
    })
}

fn stored_json(row: &Value, key: &str) -> Value {
    field(row, key)
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

fn dependency_result_ready(
    facts: &FileCardFacts,
    task: &str,
    runtime: &Value,
    node: &Value,
) -> bool {
    if node["stage"] != "execution" || node["status"] != "completed" {
        return false;
    }
    let dependencies = stored_json(node, "dependencies_json");
    if facts.rows("assignment_worktrees", task).any(|tree| {
        tree["state"] != "integrated"
            && (tree["revision"] != node["revision"]
                || tree["node_id"] == node["node_id"]
                || dependencies
                    .as_array()
                    .is_some_and(|deps| deps.contains(&tree["node_id"])))
            && !facts.rows("runtime_events", task).any(|row| {
                row["type"] == "ASSIGNMENT_WORKTREE_RETIRED" && row["actor"] == "runtime" && {
                    let retired = payload(row);
                    retired["revision"] == tree["revision"]
                        && retired["assignment_ref"] == tree["assignment_ref"]
                        && retired["checkout_id"] == stored_json(tree, "plan_json")["id"]
                }
            })
    }) {
        return false;
    }
    let result = stored_json(node, "result_json");
    let Some(report) = field(&result, "report_ref") else {
        return false;
    };
    let original = field(node, "assignment_ref").filter(|assignment| {
        facts.rows("reports", task).any(|row| row["id"] == report)
            && facts.rows("runtime_events", task).any(|row| {
                row["type"] == "WORKER_COMPLETED" && row["actor"] == "runtime" && {
                    let completed = payload(row);
                    completed["assignment_ref"] == *assignment
                        && completed["result"]["report_ref"] == report
                }
            })
    });
    let retained =
        &runtime["plan_json"]["_retained_execution"][field(node, "node_id").unwrap_or("")];
    let assignment = original.or_else(|| {
        field(retained, "assignment")
            .filter(|_| exact_retained_result(facts, task, node, Some(retained)))
    });
    assignment.is_some_and(|assignment| {
        !facts.rows("delegation_provisioning", task).any(|attempt| {
            attempt["idempotency_key"] == assignment
                && (attempt["status"] != "terminated"
                    || (attempt["attempt_id"].is_string()
                        && (facts
                            .rows("capacity_reservations", task)
                            .any(|reservation| {
                                reservation["attempt_id"] == attempt["attempt_id"]
                                    && reservation["state"] != "released"
                            })
                            || facts.rows("attempt_process_registry", task).any(|process| {
                                process["attempt_id"] == attempt["attempt_id"]
                                    && process["terminated_at"].is_null()
                            }))))
        })
    })
}

fn exact_retained_result(
    facts: &FileCardFacts,
    task: &str,
    current: &Value,
    retained: Option<&Value>,
) -> bool {
    const GATES: [&str; 2] = ["_consultation", "_diagnose"];
    let revision = retained
        .and_then(|binding| binding["revision"].as_i64())
        .unwrap_or_else(|| number(current, "revision"));
    let Some(original) = facts.rows("runtime_nodes", task).find(|node| {
        node["revision"] == revision
            && node["node_id"] == current["node_id"]
            && node["stage"] == "execution"
            && node["status"] == "completed"
            && node["result_json"] == current["result_json"]
    }) else {
        return false;
    };
    let Some(assignment) = field(original, "assignment_ref") else {
        return false;
    };
    if !current["assignment_ref"].is_null() && current["assignment_ref"] != assignment {
        return false;
    }
    let result = stored_json(original, "result_json");
    let (Some(report), Some(digest), Some(checks)) = (
        field(&result, "report_ref"),
        field(&result, "report_digest"),
        result["checks"].as_array(),
    ) else {
        return false;
    };
    if result["objective_status"] != "complete"
        || checks
            .iter()
            .any(|check| check["replacement_review"]["status"] == "pending")
        || !facts
            .rows("reports", task)
            .any(|row| row["id"] == report && row["kind"] == "report")
        || !facts
            .rows("editions", report)
            .next_back()
            .is_some_and(|row| row["digest"] == digest)
        || facts
            .rows("assignment_worktrees", task)
            .any(|tree| tree["assignment_ref"] == assignment && tree["state"] != "integrated")
    {
        return false;
    }
    let Some(attempt) = facts
        .rows("delegation_provisioning", task)
        .find(|row| row["idempotency_key"] == assignment)
    else {
        return false;
    };
    if !attempt["attempt_id"].is_string()
        || !facts
            .rows("task_owners", task)
            .next()
            .is_some_and(|owner| number(owner, "epoch") >= number(attempt, "owner_epoch"))
        || !facts.rows("trusted_channels", task).any(|channel| {
            channel["channel_id"] == attempt["channel_id"]
                && channel["attempt_id"] == attempt["attempt_id"]
                && channel["owner_epoch"] == attempt["owner_epoch"]
                && channel["role"] == "worker"
                && (channel["assignment_id"].is_null() || channel["assignment_id"] == assignment)
        })
    {
        return false;
    }
    let mut completed = facts.rows("runtime_events", task).filter(|row| {
        if row["type"] != "WORKER_COMPLETED" || row["actor"] != "runtime" {
            return false;
        }
        let binding = payload(row);
        binding["assignment_ref"] == assignment
            && binding["attempt_id"] == attempt["attempt_id"]
            && binding["result"] == result
            && retained.is_none_or(|retained| {
                *retained
                    == json!({"revision":revision,"assignment":assignment,
                    "attempt":attempt["attempt_id"],"event":row["id"]})
            })
            && !facts.rows("runtime_events", task).any(|invalid| {
                invalid["actor"] == "runtime"
                    && invalid["type"] == "OUTCOME_EVIDENCE_INVALIDATED"
                    && payload(invalid)["execution_event"] == row["id"]
            })
    });
    if completed.next().is_none() || completed.next().is_some() {
        return false;
    }
    let name = field(original, "node_id").unwrap_or("");
    let dependencies = stored_json(original, "dependencies_json");
    GATES.contains(&name)
        || GATES.iter().all(|gate| {
            !dependencies
                .as_array()
                .is_some_and(|deps| deps.iter().any(|dep| dep == *gate))
                || facts.rows("runtime_nodes", task).any(|node| {
                    node["revision"] == revision
                        && node["node_id"] == *gate
                        && exact_retained_result(facts, task, node, None)
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn set(facts: &mut FileCardFacts, table: &str, groups: &[(&str, &[Value])]) {
        facts.set_rows(
            table.into(),
            groups
                .iter()
                .map(|(task, rows)| {
                    (
                        (*task).into(),
                        rows.iter()
                            .cloned()
                            .enumerate()
                            .map(|(index, row)| (index as i64, row))
                            .collect(),
                    )
                })
                .collect::<HashMap<_, _>>(),
        );
    }

    #[test]
    fn named_writer_wait_uses_the_current_overlap() -> CoreResult<()> {
        let mut facts = FileCardFacts::default();
        facts.add_binding("holder", "holder-card");
        set(
            &mut facts,
            "runtime_tasks",
            &[
                ("waiting", &[json!({"state":"EXECUTING","revision":1})]),
                (
                    "holder",
                    &[json!({"state":"EXECUTING","revision":1,"goal":"Holder"})],
                ),
            ],
        );
        let notice = json!({"node":"edit","holder_task":"holder","holder_node":"write",
            "holder_assignment":"writer","paths":["/checkout/src"]});
        set(
            &mut facts,
            "runtime_events",
            &[(
                "waiting",
                &[json!({
                    "type":"NATIVE_WRITE_CONFLICT_WAITING","payload_json":notice.to_string(),
                })],
            )],
        );
        for (scope, expected) in [
            ("src/lib.rs", Some("src/lib.rs (step write)")),
            ("docs/guide.md", None),
        ] {
            set(
                &mut facts,
                "runtime_nodes",
                &[
                    (
                        "waiting",
                        &[json!({"node_id":"edit","revision":1,"status":"pending",
                    "scope_json":r#"["src/**"]"#,"dependencies_json":"[]"})],
                    ),
                    (
                        "holder",
                        &[json!({"node_id":"write","revision":1,"status":"running",
                    "assignment_ref":"writer","scope_json":json!([scope]).to_string()})],
                    ),
                ],
            );
            let shown = files_wait(&facts, "p", "waiting", "/checkout")?;
            assert_eq!(
                shown
                    .as_ref()
                    .and_then(|(_, context, _)| context.as_ref())
                    .map(|context| context.release_target.as_str()),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn stale_dependency_requires_the_producers_current_worker_binding() -> CoreResult<()> {
        let mut facts = FileCardFacts::default();
        let wait = json!({"kind":"dependency","status":"parked","revision":1,
            "node_id":"consumer","producer":"producer","wait_id":"wait"});
        set(
            &mut facts,
            "runtime_events",
            &[(
                "task",
                &[json!({
                    "id":1,"type":"WORKER_WAIT_CHANGED","payload_json":wait.to_string(),
                    "created_at":"2020-01-01T00:00:00Z",
                })],
            )],
        );
        set(
            &mut facts,
            "runtime_tasks",
            &[("task", &[json!({"state":"EXECUTING","revision":1})])],
        );
        set(
            &mut facts,
            "task_owners",
            &[("task", &[json!({"epoch":2})])],
        );
        set(
            &mut facts,
            "runtime_nodes",
            &[(
                "task",
                &[json!({
                    "node_id":"producer","revision":1,"status":"running","assignment_ref":"producer-assignment",
                })],
            )],
        );
        set(
            &mut facts,
            "delegation_provisioning",
            &[(
                "task",
                &[json!({
                    "idempotency_key":"producer-assignment","step":"ready","status":"ready",
                    "engine_session_ref":"session","channel_id":"channel","attempt_id":"attempt",
                })],
            )],
        );
        let now = 1_600_000_000;
        for epoch in [1, 2] {
            set(
                &mut facts,
                "trusted_channels",
                &[(
                    "task",
                    &[json!({
                        "channel_id":"channel","attempt_id":"attempt","assignment_id":"producer-assignment",
                        "role":"worker","owner_epoch":epoch,
                    })],
                )],
            );
            let stale = stale_wait(&facts, "p", "task", "/checkout", now)?;
            assert_eq!(stale.is_some(), epoch == 1);
        }
        Ok(())
    }

    #[test]
    fn a_review_wait_tracks_the_bound_files_and_skips_plan_reviews() -> CoreResult<()> {
        let mut facts = FileCardFacts::default();
        let notice = json!({"node":"review","holder_task":"holder","holder_node":"write",
            "holder_assignment":"writer","paths":["/checkout"]});
        let packet = |file| json!({"assignment_ref":"reviewer","binding":{"kind":"task_files","paths":[file]}});
        set(
            &mut facts,
            "runtime_tasks",
            &[
                ("waiting", &[json!({"state":"REVIEWING","revision":1})]),
                (
                    "holder",
                    &[json!({"state":"EXECUTING","revision":1,"goal":"Holder"})],
                ),
            ],
        );
        for (review, file, blocked) in [
            ("_plan_review_1", "docs/guide.md", false),
            ("_review_1", "src/lib.rs", false),
            ("_review_1", "docs/guide.md", true),
        ] {
            set(
                &mut facts,
                "runtime_nodes",
                &[
                    (
                        "waiting",
                        &[json!({"node_id":review,"revision":1,"stage":"review",
                    "assignment_ref":"reviewer","status":"running"})],
                    ),
                    (
                        "holder",
                        &[json!({"node_id":"write","revision":1,"status":"running",
                    "assignment_ref":"writer","scope_json":r#"["docs/"]"#})],
                    ),
                ],
            );
            set(
                &mut facts,
                "runtime_events",
                &[(
                    "waiting",
                    &[
                        json!({"type":"REVIEW_PACKET","payload_json":packet(file).to_string()}),
                        json!({"type":"NATIVE_WRITE_CONFLICT_WAITING","payload_json":notice.to_string()}),
                    ],
                )],
            );
            let shown = files_wait(&facts, "p", "waiting", "/checkout")?;
            assert_eq!(shown.is_some(), blocked);
            if let Some((message, _, warning)) = shown {
                assert!(message.contains("docs/guide.md"));
                assert_eq!(warning, "review_checkout_wait");
            }
        }
        Ok(())
    }

    #[test]
    fn a_sprint_writer_release_clears_the_wait_before_the_peer_task_finishes() -> CoreResult<()> {
        let mut facts = FileCardFacts::default();
        facts.add_binding("holder", "holder-card");
        let batch = json!({"batch_id":"batch","members":["holder-card","waiting-card"]});
        let notice =
            json!({"node":"edit","holder_task":"holder","sprint_settlement":true,"paths":[]});
        set(
            &mut facts,
            "runtime_tasks",
            &[
                ("waiting", &[json!({"state":"EXECUTING","revision":1})]),
                (
                    "holder",
                    &[json!({"state":"EXECUTING","revision":1,"goal":"Holder"})],
                ),
            ],
        );
        let admission = |id| {
            json!({"id":id,"type":"SPRINT_PARALLEL_ADMITTED","actor":"runtime",
            "payload_json":batch.to_string()})
        };
        for (released_batch, blocked) in [("older-batch", true), ("batch", false)] {
            let release = json!({"batch_id":released_batch,"draft_id":"holder-card"});
            set(
                &mut facts,
                "runtime_events",
                &[
                    (
                        "holder",
                        &[
                            admission(1),
                            json!({"id":5,"type":"SPRINT_PARALLEL_WRITER_RELEASED","actor":"runtime",
                        "payload_json":release.to_string()}),
                        ],
                    ),
                    (
                        "waiting",
                        &[
                            admission(2),
                            json!({"id":3,"type":"NATIVE_WRITE_CONFLICT_WAITING","payload_json":notice.to_string()}),
                        ],
                    ),
                ],
            );
            let shown = files_wait(&facts, "p", "waiting", "/checkout")?;
            assert_eq!(shown.is_some(), blocked);
            if let Some((_, _, warning)) = shown {
                assert_eq!(warning, "waiting_for_sprint_turn");
            }
        }
        Ok(())
    }

    #[test]
    fn a_retained_dependency_rechecks_the_current_report_edition() {
        let mut facts = FileCardFacts::default();
        let result = json!({"report_ref":"report","report_digest":"digest",
            "objective_status":"complete","checks":[]});
        let completed = json!({"assignment_ref":"worker","attempt_id":"attempt","result":result});
        let node = |revision, assignment| {
            json!({"node_id":"producer","revision":revision,
            "stage":"execution","status":"completed","result_json":result.to_string(),
            "assignment_ref":assignment,"dependencies_json":"[]"})
        };
        let current = node(2, None);
        let runtime = json!({"plan_json":{"_retained_execution":{"producer":{
            "revision":1,"assignment":"worker","attempt":"attempt","event":4,
        }}}});
        set(
            &mut facts,
            "runtime_nodes",
            &[("task", &[node(1, Some("worker")), current.clone()])],
        );
        set(
            &mut facts,
            "runtime_events",
            &[(
                "task",
                &[json!({
                    "id":4,"type":"WORKER_COMPLETED","actor":"runtime","payload_json":completed.to_string(),
                })],
            )],
        );
        set(
            &mut facts,
            "task_owners",
            &[("task", &[json!({"epoch":2})])],
        );
        set(
            &mut facts,
            "reports",
            &[("task", &[json!({"id":"report","kind":"report"})])],
        );
        set(
            &mut facts,
            "delegation_provisioning",
            &[(
                "task",
                &[json!({
                    "idempotency_key":"worker","attempt_id":"attempt","channel_id":"channel",
                    "owner_epoch":1,"status":"terminated",
                })],
            )],
        );
        set(
            &mut facts,
            "trusted_channels",
            &[(
                "task",
                &[json!({
                    "channel_id":"channel","attempt_id":"attempt","owner_epoch":1,
                    "role":"worker","assignment_id":"worker","revoked_at":"then",
                })],
            )],
        );
        for (digest, expected) in [("digest", true), ("new-edition", false)] {
            set(
                &mut facts,
                "editions",
                &[("report", &[json!({"digest":digest})])],
            );
            assert_eq!(
                dependency_result_ready(&facts, "task", &runtime, &current),
                expected
            );
        }
    }
}
