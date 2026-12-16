//! Report-driven coordinator turns during execution.
use super::{automatic, domain, steering};
use crate::{CoreResult, TaskState};
use rusqlite::Connection;
use serde_json::{json, Value};

const PAGE: usize = 16;
pub const CHANNEL_EVENT: &str = "WORKER_RESULTS_CHANNEL";
pub const SETTLED_EVENT: &str = "WORKER_RESULTS_TURN_SETTLED";

pub struct Batch {
    pub after: i64,
    pub through: i64,
    pub plan_digest: String,
    pub reports: Vec<Value>,
}

pub fn source(through: i64) -> String {
    format!("worker-results:{through}")
}

pub fn pending(db: &Connection, task: &str, revision: i64) -> CoreResult<Option<Batch>> {
    if domain::task_tx(db, task)? != (TaskState::Executing, revision)
        || automatic::held(db, task)?
        || domain::coordinator_stop_pending(db, task)?
        || !steering::pending(db, task)?.is_empty()
    {
        return Ok(None);
    }
    let active: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?
            AND stage IN ('execution','outcome_review') AND status='running')",
        (task, revision),
        |row| row.get(0),
    )?;
    if !active {
        return Ok(None);
    }
    let after: i64 = db.query_row(
        "SELECT coalesce(max(json_extract(payload_json,'$.through')),0)
           FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
             AND json_extract(payload_json,'$.revision')=?",
        (task, SETTLED_EVENT, revision),
        |row| row.get(0),
    )?;
    // A confirmed Continue also delivered every report in its delta. A
    // bounded full snapshot may have omitted reports, so never infer their
    // delivery from a full snapshot's upper bound alone.
    let events = db
        .prepare(
            "SELECT e.id,n.node_id,n.assignment_ref,json_extract(e.payload_json,'$.result.report_ref'),e.type
               FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
                 AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
              WHERE e.task_id=?1 AND e.id>?2 AND e.actor='runtime'
                AND e.type IN ('WORKER_COMPLETED','WORKER_FAILED')
                AND json_type(e.payload_json,'$.result.report_ref')='text'
                AND n.revision=?3 AND n.stage IN ('execution','outcome_review')
                AND NOT EXISTS(SELECT 1 FROM runtime_events d
                    WHERE d.task_id=e.task_id AND d.type=?5 AND d.actor='runtime'
                      AND json_extract(d.payload_json,'$.reports_after')<e.id
                      AND json_extract(d.payload_json,'$.through')>=e.id)
              ORDER BY e.id LIMIT ?4",
        )?
        .query_map((task, after, revision, PAGE as i64, crate::coordinator_delta::CONFIRMED), |row| {
            let event: i64 = row.get(0)?;
            Ok((event, json!({
                "event":event,
                "node":row.get::<_, String>(1)?, "assignment_ref":row.get::<_, String>(2)?,
                "report_ref":row.get::<_, String>(3)?,
                "status":if row.get::<_, String>(4)? == "WORKER_COMPLETED" {"completed"} else {"failed"},
            })))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let Some((through, _)) = events.last() else {
        return Ok(None);
    };
    let plan: String = db.query_row(
        "SELECT coalesce(plan_json,'{}') FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    Ok(Some(Batch {
        after,
        through: *through,
        plan_digest: crate::digest(plan.as_bytes()),
        reports: events.into_iter().map(|(_, report)| report).collect(),
    }))
}

pub(crate) fn current_events(
    db: &Connection,
    task: &str,
    revision: i64,
    after: i64,
    through: i64,
) -> CoreResult<Option<Vec<i64>>> {
    let Some(batch) = pending(db, task, revision)?.filter(|batch| batch.after == after) else {
        return Ok(None);
    };
    let events: Vec<_> = batch
        .reports
        .iter()
        .filter_map(|entry| entry["event"].as_i64())
        .take_while(|id| *id <= through)
        .collect();
    Ok((events.last() == Some(&through)).then_some(events))
}

/// Bind a plan amendment to this channel's delivered report range.
pub(crate) fn amend_source(
    db: &Connection,
    task: &str,
    channel: &str,
    proposed: &str,
) -> CoreResult<bool> {
    let Some(through) = proposed
        .strip_prefix("worker-results:")
        .and_then(|id| id.parse::<i64>().ok())
    else {
        return Ok(false);
    };
    if source(through) != proposed {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_tasks t USING(task_id)
          WHERE e.task_id=? AND e.type=? AND e.actor='runtime' AND t.state='EXECUTING'
            AND json_extract(e.payload_json,'$.channel_id')=? AND json_extract(e.payload_json,'$.revision')=t.revision
            AND json_extract(e.payload_json,'$.through')=?)",
        (task, CHANNEL_EVENT, channel, through),
        |row| row.get(0),
    )? && steering::pending(db, task)?.is_empty() && !automatic::held(db, task)?)
}
