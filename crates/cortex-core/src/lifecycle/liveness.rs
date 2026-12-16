//! The liveness invariant: an active task always has a live attempt (driver, coordinator,
//! worker, reviewer or verification) or a recorded wait that names who or what wakes it.
//! A task that has neither is a runtime bug, never a wait. The service looks for it
//! periodically and on every wake. This module only decides, from recorded facts, whether
//! a task that has no live driver in its process breaks the invariant, when the next
//! recovery is due, and records that recovery through the ordinary technical stop, so the
//! task's coordinator takes over by the existing recovery path.
//!
//! Only states whose work is run by the task's own driver are covered (`EXECUTING`,
//! `REVIEWING`, `VERIFYING`, `RECONCILING`). `RECOVERING`, `WAITING_USER`, `PAUSED` and the
//! terminal states have their own recorded owner (the continuation, the question, the
//! owner), and planning for a sprint is run by the sprint loop.
use super::{domain, event_tx};
use crate::{CoreResult, TaskState};
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};

/// How long a task must have been without any recorded event before a missing driver is
/// a violation. A driver that just ended, or a continuation that is about to launch,
/// always records something first.
pub const GRACE_SECS: i64 = 45;
/// The longest gap between two recoveries of the same task without progress in between.
pub const MAX_BACKOFF_SECS: i64 = 30 * 60;
/// From this recovery on, the task shows an owner-visible reason. The runtime keeps
/// recovering, at the longest gap.
pub const ESCALATE_AFTER: i64 = 3;
/// The event a recovery records, with the reason, graph state and attempt.
pub const RECOVERY_EVENT: &str = "TASK_LIVENESS_RECOVERY";
/// The stop code of a recovery is this prefix and the violation reason.
pub const STOP_PREFIX: &str = "liveness_";

/// Events that show the task moved on, which restarts the recovery count.
pub(crate) const PROGRESS: &[&str] = &[
    "NATIVE_ATTEMPT_DELIVERY",
    "WORKER_COMPLETED",
    "PLAN_ACCEPTED",
    "REVIEW_STARTED",
    "VERIFICATION_PASSED",
    "TASK_PROGRESS",
    "USER_ANSWER_RECEIVED",
    "USER_STEERING",
    "TASK_REOPENED",
    "OWNER_TASK_RESUMED",
    "OWNER_RETRY_REQUESTED",
    "OWNER_REPLAN_REQUESTED",
];

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Not an active state this check covers, or finished.
    Inactive,
    /// A recorded wait with a concrete waker, never a violation.
    Waiting(&'static str),
    /// No live attempt and no recorded wait.
    Violation(&'static str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Due {
    /// A recovery was recorded recently; the next is due in this many seconds.
    NotBefore(i64),
    /// Recover now; this is attempt number `attempt` since the last progress.
    Now { attempt: i64 },
}

/// The verdict for a task whose process holds no live driver. The caller decides
/// liveness of the driver; everything here is read from the store.
pub fn verdict(db: &Connection, task: &str) -> CoreResult<Verdict> {
    verdict_at(db, task, chrono::Utc::now().timestamp())
}

pub(super) fn verdict_at(db: &Connection, task: &str, now: i64) -> CoreResult<Verdict> {
    let (state, revision) = domain::task_tx(db, task)?;
    let covered = matches!(
        state,
        TaskState::Executing | TaskState::Reviewing | TaskState::Verifying | TaskState::Reconciling
    );
    if !covered {
        return Ok(match state {
            TaskState::WaitingUser => Verdict::Waiting("owner_question"),
            TaskState::Recovering => Verdict::Waiting("runtime_continuation"),
            _ => Verdict::Inactive,
        });
    }
    let planning_sprint: Option<String> = db
        .query_row(
            "SELECT json_extract(o.options_json,'$.planningSprintId') FROM workspace_executions e
             JOIN workspace_task_options o ON o.task_id=e.task_id WHERE e.runtime_task_id=?",
            [task],
            |r| r.get(0),
        )
        .ok()
        .flatten();
    if planning_sprint.is_some() {
        return Ok(Verdict::Inactive);
    }
    let blocker: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if blocker.as_deref() == Some(super::automatic::RETRY_LIMIT_WAIT) {
        return Ok(Verdict::Waiting("runtime_continuation"));
    }
    let open_question: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
        [task],
        |r| r.get(0),
    )?;
    if open_question {
        return Ok(Verdict::Waiting("owner_question"));
    }
    if !super::obstacles::open_actions(db, task)?.is_empty()
        || !super::obstacles::open_decisions(db, task)?.is_empty()
    {
        return Ok(Verdict::Waiting("owner_action"));
    }
    if state == TaskState::Executing && super::waits::external_job_watch::parked(db, task)? {
        // The runtime's own prober wakes a parked external-job watch.
        return Ok(Verdict::Waiting("external_job_watch"));
    }
    if crate::scheduler::policy::peer_task_wait::held(db, task)?
        || crate::scheduler::policy::peer_yield::held(db, task)?
    {
        return Ok(Verdict::Waiting("peer_task"));
    }
    if matches!(state, TaskState::Executing | TaskState::Reviewing) {
        if super::admission::write_blocker_tx(db, task)?.is_some() {
            return Ok(Verdict::Waiting("write_access"));
        }
        let stage = if state == TaskState::Executing {
            "execution"
        } else {
            "review"
        };
        if crate::scheduler::policy::ready_retry_deadline_tx(db, task, revision, stage, now as f64)?
            .is_some()
        {
            return Ok(Verdict::Waiting("retry_timer"));
        }
    }
    if let Some(wait) = super::scheduling_watchdog::registered_wait(db, task)? {
        return Ok(Verdict::Waiting(wait));
    }
    let graph = nodes(db, task, revision)?;
    Ok(Verdict::Violation(match state {
        TaskState::Executing => graph.execution_reason(),
        TaskState::Reviewing => "review_without_reviewer",
        TaskState::Verifying => "verification_without_runner",
        _ => "reconciliation_without_coordinator",
    }))
}

struct Graph {
    ready_unassigned: Vec<String>,
    assignment_not_started: Vec<String>,
    running: Vec<String>,
    blocked: Vec<String>,
    dead_dependency: Vec<String>,
    failed: Vec<String>,
    completed: usize,
}
impl Graph {
    fn execution_reason(&self) -> &'static str {
        if !self.ready_unassigned.is_empty() {
            "ready_node_unassigned"
        } else if !self.assignment_not_started.is_empty() {
            "assignment_not_started"
        } else if !self.running.is_empty() {
            "running_node_without_worker"
        } else if !self.dead_dependency.is_empty() {
            "dependency_never_settles"
        } else if !self.failed.is_empty() {
            "failed_node_unhandled"
        } else if self.blocked.is_empty() && self.completed > 0 {
            "execution_finished_without_transition"
        } else {
            "no_live_attempt"
        }
    }
    fn json(&self) -> Value {
        let cap = |v: &Vec<String>| v.iter().take(12).cloned().collect::<Vec<_>>();
        json!({
            "ready_unassigned": cap(&self.ready_unassigned),
            "assignment_not_started": cap(&self.assignment_not_started),
            "running": cap(&self.running),
            "blocked": cap(&self.blocked),
            "dead_dependency": cap(&self.dead_dependency),
            "failed": cap(&self.failed),
            "completed": self.completed,
        })
    }
}

fn nodes(db: &Connection, task: &str, revision: i64) -> CoreResult<Graph> {
    let rows = db
        .prepare(
            "SELECT node_id,status,assignment_ref,dependencies_json FROM runtime_nodes
             WHERE task_id=? AND revision=? ORDER BY rowid",
        )?
        .query_map((task, revision), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let status = |id: &str| rows.iter().find(|n| n.0 == id).map(|n| n.1.as_str());
    let mut graph = Graph {
        ready_unassigned: vec![],
        assignment_not_started: vec![],
        running: vec![],
        blocked: vec![],
        dead_dependency: vec![],
        failed: vec![],
        completed: 0,
    };
    for (id, node_status, assignment, dependencies) in &rows {
        match node_status.as_str() {
            "completed" => graph.completed += 1,
            "running" => graph.running.push(id.clone()),
            "failed" => graph.failed.push(id.clone()),
            "pending" => {
                let dependencies: Vec<String> =
                    serde_json::from_str(dependencies).unwrap_or_default();
                if dependencies
                    .iter()
                    .any(|d| matches!(status(d), None | Some("failed" | "cancelled")))
                {
                    graph.dead_dependency.push(id.clone());
                } else if dependencies.iter().all(|d| status(d) == Some("completed")) {
                    if assignment.is_some() {
                        graph.assignment_not_started.push(id.clone());
                    } else {
                        graph.ready_unassigned.push(id.clone());
                    }
                } else {
                    graph.blocked.push(id.clone());
                }
            }
            _ => {}
        }
    }
    Ok(graph)
}

/// The compact graph state a recovery turn is given and the event records.
pub fn graph_state(db: &Connection, task: &str) -> CoreResult<Value> {
    let (state, revision) = domain::task_tx(db, task)?;
    let mut graph = nodes(db, task, revision)?.json();
    graph["state"] = json!(state.as_str());
    graph["revision"] = json!(revision);
    Ok(graph)
}

fn unix_of(db: &Connection, sql: &str, task: &str) -> CoreResult<Option<i64>> {
    Ok(db
        .query_row(sql, [task], |r| r.get::<_, Option<i64>>(0))
        .unwrap_or(None))
}

/// Seconds since the newest recorded event of the task. The scheduling watchdog's own
/// record is not activity of the task, so it never postpones a recovery or a stall.
pub fn idle_seconds(db: &Connection, task: &str, now: i64) -> CoreResult<i64> {
    let newest = unix_of(
        db,
        "SELECT CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events WHERE task_id=?
         AND type NOT IN ('TASK_SCHEDULING_WATCHDOG','TASK_SCHEDULING_WAIT_STALE') ORDER BY id DESC LIMIT 1",
        task,
    )?;
    Ok(newest.map_or(0, |at| (now - at).max(0)))
}

/// Recoveries recorded since the last progress.
pub fn attempts(db: &Connection, task: &str) -> CoreResult<i64> {
    let list = PROGRESS
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(",");
    Ok(db.query_row(
        &format!(
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>coalesce(
               (SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN ({list})),0)"
        ),
        (task, RECOVERY_EVENT),
        |r| r.get(0),
    )?)
}

/// The gap that must pass after recovery number `attempts` before the next one.
pub fn gap_after(attempts: i64) -> i64 {
    (GRACE_SECS << attempts.clamp(0, 10)).min(MAX_BACKOFF_SECS)
}

/// Whether a recovery is due now: after the grace for the first, then at a doubling gap
/// up to `MAX_BACKOFF_SECS` for repeats without progress in between.
pub fn due(db: &Connection, task: &str, now: i64) -> CoreResult<Due> {
    let done = attempts(db, task)?;
    if done == 0 {
        let wait = GRACE_SECS - idle_seconds(db, task, now)?;
        return Ok(if wait > 0 {
            Due::NotBefore(wait)
        } else {
            Due::Now { attempt: 1 }
        });
    }
    let last = unix_of(
        db,
        "SELECT CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events
         WHERE task_id=? AND type='TASK_LIVENESS_RECOVERY' ORDER BY id DESC LIMIT 1",
        task,
    )?
    .unwrap_or(0);
    let wait = last + gap_after(done) - now;
    Ok(if wait > 0 {
        Due::NotBefore(wait)
    } else {
        Due::Now { attempt: done + 1 }
    })
}

/// Seconds until this task next needs a recovery, read-only: `None` when it does not
/// violate the invariant, `Some(0)` when a recovery is due now. The caller decides whether
/// a live driver exists; this reads only indexed rows of the one task.
pub fn next_due(db: &Connection, task: &str, now: i64) -> CoreResult<Option<i64>> {
    if !matches!(verdict_at(db, task, now)?, Verdict::Violation(_)) {
        return Ok(None);
    }
    Ok(Some(match due(db, task, now)? {
        Due::Now { .. } => 0,
        Due::NotBefore(wait) => wait,
    }))
}

/// The SQL that the periodic liveness check runs, for the query-plan regression test.
pub const ACTIVE_TASKS_SQL: &str = "SELECT runtime_tasks.task_id,o.owner_ref,o.epoch FROM runtime_tasks
                         JOIN task_owners o USING(task_id)
                         WHERE runtime_tasks.state IN ('PLANNING','PLAN_READY','ANSWER_READY','EXECUTING','RECOVERING','REVIEWING','VERIFYING','RECONCILING')
                         ORDER BY runtime_tasks.rowid";

/// Records one recovery: the event (reason, graph, attempt, whether the owner can see
/// it) and the ordinary technical stop `liveness_<reason>`, which hands the task to its
/// coordinator through the strategy ladder and its existing wake. The event is kept even
/// when the stop is refused, so a refusal is spaced by the same backoff and never loops.
/// `None` when the task no longer violates the invariant or the next recovery is not due.
pub fn recover_tx(db: &Transaction<'_>, task: &str, now: i64) -> CoreResult<Option<Value>> {
    let Verdict::Violation(reason) = verdict_at(db, task, now)? else {
        return Ok(None);
    };
    let Due::Now { attempt } = due(db, task, now)? else {
        return Ok(None);
    };
    let idle = idle_seconds(db, task, now)?;
    if !super::scheduling_watchdog::effects_clear(db, task)? {
        return Ok(None);
    }
    let action = match reason {
        "ready_node_unassigned"
        | "execution_finished_without_transition"
        | "review_without_reviewer"
        | "verification_without_runner" => "resume_driver",
        "reconciliation_without_coordinator" => "continue",
        _ => "handoff",
    };
    let escalated = attempt > ESCALATE_AFTER;
    let payload = json!({
        "reason": reason,
        "action": action,
        "attempt": attempt,
        "escalated": escalated,
        "idle_seconds": idle,
        "graph": graph_state(db, task)?,
        "next_gap_seconds": gap_after(attempt),
    });
    event_tx(db, task, RECOVERY_EVENT, payload.clone())?;
    if action != "handoff" {
        return Ok(Some(payload));
    }
    db.execute_batch("SAVEPOINT liveness_stop")?;
    match domain::stop_tx(db, task, &format!("{STOP_PREFIX}{reason}")) {
        Ok(_) => db.execute_batch("RELEASE liveness_stop")?,
        Err(error) => {
            db.execute_batch("ROLLBACK TO liveness_stop; RELEASE liveness_stop")?;
            let mut refused = payload;
            refused["stop_refused"] = json!(error.code());
            return Ok(Some(refused));
        }
    }
    Ok(Some(payload))
}

/// What the owner is told while a violation is unresolved: who acts next and why. Present
/// from the recovery that found the task without a live attempt until the task shows
/// progress again. The escalated form (`owner: true`) appears after repeated recoveries
/// that did not restore progress.
pub fn exposed(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let list = PROGRESS
        .iter()
        .map(|t| format!("'{t}'"))
        .collect::<Vec<_>>()
        .join(",");
    let latest: Option<String> = db
        .query_row(
            &format!(
                "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
                 AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN ({list})),0)
                 ORDER BY id DESC LIMIT 1"
            ),
            (task, RECOVERY_EVENT),
            |r| r.get(0),
        )
        .ok();
    let Some(payload) = latest.and_then(|p| serde_json::from_str::<Value>(&p).ok()) else {
        return Ok(None);
    };
    Ok(Some(exposed_payload(&payload)))
}

pub(crate) fn exposed_payload(payload: &Value) -> Value {
    let reason = payload["reason"].as_str().unwrap_or("no_live_attempt");
    let attempt = payload["attempt"].as_i64().unwrap_or(1);
    let escalated = payload["escalated"] == true;
    let text = if escalated {
        format!(
            "No worker is running and {attempt} automatic recoveries did not restore progress ({}). The coordinator is tried again; open the task to steer or stop it.",
            describe(reason)
        )
    } else {
        format!(
            "No worker was running ({}). The coordinator is taking over.",
            describe(reason)
        )
    };
    json!({
        "reason": reason, "attempt": attempt, "owner": escalated, "text": text,
    })
}

fn describe(reason: &str) -> &'static str {
    match reason {
        "ready_node_unassigned" => "a ready step had no assignment",
        "assignment_not_started" => "an assigned step was never started",
        "running_node_without_worker" => "a step was marked running with no worker",
        "dependency_never_settles" => "a step waits on a dependency that will not finish",
        "failed_node_unhandled" => "a failed step was not handled",
        "execution_finished_without_transition" => {
            "all steps finished but the task did not advance"
        }
        "review_without_reviewer" => "a review had no reviewer",
        "verification_without_runner" => "verification had no runner",
        "reconciliation_without_coordinator" => "reconciliation had no coordinator",
        _ => "nothing was running or waiting",
    }
}
