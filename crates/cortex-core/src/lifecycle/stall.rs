//! The stall invariant: a PLANNING, EXECUTING or RECOVERING task always has a next
//! action (a live driver or turn, a scheduled recovery, a recorded wait with a waker) or
//! an owner-visible question. `liveness` finds an active task with no live attempt and
//! recovers it; this module is the last guard behind it: a task that, with no live
//! driver in its process, records nothing for the threshold and shows the owner no open
//! question is a dead end, never a wait. It records `STALL_DETECTED` and asks the owner
//! the runtime's own fixed-option question (Retry now, Replan, Pause, Close as is).
//! The caller decides whether the task has a live driver in this process.
use super::{domain, event_tx, liveness};
use crate::{CoreResult, TaskState};
use rusqlite::{Connection, Transaction};
use serde_json::json;

/// Seconds without any recorded event before a task with no driver, no recorded wait
/// and no open question is stalled.
pub const STALL_SECS: i64 = 10 * 60;
pub const STALL_EVENT: &str = "STALL_DETECTED";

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

/// Record the stall and ask the owner. Returns whether a question was opened.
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
    event_tx(
        db,
        task,
        STALL_EVENT,
        json!({"state":state.as_str(),"revision":revision,"idle_seconds":idle,
            "threshold_seconds":threshold,"graph":liveness::graph_state(db, task)?}),
    )?;
    crate::scheduler::retry::ask_owner_stall_tx(db, task, "", "stall")
}

/// One pass for a task without a live driver: the dependency decision that ended
/// without progress, then the general stall.
pub fn sweep_tx(db: &Transaction<'_>, task: &str, now: i64, threshold: i64) -> CoreResult<bool> {
    super::stale_questions::withdraw_stale_tx(db, task)?;
    let dependency = super::waits::dependency::no_progress_tx(db, task)?;
    Ok(detect_tx(db, task, now, threshold)? || dependency)
}

/// After the owner resumed a task: a decision that already ended without progress is
/// replanned or asked about now, never restarted into the same loop.
pub fn on_resume_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    super::waits::dependency::no_progress_tx(db, task)
}
