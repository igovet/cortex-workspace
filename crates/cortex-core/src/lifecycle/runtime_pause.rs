//! The runtime's own pause after its strategies ran out. Process matters (a loop the
//! strategy ladder could not break, a persistent infrastructure failure, a stall, a
//! dependency decision without progress, a replan limit) are never put to the owner
//! as a question. The runtime first tries its next strategy through the existing
//! transitions (the ladder's repair, stronger route, consultation and reassignment
//! rungs, a replan of the step, the technical consultation, the bounded
//! infrastructure wait); only when a bounded series of those is exhausted does it
//! pause the task itself with a recorded report:
//!
//! - [`EVENT`] (`TASK_PAUSED_BY_RUNTIME`) records the situation, the blocker, the node,
//!   what was tried, what stays blocked and the evidence it rests on;
//! - a runtime notice (`workspace_runtime_notice`) in the task's conversation says the
//!   same in plain words;
//! - the task moves to `PAUSED` through the same record an owner pause writes
//!   (`OWNER_TASK_PAUSED` with initiator `runtime` and `runtimePause`), so open waits
//!   are kept and the owner's Resume restores exactly the saved state.
//!
//! The owner continues it by Resume or by sending a message (a message resumes a
//! paused task and is delivered as steering). Either starts every loop window afresh
//! (`loop_guard::window_start`), so the runtime gets a new bounded round. Nothing is
//! paused silently and nothing loops without a bound.
use super::{domain, event_tx};
use crate::{CoreResult, TaskState};
use rusqlite::Transaction;
use serde_json::{json, Value};

/// The runtime's pause report.
pub const EVENT: &str = "TASK_PAUSED_BY_RUNTIME";
/// The conversation update kind of the runtime's notice.
pub const NOTICE: &str = "workspace_runtime_notice";
/// The SQL condition (on an event aliased `e`) of an owner Resume of a runtime pause:
/// owner input that renews every runtime budget counted "since the owner's last input".
pub const RESUMED_SQL: &str =
    "(e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL)";

/// What the runtime tried and why it stops trying.
#[derive(Debug, Clone)]
pub struct Report {
    /// The situation, a stable code (`loop_exhausted`, `worker_infrastructure`,
    /// `stall`, `dependency_no_progress`, `consultation_no_plan`, ...).
    pub situation: String,
    /// The recorded blocker or stop reason.
    pub reason: String,
    /// The node it is about, empty for the whole task.
    pub node: String,
    /// What the runtime tried, in order, in plain words.
    pub tried: Vec<String>,
    /// What stays blocked, in plain words.
    pub blocked: String,
    /// The recorded facts the decision rests on.
    pub evidence: Value,
}

/// The newest event id of an owner Resume of a runtime pause, 0 when none.
pub fn last_resume(db: &rusqlite::Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        &format!(
            "SELECT coalesce(max(e.id),0) FROM runtime_events e WHERE e.task_id=? AND {RESUMED_SQL}"
        ),
        [task],
        |r| r.get(0),
    )?)
}

fn message(name: &str, report: &Report, ru: bool) -> String {
    let tried: Vec<&str> = report.tried.iter().map(String::as_str).collect();
    let tried = if tried.is_empty() {
        String::new()
    } else if ru {
        format!(" Что уже испробовано: {}.", tried.join("; "))
    } else {
        format!(" What was tried: {}.", tried.join("; "))
    };
    let node = if report.node.is_empty() {
        String::new()
    } else if ru {
        format!(" (шаг «{}»)", report.node)
    } else {
        format!(" (step \"{}\")", report.node)
    };
    if ru {
        format!(
            "Cortex сам приостановил задачу «{name}»{node}: {}.{tried} Автоматические попытки исчерпаны, дальше ничего не запускается. Чтобы продолжить, отправьте сообщение с новыми сведениями или указанием, или нажмите «Продолжить»: Cortex начнёт новый круг попыток.",
            report.blocked
        )
    } else {
        format!(
            "Cortex paused the task \"{name}\" itself{node}: {}.{tried} Its automatic attempts are used up, so nothing more runs on its own. To continue, send a message with new information or direction, or press Resume and Cortex starts a fresh round of attempts.",
            report.blocked
        )
    }
}

/// Pause `task` with `report`. Does nothing (returns `None`) for a terminal or an
/// already paused task. Records [`EVENT`], the conversation notice and the pause;
/// returns the report's event id.
pub fn pause_tx(db: &Transaction<'_>, task: &str, report: Report) -> CoreResult<Option<i64>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state.terminal() || state == TaskState::Paused {
        return Ok(None);
    }
    let ru = domain::task_language_tx(db, task)? == "ru";
    let name = super::automatic::task_name(db, task)?;
    let text = message(&name, &report, ru);
    let id = event_tx(
        db,
        task,
        EVENT,
        json!({"situation":report.situation,"reason":report.reason,"node":report.node,
            "state":state.as_str(),"revision":revision,"tried":report.tried,
            "blocked":report.blocked,"evidence":report.evidence,"message":text,
            "decided_by":"runtime","resume":["owner_resume","owner_message"]}),
    )?;
    crate::workspace::record_conversation_update_tx(
        db,
        task,
        &json!({"sessionUpdate":NOTICE,"noticeEventId":id.to_string(),"text":text}),
        &crate::now(),
    )?;
    let blocker =
        domain::pause_record_tx(db, task, state, domain::PauseInitiator::Runtime, Some(id))?;
    domain::apply_tx(
        db,
        task,
        super::transition::task::Command::Pause,
        blocker.as_deref(),
    )?;
    Ok(Some(id))
}
