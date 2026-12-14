//! A held plan waits for runtime-owned checkout settlement, not another model turn.
use super::{event_tx, CoreResult};
use crate::lifecycle::domain;
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

const HELD: &str = "PLAN_SUBMISSION_HELD";
const SETTLED: &str = "PLAN_SUBMISSION_WAIT_SETTLED";

fn latest(db: &Connection, task: &str) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type=? ORDER BY id DESC LIMIT 1",
            (task, HELD),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(id, raw)| Ok((id, serde_json::from_str(&raw)?)))
        .transpose()
}

fn pending(db: &Connection, task: &str) -> CoreResult<Option<i64>> {
    let Some((id, held)) = latest(db, task)? else {
        return Ok(None);
    };
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks t JOIN task_owners o ON o.task_id=t.task_id
         WHERE t.task_id=?1 AND t.state='PLANNING' AND t.revision=?2
           AND o.owner_ref=?3 AND o.epoch=?4
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=t.task_id
             AND e.actor='runtime' AND e.type=?5 AND e.id>?6
             AND json_extract(e.payload_json,'$.hold_event')=?6))",
        (
            task,
            held["revision"].as_i64(),
            held["owner"].as_str(),
            held["owner_epoch"].as_i64(),
            SETTLED,
            id,
        ),
        |r| r.get(0),
    )?;
    Ok(current.then_some(id))
}

pub(crate) fn pending_on(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(pending(db, task)?.is_some())
}

pub(super) fn record_tx(db: &Transaction<'_>, task: &str, held: &Value) -> CoreResult<()> {
    if held["state"] != "PLANNING" || !held["question_id"].is_null() {
        return Ok(());
    }
    let (owner, epoch): (String, i64) = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let evidence = json!({
        "revision":held["revision"],"owner":owner,"owner_epoch":epoch,
        "reason":held["reason"],"blocked_worktrees":held["blocked_worktrees"],
        "next_actor":"runtime","resume_condition":"assignment_copies_settled",
    });
    if pending_on(db, task)? && latest(db, task)?.is_some_and(|(_, prior)| prior == evidence) {
        return Ok(());
    }
    event_tx(db, task, HELD, evidence)?;
    Ok(())
}

/// Recheck the same held plan boundary. This reuses ordinary checkout disposition,
/// never applies a submitted plan or grants a command/copy any new authority.
/// The service waits without another coordinator prompt while this returns true.
pub fn recheck_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let Some(id) = pending(db, task)? else {
        return Ok(false);
    };
    let held = super::hold_submission_tx(db, task)?;
    if held.as_ref().is_some_and(|h| {
        h["state"] == "PLANNING"
            && h["question_id"].is_null()
            && h["reason"] != "assignment_work_lost"
    }) {
        return Ok(true);
    }
    let (state, revision) = domain::task_tx(db, task)?;
    event_tx(
        db,
        task,
        SETTLED,
        json!({
            "hold_event":id,"revision":revision,"state":state.as_str(),
            "reason":held.as_ref().map(|h| h["reason"].clone()).unwrap_or(json!("copies_settled")),
            // A recheck can discover lost accepted work. Preserve its ordinary
            // submission reply for the fresh coordinator capsule, rather than
            // reducing that negative result to a successful end of the wait.
            "submission_result":held,
        }),
    )?;
    Ok(false)
}
