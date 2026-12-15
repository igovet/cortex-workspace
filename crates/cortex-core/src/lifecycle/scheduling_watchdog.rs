//! The per-task scheduling watchdog: the store facts behind the runtime's last look at a
//! task that nothing is moving. `liveness` recovers an active task whose process holds no
//! driver; this module also covers a task whose driver is installed but missed its wake
//! (it waits on nothing the store names, runs no turn and no command). The caller decides
//! what is live in its process (driver, turn, command, verification); everything here is
//! read from the store, so a restarted service repeats nothing it already recorded.
//!
//! When the stored facts show no registered wait (an open owner question, an owner action
//! or decision, an active worker wait, an external wait, a write-conflict wait, a completed
//! copy waiting for a named holder of its files, a runtime hold or blocker), or an owner message is still unhandled whatever else the task waits
//! on, and the task recorded nothing for [`IDLE_SECS`], the runtime re-runs
//! its existing scheduling decision for the task and records [`EVENT`]. Repeats without
//! progress in between are spaced by a doubling gap up to [`MAX_GAP_SECS`].
use super::{domain, event_tx, liveness, obstacles};
use crate::{CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

/// The event recorded each time the watchdog re-runs a task's scheduling decision.
pub const EVENT: &str = "TASK_SCHEDULING_WATCHDOG";
pub const STALE_WAIT_EVENT: &str = "TASK_SCHEDULING_WAIT_STALE";
const WAIT_RECHECK_SECS: i64 = 30;
/// Seconds without any recorded progress before an unmoving task is looked at.
pub const IDLE_SECS: i64 = 180;
/// The longest gap between two firings for the same task without progress in between.
pub const MAX_GAP_SECS: i64 = 30 * 60;
/// Events that are the watchdog's own action, never progress of the task.
const OWN: &str = "'TASK_SCHEDULING_WATCHDOG','TASK_SCHEDULING_WAIT_STALE','NATIVE_TASK_CONTINUED'";
/// Worker wait statuses that name who wakes them (the runtime resumes a `ready` or
/// `resuming` wait itself, so those are work owed, not a wait).
const WAITING: &[&str] = &["open", "checkpoint", "watching"];

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    /// Not a covered state, or a registered wait or owner question names the waker.
    Quiet(&'static str),
    /// The task may still move by itself; look again in this many seconds.
    NotBefore(i64),
    /// Re-run the scheduling decision now; this is firing number `attempt`.
    Due {
        attempt: i64,
        idle: i64,
        state: TaskState,
    },
}

/// The gap that must pass after firing number `attempts` before the next one.
pub fn gap_after(attempts: i64) -> i64 {
    (IDLE_SECS << attempts.clamp(0, 10)).min(MAX_GAP_SECS)
}

fn newest(db: &Connection, task: &str, own: bool) -> CoreResult<Option<(i64, i64)>> {
    let sql = format!(
        "SELECT id,CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events
         WHERE task_id=? AND {} ORDER BY id DESC LIMIT 1",
        if own {
            format!("type='{EVENT}'")
        } else {
            format!("type NOT IN ({OWN})")
        }
    );
    Ok(db
        .query_row(&sql, [task], |r| Ok((r.get(0)?, r.get(1)?)))
        .ok())
}

/// The latest open driver's write notice. A notice proves the start of a wait;
/// only admission can confirm whether its holder is still blocking the step.
pub(crate) fn write_wait(db: &Connection, task: &str) -> CoreResult<Option<(i64, i64, Value)>> {
    let notice: Option<(i64, i64, String)> = db.query_row(
        "SELECT id,CAST(strftime('%s',created_at) AS INTEGER),payload_json
         FROM runtime_events WHERE task_id=?1 AND type='NATIVE_WRITE_CONFLICT_WAITING'
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
             ('PLAN_ACCEPTED','USER_STEERING','USER_ANSWER_RECEIVED','ASSIGNMENT_CREATED','NATIVE_WRITE_CONFLICT_WAIT_ENDED')),0)
         ORDER BY id DESC LIMIT 1",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    notice
        .map(|(id, at, payload)| Ok((id, at, serde_json::from_str(&payload)?)))
        .transpose()
}

pub(crate) fn same_write_holder(a: &Value, b: &Value) -> bool {
    [
        "node",
        "holder_task",
        "holder_node",
        "holder_assignment",
        "reason",
        "paths",
        "access_request",
        "sprint_settlement",
    ]
    .iter()
    .all(|key| a[*key] == b[*key])
}

fn monitored_wait(db: &Connection, task: &str) -> CoreResult<Option<(i64, i64, Value)>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(
        state,
        TaskState::Executing | TaskState::Reviewing | TaskState::Verifying
    ) {
        return Ok(None);
    }
    if let Some((id, at, notice)) = write_wait(db, task)? {
        if let Some(current) = super::admission::write_blocker_tx(db, task)?
            .filter(|current| same_write_holder(&notice, current))
        {
            return Ok(Some((
                id,
                at,
                json!({"kind": "write_lease", "blocker": current}),
            )));
        }
    }
    if state == TaskState::Executing {
        if let Some(wait) = super::waits::dependency::without_executor(db, task, revision)? {
            if let Some(id) = wait["event_id"].as_i64() {
                let at = db.query_row(
                    "SELECT CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events WHERE id=?",
                    [id],
                    |r| r.get(0),
                )?;
                return Ok(Some((
                    id,
                    at,
                    json!({"kind": "dependency", "blocker": {
                        "node": wait["node_id"], "producer": wait["producer"],
                        "producer_status": wait["producer_status"], "wait_id": wait["wait_id"],
                    }}),
                )));
            }
        }
    }
    Ok(None)
}

pub(crate) fn stale_wait(db: &Connection, task: &str, now: i64) -> CoreResult<Option<Value>> {
    let Some((id, at, mut wait)) = monitored_wait(db, task)? else {
        return Ok(None);
    };
    let age = now.saturating_sub(at);
    if age < IDLE_SECS {
        return Ok(None);
    }
    wait["next_step"] = json!(if wait["kind"] == "write_lease" {
        "Continue independent work. The runtime rechecks write availability after the holder releases its reservation."
    } else {
        "Identify a producer or a check of the current state. The dependent step requires an accepted result."
    });
    wait["source_event"] = json!(id);
    wait["wait_seconds"] = json!(age);
    Ok(Some(wait))
}

/// When to recheck a blocker that has not released. A report is advisory and
/// does not contend with the driver's ordinary admission and dependency decisions.
pub fn wait_recheck(db: &Connection, task: &str, now: i64) -> CoreResult<(Option<i64>, bool)> {
    let Some((id, at, _)) = monitored_wait(db, task)? else {
        return Ok((None, false));
    };
    let remaining = at.saturating_add(IDLE_SECS).saturating_sub(now);
    let reported: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
           AND json_extract(payload_json,'$.source_event')=?)",
        (task, STALE_WAIT_EVENT, id),
        |r| r.get(0),
    )?;
    Ok((
        Some(if remaining > 0 {
            remaining.min(WAIT_RECHECK_SECS)
        } else {
            WAIT_RECHECK_SECS
        }),
        remaining <= 0 && !reported,
    ))
}

pub fn record_wait_tx(db: &Transaction<'_>, task: &str, now: i64) -> CoreResult<()> {
    if wait_recheck(db, task, now)?.1 {
        if let Some(wait) = stale_wait(db, task, now)? {
            event_tx(db, task, STALE_WAIT_EVENT, wait)?;
        }
    }
    Ok(())
}

/// The registered wait that keeps the task quiet, if any.
pub fn registered_wait(db: &Connection, task: &str) -> CoreResult<Option<&'static str>> {
    let blocker: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if blocker.as_deref().is_some_and(|b| !b.is_empty()) {
        return Ok(Some("runtime_blocker"));
    }
    if super::automatic::held(db, task)? {
        return Ok(Some("runtime_hold"));
    }
    // During execution an unhandled owner message is input the runtime owes a steering
    // turn for: no parked node, worker wait or owner question makes the task wait while
    // it has reached no coordinator turn.
    if domain::task_tx(db, task)?.0 == TaskState::Executing && super::steering::unhandled(db, task)?
    {
        return Ok(None);
    }
    let open_question: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
        [task],
        |r| r.get(0),
    )?;
    if open_question {
        return Ok(Some("owner_question"));
    }
    if !obstacles::open_actions(db, task)?.is_empty()
        || !obstacles::open_decisions(db, task)?.is_empty()
    {
        return Ok(Some("owner_action"));
    }
    if !obstacles::open_waits(db, task)?.is_empty() {
        return Ok(Some("external_wait"));
    }
    if super::waits::projection_tx(db, task)?
        .iter()
        .any(|w| WAITING.contains(&w["status"].as_str().unwrap_or("")))
    {
        return Ok(Some("worker_wait"));
    }
    if let Some((_, _, notice)) = write_wait(db, task)? {
        if super::admission::write_blocker_tx(db, task)?
            .is_some_and(|current| same_write_holder(&notice, &current))
        {
            return Ok(Some("write_lease"));
        }
    }
    // A completed copy whose files wait for a named, still-active holder: the holder's
    // release wakes the driver, which retries the transfer.
    if crate::workspace::worktrees::assignments::busy_transfer::named_wait(db, task)?.is_some() {
        return Ok(Some("integration_wait"));
    }
    Ok(None)
}

fn released_dependency(db: &Connection, task: &str) -> CoreResult<bool> {
    let source: Option<i64> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.source_event') FROM runtime_events
         WHERE task_id=?1 AND type=?2 AND json_extract(payload_json,'$.kind')='dependency'
         ORDER BY id DESC LIMIT 1",
            (task, STALE_WAIT_EVENT),
            |row| row.get(0),
        )
        .optional()?;
    match source {
        Some(id) => super::waits::dependency::ready_after_report(db, task, id),
        None => Ok(false),
    }
}

/// Whether the task is due for the watchdog, from stored facts only.
pub fn check(db: &Connection, task: &str, now: i64) -> CoreResult<Check> {
    let (state, _) = domain::task_tx(db, task)?;
    if !matches!(
        state,
        TaskState::Planning | TaskState::Executing | TaskState::Reviewing | TaskState::Verifying
    ) {
        return Ok(Check::Quiet("state"));
    }
    // Planning for a sprint is run by the sprint loop.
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
        return Ok(Check::Quiet("sprint_planning"));
    }
    if let Some(wait) = registered_wait(db, task)? {
        return Ok(Check::Quiet(wait));
    }
    let Some((progress_id, progress_at)) = newest(db, task, false)? else {
        return Ok(Check::Quiet("no_events"));
    };
    let idle = (now - progress_at).max(0);
    // A driver may have missed the holder's release. Do not spend the ordinary
    // idle grace once the admission read confirms the retained notice is obsolete.
    let changed_write_holder = if let Some((_, _, notice)) = write_wait(db, task)? {
        super::admission::write_blocker_tx(db, task)?
            .is_none_or(|current| !same_write_holder(&notice, &current))
    } else {
        false
    };
    let released_dependency =
        idle < IDLE_SECS && state == TaskState::Executing && released_dependency(db, task)?;
    if idle < IDLE_SECS && !changed_write_holder && !released_dependency {
        return Ok(Check::NotBefore(IDLE_SECS - idle));
    }
    let attempts: i64 = db.query_row(
        &format!("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='{EVENT}' AND id>?"),
        (task, progress_id),
        |r| r.get(0),
    )?;
    if attempts > 0 {
        if let Some((_, last)) = newest(db, task, true)? {
            let wait = last + gap_after(attempts) - now;
            if wait > 0 {
                return Ok(Check::NotBefore(wait));
            }
        }
    }
    Ok(Check::Due {
        attempt: attempts + 1,
        idle,
        state,
    })
}

/// Records one firing when it is still due under the writer: the action the runtime
/// takes, whether a driver was installed, the attempt and the compact graph state.
/// `None` when the task moved on or the firing is not due.
pub fn record_tx(
    db: &Transaction<'_>,
    task: &str,
    now: i64,
    action: &str,
    driven: bool,
) -> CoreResult<Option<Value>> {
    let Check::Due {
        attempt,
        idle,
        state,
    } = check(db, task, now)?
    else {
        return Ok(None);
    };
    let payload = json!({
        "action": action,
        "driven": driven,
        "attempt": attempt,
        "idle_seconds": idle,
        "state": state.as_str(),
        "graph": liveness::graph_state(db, task)?,
        "next_gap_seconds": gap_after(attempt),
    });
    event_tx(db, task, EVENT, payload.clone())?;
    Ok(Some(payload))
}

/// The event recorded each time the runtime continues an interrupted turn by itself.
pub const INTERRUPTION_EVENT: &str = "TASK_INTERRUPTION_CONTINUED";
/// Seconds an interrupted task rests before the runtime continues it, so a driver, a
/// continuation or an exit recheck that is about to act acts first.
pub const INTERRUPTION_GRACE_SECS: i64 = 20;
/// Continuations of interruptions within this window that count as repeats.
pub const INTERRUPTION_WINDOW_SECS: i64 = 30 * 60;
/// From this many continuations within the window the runtime takes the next rung of
/// the strategy ladder (replan, then an escalated or fallback route) instead.
pub const INTERRUPTION_REPEATS: i64 = 3;
/// The stop reason of an interruption that keeps repeating.
pub const REPEATED_REASON: &str = "turn_interrupted_repeatedly";

#[derive(Debug, PartialEq, Eq)]
pub enum Interruption {
    /// Not an interrupted turn the runtime continues (another owner acts, or a
    /// continuation, an owner pause, an owner question or action, or a live process).
    None,
    /// Interrupted; continue after this many seconds of grace.
    NotBefore(i64),
    /// Continue through the ordinary retry path from the recorded state.
    Continue { reason: String, repeats: i64 },
    /// Interrupted again and again: the next rung of the strategy ladder.
    Escalate { reason: String, repeats: i64 },
}

/// Whether the task is an interrupted turn waiting for nobody: RECOVERING with no owed
/// continuation, no runtime hold or owner pause, no open owner question or action and
/// every owned process settled. Only an explicit owner Stop/Pause (a paused state or a
/// paused continuation) or a real owner question leaves such a task waiting.
pub fn interruption(db: &Connection, task: &str, now: i64) -> CoreResult<Interruption> {
    let (state, _) = domain::task_tx(db, task)?;
    if state != TaskState::Recovering
        || super::automatic::held(db, task)?
        || super::automatic::owed(db, task)?.is_some()
    {
        return Ok(Interruption::None);
    }
    let (blocker, open_question, unsettled): (Option<String>, bool, bool) = db.query_row(
        "SELECT blocker,
           EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open'),
           EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND status!='terminated')
             OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=?1 AND state!='released')
         FROM runtime_tasks WHERE task_id=?1",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if open_question || unsettled || !obstacles::open_actions(db, task)?.is_empty() {
        return Ok(Interruption::None);
    }
    let idle = liveness::idle_seconds(db, task, now)?;
    if idle < INTERRUPTION_GRACE_SECS {
        return Ok(Interruption::NotBefore(INTERRUPTION_GRACE_SECS - idle));
    }
    let repeats: i64 = db.query_row(
        &format!(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='{INTERRUPTION_EVENT}'
             AND CAST(strftime('%s',created_at) AS INTEGER)>=?"
        ),
        (task, now - INTERRUPTION_WINDOW_SECS),
        |r| r.get(0),
    )?;
    let reason = blocker
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "turn_interrupted".to_owned());
    Ok(if repeats >= INTERRUPTION_REPEATS {
        Interruption::Escalate { reason, repeats }
    } else {
        Interruption::Continue { reason, repeats }
    })
}

/// Records the runtime's own continuation of an interrupted turn when it is still due
/// under the writer, the same transition as the owner's Continue (`retry`): effects whose
/// outcome stayed unknown are recorded as settled-unknown (never as success; the next
/// coordinator re-verifies them) and the turn boundary is recorded (`TURN_INTERRUPTED`).
/// A repeated interruption instead takes the next rung of the strategy ladder through the
/// ordinary stop ([`REPEATED_REASON`]), which owes a coordinator continuation.
/// Returns the recorded payload (`action` is `continue` or `escalate`).
pub fn continue_interruption_tx(
    db: &Transaction<'_>,
    task: &str,
    now: i64,
) -> CoreResult<Option<Value>> {
    let (action, reason, repeats) = match interruption(db, task, now)? {
        Interruption::Continue { reason, repeats } => ("continue", reason, repeats),
        Interruption::Escalate { reason, repeats } => ("escalate", reason, repeats),
        _ => return Ok(None),
    };
    let acknowledged = if action == "continue" {
        db.execute(
            "UPDATE runtime_requests SET result_json=json_set(CASE WHEN json_valid(result_json) THEN result_json ELSE '{}' END,
                '$.settled',1,'$.outcome_unknown',1,'$.settled_by','runtime_continue','$.settled_at',?)
             WHERE task_id=? AND operation IN ('outside_command','outside_write','command_run','project_write','project_edit','project_mkdir','project_delete','project_skill_link','draft_write','external_call')
             AND json_extract(result_json,'$.complete') IS NOT 1 AND json_extract(result_json,'$.status') IS NOT 'complete' AND json_extract(result_json,'$.settled') IS NOT 1",
            (crate::now(), task),
        )?
    } else {
        0
    };
    let payload = json!({
        "action": action,
        "reason": reason,
        "repeats": repeats + 1,
        "window_seconds": INTERRUPTION_WINDOW_SECS,
        "acknowledged_unknown_effects": acknowledged,
    });
    event_tx(db, task, INTERRUPTION_EVENT, payload.clone())?;
    if action == "continue" {
        domain::interrupt_tx(db, task)?;
    } else {
        domain::stop_tx(db, task, REPEATED_REASON)?;
    }
    Ok(Some(payload))
}
