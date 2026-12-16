//! The stall invariant: a PLANNING, EXECUTING or RECOVERING task always has a next
//! action (a live driver or turn, a scheduled recovery, a recorded wait with a waker) or
//! an owner-visible question. `liveness` finds an active task with no live attempt and
//! recovers it; this module is the last guard behind it: a task that, with no live
//! driver in its process, records nothing for the threshold and shows the owner no open
//! question is a dead end, never a wait. It records `STALL_DETECTED` and uses the
//! ordinary technical stop (`task_stalled`) once per owner input. A refused stop or
//! a recurrent stall goes to the coordinator's delivery decision when safe.
//! The caller decides whether the
//! task has a live driver in this process.
use super::{automatic, domain, event_tx, liveness, waits};
use crate::{CoreError, CoreResult, TaskState};
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeSet;

/// A failed node may already belong to an owner decision, access action or
/// external recheck even before a question card exists.
pub(super) fn obstacle_pending(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(super::obstacles::pending_handoff(db, task)?
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
            [task],
            |row| row.get::<_, bool>(0),
        )?)
}

/// A parked consumer cannot make progress on its own if its producer is one
/// of the exhausted nodes or depends on one. Other waits still take priority.
pub(crate) fn handoff_ready(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    roots: &BTreeSet<String>,
) -> CoreResult<bool> {
    if roots.is_empty() {
        return Ok(false);
    }
    let stage = if domain::task_tx(db, task)?.0 == TaskState::Reviewing {
        "review"
    } else {
        "execution"
    };
    let graph = crate::scheduler::ready_graph(db, task, revision, stage)?;
    if roots.iter().any(|id| {
        !graph
            .nodes
            .iter()
            .any(|node| &node.id == id && matches!(node.status.as_str(), "pending" | "failed"))
    }) {
        return Ok(false);
    }
    let mut blocked = roots.clone();
    for node in graph.ready {
        if !crate::scheduler::retry::exhausted(db, task, revision, &node)? {
            return Ok(false);
        }
        blocked.insert(node);
    }
    loop {
        let before = blocked.len();
        for node in &graph.nodes {
            if node.status == "pending" && node.dependencies.iter().any(|d| blocked.contains(d)) {
                blocked.insert(node.id.clone());
            }
        }
        if blocked.len() == before {
            break;
        }
    }
    replanning_ready(db, task, |w| {
        w["status"] == "parked"
            && (w["node_id"].as_str().is_some_and(|id| roots.contains(id))
                || (w["decision"] == "linked"
                    && w["producer"]
                        .as_str()
                        .is_some_and(|producer| blocked.contains(producer))))
    })
}

fn replanning_ready(
    db: &Transaction<'_>,
    task: &str,
    included: impl Fn(&Value) -> bool,
) -> CoreResult<bool> {
    if automatic::held(db, task)?
        || obstacle_pending(db, task)?
        || domain::owner_stop_unhandled_tx(db, task)?
        || domain::coordinator_stop_pending(db, task)?
        || !super::steering::pending(db, task)?.is_empty()
        || waits::holds_automatic_continuation(db, task)?
        || crate::workspace::worktrees::assignments::planning_wait_pending(db, task)?
        || crate::scheduler::policy::peer_task_wait::held(db, task)?
        || crate::scheduler::policy::peer_yield::held(db, task)?
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=?1)
            OR EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                WHERE n.task_id=?1 AND n.revision=t.revision AND n.status='running')",
            [task],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(false);
    }
    let revision = domain::task_tx(db, task)?.1;
    if waits::projection_tx(db, task)?.iter().any(|w| {
        w["revision"] == revision
            && w["kind"] == "dependency"
            && matches!(w["status"].as_str(), Some("signalled" | "parked"))
            && !included(w)
    }) {
        return Ok(false);
    }
    use super::effects::{self, Purpose, Verdict};
    match automatic::require_processes_gone(db, task) {
        Err(CoreError::Refused("lost_worker_termination_unconfirmed")) => return Ok(false),
        other => other?,
    }
    Ok(domain::recovery_cancellations_tx(db, task)?.1.is_empty()
        && effects::assess(db, task, Purpose::Delivery)? != Verdict::Blocked)
}

pub(crate) fn unfinished(
    db: &Connection,
    task: &str,
    revision: i64,
    node: Option<&str>,
) -> CoreResult<Vec<Value>> {
    let mut query = db.prepare(
        "SELECT node_id,objective,status FROM runtime_nodes
        WHERE task_id=?1 AND revision=?2 AND (?3 IS NULL OR node_id=?3)
        AND status NOT IN ('completed','cancelled') ORDER BY node_id LIMIT 12",
    )?;
    let rows = query.query_map((task,revision,node),|r|Ok(json!({
        "id":r.get::<_,String>(0)?,"statement":r.get::<_,String>(1)?,"status":r.get::<_,String>(2)?
    })))?.collect::<Result<Vec<_>,_>>()?;
    Ok(rows)
}

/// Seconds without any recorded event before a task with no driver, no recorded wait
/// and no open question is stalled.
pub const STALL_SECS: i64 = 10 * 60;
pub const STALL_EVENT: &str = "STALL_DETECTED";
/// The technical stop reason of the runtime's first answer to a stall.
pub const STALL_REASON: &str = "task_stalled";

/// The threshold in force: `CORTEX_STALL_SECS` when set to a positive number.
pub fn threshold_secs() -> i64 {
    std::env::var("CORTEX_STALL_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(STALL_SECS)
}

/// Whether the stored facts show a dead end for a task without a live driver.
pub fn stalled(db: &Connection, task: &str, now: i64, threshold: i64) -> CoreResult<bool> {
    let (state, _) = domain::task_tx(db, task)?;
    if !matches!(
        state,
        TaskState::Planning | TaskState::Executing | TaskState::Recovering
    ) {
        return Ok(false);
    }
    let open_question: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
        [task],
        |r| r.get(0),
    )?;
    if open_question {
        return Ok(false);
    }
    // Executing: the liveness verdict names a recorded wait (question, action, the
    // retry-limit hold) that already shows the owner who acts next.
    if state == TaskState::Executing
        && !matches!(
            liveness::verdict_at(db, task, now)?,
            liveness::Verdict::Violation(_)
        )
    {
        return Ok(false);
    }
    if super::automatic::held(db, task)? {
        return Ok(false);
    }
    Ok(liveness::idle_seconds(db, task, now)? > threshold)
}

/// Record the stall and apply the runtime's decision: the technical stop once per owner
/// input, then the delivery decision. Returns whether the runtime acted.
pub fn detect_tx(db: &Transaction<'_>, task: &str, now: i64, threshold: i64) -> CoreResult<bool> {
    if !stalled(db, task, now, threshold)? {
        return Ok(false);
    }
    let (state, revision) = domain::task_tx(db, task)?;
    if !replanning_ready(db, task, |_| false)? {
        return Ok(false);
    }
    let idle = liveness::idle_seconds(db, task, now)?;
    let stopped_before: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2
           AND json_extract(payload_json,'$.action')='technical_stop'
           AND id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=?1
             AND (e.type IN ('USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED')
               OR (e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0))",
        (task, STALL_EVENT),
        |r| r.get(0),
    )?;
    let graph = liveness::graph_state(db, task)?;
    let (stopped, refusal) = if stopped_before {
        (false, None)
    } else {
        db.execute_batch("SAVEPOINT stall_stop")?;
        match domain::stop_tx(db, task, STALL_REASON) {
            Ok(_) => {
                db.execute_batch("RELEASE stall_stop")?;
                (true, None)
            }
            Err(error) => {
                db.execute_batch("ROLLBACK TO stall_stop; RELEASE stall_stop")?;
                match error {
                    CoreError::Refused(code) => (false, Some(code)),
                    other => return Err(other),
                }
            }
        }
    };
    event_tx(
        db,
        task,
        STALL_EVENT,
        json!({"state":state.as_str(),"revision":revision,"idle_seconds":idle,
            "threshold_seconds":threshold,"graph":graph,
            "action":if stopped {"technical_stop"} else {"delivery_decision"},
            "technical_stop_refusal":refusal}),
    )?;
    if stopped {
        return Ok(true);
    }
    crate::scheduler::retry::stall_delivery_tx(
        db,
        task,
        "",
        "stall",
        json!({
            "revision":revision,"state":state,"idle_seconds":idle,"threshold_seconds":threshold,
            "graph":graph,"undelivered":unfinished(db, task, revision, None)?,
            "technical_stop_refusal":refusal
        }),
    )
}

/// One pass for a task without a live driver: the dependency decision that ended
/// without progress, then the general stall.
pub fn sweep_tx(db: &Transaction<'_>, task: &str, now: i64, threshold: i64) -> CoreResult<bool> {
    super::stale_questions::withdraw_stale_tx(db, task)?;
    let dependency = super::waits::dependency::no_progress_tx(db, task)?;
    Ok(detect_tx(db, task, now, threshold)? || dependency)
}

/// After the owner resumed a task: a decision that already ended without progress is
/// replanned or routed now, never restarted into the same loop.
pub fn on_resume_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    super::waits::dependency::no_progress_tx(db, task)
}
