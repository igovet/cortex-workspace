//! A runtime-raised owner question (`runtime:infra:` dedup keys: a worker node's
//! persistent infrastructure failure, a stalled step, a dependency decision without
//! progress) describes a condition of one plan revision and one node. It is withdrawn
//! by the runtime, never left open as a dead question, once that revision is
//! superseded, its node left the current plan, or the condition cleared (the node
//! completed; for a task-wide stall, the task made progress).
use super::{domain, event_tx};
use crate::{
    scheduler::retry::{node_base, INFRASTRUCTURE_QUESTION_PREFIX},
    CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

pub const WITHDRAWN_EVENT: &str = "RUNTIME_QUESTION_WITHDRAWN";

/// Withdraws this task's stale open runtime questions; returns how many.
pub fn withdraw_stale_tx(db: &Connection, task: &str) -> CoreResult<usize> {
    let open = db
        .prepare(
            "SELECT id FROM pending_questions WHERE task_id=?2 AND status='open'
             AND substr(dedup_key,1,length(?1))=?1 ORDER BY rowid",
        )
        .and_then(|mut s| {
            s.query_map((INFRASTRUCTURE_QUESTION_PREFIX, task), |r| {
                r.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()
        })?;
    if open.is_empty() {
        return Ok(0);
    }
    let (state, current) = domain::task_tx(db, task)?;
    if state.terminal() || matches!(state, TaskState::Paused) {
        return Ok(0);
    }
    let mut withdrawn = 0;
    for id in open {
        let opening: Option<(i64, String)> = db
            .query_row(
                "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='USER_QUESTION_REQUESTED'
                 AND json_extract(payload_json,'$.question_id')=? ORDER BY id DESC LIMIT 1",
                (task, &id),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((event, raw)) = opening else {
            continue;
        };
        let payload: Value = serde_json::from_str(&raw)?;
        let Some(reason) = stale_reason(db, task, current, event, &payload)? else {
            continue;
        };
        let changed = db.execute(
            "UPDATE pending_questions SET status='superseded',answered_at=? WHERE task_id=? AND id=? AND status='open'",
            (crate::now(), task, &id),
        )?;
        if changed == 1 {
            event_tx(
                db,
                task,
                WITHDRAWN_EVENT,
                json!({"question_id":id,"reason":reason,"revision":current,
                    "question_revision":payload["revision"],"node":payload["runtime_infra"]["node"]}),
            )?;
            withdrawn += 1;
        }
    }
    Ok(withdrawn)
}

fn stale_reason(
    db: &Connection,
    task: &str,
    current: i64,
    opening: i64,
    payload: &Value,
) -> CoreResult<Option<&'static str>> {
    if payload["revision"].as_i64().is_some_and(|r| r < current) {
        return Ok(Some("plan_superseded"));
    }
    let node = payload["runtime_infra"]["node"].as_str().unwrap_or("");
    if node.is_empty() {
        let progressed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='TASK_PROGRESS' AND id>?)",
            (task, opening),
            |r| r.get(0),
        )?;
        return Ok(progressed.then_some("condition_cleared"));
    }
    let nodes = db
        .prepare("SELECT node_id,status FROM runtime_nodes WHERE task_id=? AND revision=? AND stage='execution'")?
        .query_map((task, current), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mine: Vec<_> = nodes.iter().filter(|(n, _)| node_base(n) == node).collect();
    if mine.is_empty() {
        return Ok(Some("node_not_in_plan"));
    }
    Ok(mine
        .iter()
        .all(|(_, s)| s == "completed")
        .then_some("condition_cleared"))
}

/// Every task of the store (a service start: questions left open by an earlier run
/// or revision). Returns how many were withdrawn.
pub fn withdraw_stale_all_tx(db: &Connection) -> CoreResult<usize> {
    let tasks = db
        .prepare(
            "SELECT DISTINCT task_id FROM pending_questions WHERE status='open'
             AND substr(dedup_key,1,length(?1))=?1",
        )
        .and_then(|mut s| {
            s.query_map([INFRASTRUCTURE_QUESTION_PREFIX], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })?;
    let mut n = 0;
    for task in tasks {
        n += withdraw_stale_tx(db, &task)?;
    }
    Ok(n)
}
