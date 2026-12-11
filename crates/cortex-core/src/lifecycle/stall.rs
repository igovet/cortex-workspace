//! The stall invariant: a PLANNING, EXECUTING or RECOVERING task always has a next
//! action (a live driver or turn, a scheduled recovery, a recorded wait with a waker) or
//! an owner-visible question. `liveness` finds an active task with no live attempt and
//! recovers it; this module is the last guard behind it: a task that, with no live
//! driver in its process, records nothing for the threshold and shows the owner no open
//! question is a dead end, never a wait. It records `STALL_DETECTED` and tries the
//! runtime's next strategy: once per owner input it hands the task to the ordinary
//! technical stop (`task_stalled`, the strategy ladder and a fresh continuation). A
//! stall that recurs after that is paused by the runtime itself with its report
//! (`retry::stall_pause_tx`); the owner is never asked. The caller decides whether the
//! task has a live driver in this process.
use super::{domain, event_tx, liveness};
use crate::{CoreResult, TaskState};
use rusqlite::{Connection, Transaction};
use serde_json::json;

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
        && !matches!(liveness::verdict(db, task)?, liveness::Verdict::Violation(_))
    {
        return Ok(false);
    }
    if super::automatic::held(db, task)? {
        return Ok(false);
    }
    Ok(liveness::idle_seconds(db, task, now)? > threshold)
}

/// Record the stall and apply the runtime's decision: the technical stop once per owner
/// input, then its own pause. Returns whether the task was stopped or paused.
pub fn detect_tx(
    db: &Transaction<'_>,
    task: &str,
    now: i64,
    threshold: i64,
) -> CoreResult<bool> {
    if !stalled(db, task, now, threshold)? {
        return Ok(false);
    }
    let (state, revision) = domain::task_tx(db, task)?;
    let idle = liveness::idle_seconds(db, task, now)?;
    // The runtime's next strategy, once per owner input: the ordinary technical stop.
    let stopped_before: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2
           AND json_extract(payload_json,'$.action')='technical_stop'
           AND id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=?1
             AND (e.type IN ('USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED')
               OR (e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0))",
        (task, STALL_EVENT),
        |r| r.get(0),
    )?;
    let mut stopped = false;
    if !stopped_before {
        db.execute_batch("SAVEPOINT stall_stop")?;
        match domain::stop_tx(db, task, STALL_REASON) {
            Ok(_) => {
                db.execute_batch("RELEASE stall_stop")?;
                stopped = true;
            }
            Err(_) => db.execute_batch("ROLLBACK TO stall_stop; RELEASE stall_stop")?,
        }
    }
    event_tx(
        db,
        task,
        STALL_EVENT,
        json!({"state":state.as_str(),"revision":revision,"idle_seconds":idle,
            "threshold_seconds":threshold,"graph":liveness::graph_state(db, task)?,
            "action":if stopped {"technical_stop"} else {"runtime_pause"}}),
    )?;
    if stopped {
        return Ok(true);
    }
    crate::scheduler::retry::stall_pause_tx(db, task, "", "stall")
}

/// One pass for a task without a live driver: the dependency decision that ended
/// without progress, then the general stall.
pub fn sweep_tx(db: &Transaction<'_>, task: &str, now: i64, threshold: i64) -> CoreResult<bool> {
    super::stale_questions::withdraw_stale_tx(db, task)?;
    let dependency = super::waits::dependency::no_progress_tx(db, task)?;
    Ok(detect_tx(db, task, now, threshold)? || dependency)
}

/// After the owner resumed a task: a decision that already ended without progress is
/// replanned or paused now, never restarted into the same loop.
pub fn on_resume_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    super::waits::dependency::no_progress_tx(db, task)
}
