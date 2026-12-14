//! Copies the runtime settles itself instead of asking the owner.
//!
//! A completed copy whose accepted result could not be transferred only because its
//! destination was busy (live sibling workers, an earlier unreleased member of the same
//! sprint batch, another task's writer, review or integration) keeps its transfer
//! required by a runtime record ([`KEPT`]). The plan is judged without a disposition
//! question; work that depends on the copy, or overlaps its scope, waits for the
//! transfer, which runs on the next execution pass once the destination is free. A
//! later real refusal (conflict, unknown edit, refused ignored output, a switched
//! branch) ends the record and follows the ordinary consultation route.
//!
//! A copy whose node failed or was cancelled holds no accepted work. The runtime keeps
//! it separately itself ([`UNACCEPTED`]): the record is closed, the folder and branch
//! stay, and the coordinator capsule lists it. A copy whose transfer conflicts or cannot
//! apply is kept separately the same way (`runtime_retained_checkout`) and listed too.
use super::{event_tx, recovery, sprint, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

pub(crate) const KEPT: &str = "ASSIGNMENT_WORKTREE_TRANSFER_KEPT";
pub(crate) const UNACCEPTED: &str = "runtime_retained_unaccepted_checkout";
const BUSY: &str = "assignment_worktree_target_busy";

/// Runtime records after which a busy deferral no longer describes the copy's only
/// obstacle. The assignment is read from the record or from a consultation subject.
const REFUSALS: &str = "r.type IN ('ASSIGNMENT_WORKTREE_CONFLICT','ASSIGNMENT_WORKTREE_TRANSFER_CONFLICT',
     'ASSIGNMENT_WORKTREE_REMOVAL_CONFLICT','ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_BLOCKED',
     'ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED','ASSIGNMENT_WORKTREE_INTEGRATION_UNCERTAIN',
     'ASSIGNMENT_WORKTREE_TRANSFER_REFUSED')
   OR (r.type='ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED'
     AND json_extract(r.payload_json,'$.reason') NOT IN ('assignment_worktree_target_busy','verified_before_image'))";

fn refused_after(alias: &str) -> String {
    format!(
        "EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=w.task_id AND r.actor='runtime'
           AND r.id>{alias}.id AND ({REFUSALS})
           AND coalesce(json_extract(r.payload_json,'$.assignment_ref'),
             json_extract(r.payload_json,'$.subject.assignment_ref'))=w.assignment_ref)"
    )
}

/// The latest transfer deferral of a bound copy of an accepted node, when that
/// deferral was a busy destination and nothing refused the transfer since.
fn busy_deferral(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<(i64, Value, i64, String)>> {
    let row: Option<(i64, String, i64, String)> = db
        .query_row(
            &format!(
                "SELECT d.id,d.payload_json,w.revision,json_extract(w.plan_json,'$.id')
                 FROM assignment_worktrees w
                 JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
                   AND n.node_id=w.node_id AND n.assignment_ref=w.assignment_ref
                 JOIN runtime_events d ON d.id=(SELECT max(x.id) FROM runtime_events x
                   WHERE x.task_id=w.task_id AND x.actor='runtime'
                     AND x.type='ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED'
                     AND json_extract(x.payload_json,'$.assignment_ref')=w.assignment_ref)
                 WHERE w.task_id=?1 AND w.assignment_ref=?2 AND w.state='bound' AND {}
                   AND n.stage='execution' AND n.status='completed' AND n.result_json IS NOT NULL
                   AND json_extract(d.payload_json,'$.reason')=?3
                   AND json_extract(d.payload_json,'$.revision')=w.revision
                   AND NOT {}",
                recovery::NOT_RETIRED,
                refused_after("d"),
            ),
            (task, assignment, BUSY),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    row.map(|(id, raw, revision, checkout)| {
        Ok((id, serde_json::from_str(&raw)?, revision, checkout))
    })
    .transpose()
}

/// Keep the transfer of a copy whose only obstacle is a busy destination. Returns true
/// when the copy's transfer is kept (recorded now or earlier for the same deferral).
pub(super) fn keep_tx(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    if super::disposition::required_on(db, task, Some(assignment))?
        || super::disposition::pending_on(db, task, Some(assignment))?
    {
        return Ok(false);
    }
    let Some((deferral, evidence, revision, checkout)) = busy_deferral(db, task, assignment)?
    else {
        return Ok(false);
    };
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
           AND type=? AND json_extract(payload_json,'$.assignment_ref')=?
           AND json_extract(payload_json,'$.deferral_event')=?)",
        (task, KEPT, assignment, deferral),
        |row| row.get(0),
    )?;
    if !recorded {
        let mut holders = evidence["destination_holders"].clone();
        if holders.is_null() {
            holders = json!(sprint::unreleased_earlier_peers(db, task)?);
        }
        event_tx(
            db,
            task,
            KEPT,
            json!({
                "assignment_ref":assignment,"revision":revision,"checkout_id":checkout,
                "decided_by":"runtime","reason":BUSY,"deferral_event":deferral,
                "waiting_for":evidence["waiting_for"],"destination_holders":holders,
                "outcome":"transfer_required",
            }),
        )?;
    }
    Ok(true)
}

/// True while a runtime record keeps the transfer of this copy (or of any copy of the
/// task) and no real refusal or owner question has superseded it.
pub(crate) fn kept_on(db: &Connection, task: &str, assignment: Option<&str>) -> CoreResult<bool> {
    if !super::installed(db)? {
        return Ok(false);
    }
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM assignment_worktrees w
             JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
               AND n.node_id=w.node_id AND n.assignment_ref=w.assignment_ref
             JOIN runtime_events k ON k.task_id=w.task_id AND k.actor='runtime' AND k.type=?3
               AND json_extract(k.payload_json,'$.assignment_ref')=w.assignment_ref
               AND json_extract(k.payload_json,'$.revision')=w.revision
               AND json_extract(k.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
             WHERE w.task_id=?1 AND (?2 IS NULL OR w.assignment_ref=?2)
               AND w.state IN ('bound','integrating') AND {}
               AND n.stage='execution' AND n.status='completed' AND n.result_json IS NOT NULL
               AND NOT {}
               AND NOT EXISTS(SELECT 1 FROM pending_questions q WHERE q.task_id=w.task_id
                 AND q.assignment_ref=w.assignment_ref AND q.status='open'
                 AND q.dedup_key LIKE 'assignment-checkout-disposition:%'))",
            recovery::NOT_RETIRED,
            refused_after("k"),
        ),
        (task, assignment, KEPT),
        |row| row.get(0),
    )?)
}

/// Close the record of a copy whose node holds no accepted result, keeping its folder
/// and branch. Returns false, changing nothing, for a copy with accepted work.
pub(super) fn retain_unaccepted_tx(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    // An owner decision already in force for this copy (from an earlier question) stays
    // the owner's; the runtime only stops asking new ones.
    if super::disposition::required_on(db, task, Some(assignment))? {
        return Ok(false);
    }
    let row: Option<(i64, String, String, String)> = db
        .query_row(
            &format!(
                "SELECT w.revision,w.plan_json,n.node_id,n.status FROM assignment_worktrees w
                 JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
                   AND n.node_id=w.node_id AND {}
                 WHERE w.task_id=?1 AND w.assignment_ref=?2 AND w.state='bound' AND {}
                   AND n.stage='execution' AND n.status IN ('failed','cancelled')",
                recovery::MATCH_NODE,
                recovery::NOT_RETIRED,
            ),
            (task, assignment),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((revision, plan, node, status)) = row else {
        return Ok(false);
    };
    let tree: super::Worktree = serde_json::from_str(&plan)?;
    if super::missing::accepted_work(db, task, revision, assignment, &tree.id)? {
        return Ok(false);
    }
    let current_revision = crate::lifecycle::domain::task_tx(db, task)?.1;
    event_tx(
        db,
        task,
        "ASSIGNMENT_WORKTREE_RETIRED",
        json!({
            "revision":revision,"current_revision":current_revision,
            "assignment_ref":assignment,"checkout_id":tree.id,"reason":UNACCEPTED,
            "closed_by":"runtime","node":node,"node_status":status,
            "retained_path":tree.path,"branch":tree.branch,"folder_left_in_place":true,
        }),
    )?;
    Ok(true)
}

/// Record a real refusal of a kept transfer so the copy leaves the runtime-kept route
/// and follows the ordinary consultation route.
pub(super) fn record_refusal(
    db: &Connection,
    task: &str,
    assignment: &str,
    code: &str,
) -> CoreResult<()> {
    if kept_on(db, task, Some(assignment))? {
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_TRANSFER_REFUSED",
            json!({"assignment_ref":assignment,"reason":code}),
        )?;
    }
    Ok(())
}

/// Coordinator capsule lines for copies the runtime settled itself: transfers kept
/// behind a busy destination and failed attempts' copies kept separately.
pub(crate) fn planning_summary(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    if !super::installed(db)? {
        return Ok(Vec::new());
    }
    let mut summary = Vec::new();
    let mut kept = db.prepare(&format!(
        "SELECT w.assignment_ref,w.node_id,w.revision,
           (SELECT k.payload_json FROM runtime_events k WHERE k.task_id=w.task_id AND k.actor='runtime'
             AND k.type=?2 AND json_extract(k.payload_json,'$.assignment_ref')=w.assignment_ref
             ORDER BY k.id DESC LIMIT 1)
         FROM assignment_worktrees w WHERE w.task_id=?1 AND w.state IN ('bound','integrating') AND {}
         ORDER BY w.rowid",
        recovery::NOT_RETIRED
    ))?;
    let rows = kept
        .query_map((task, KEPT), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (assignment, node, revision, raw) in rows {
        let Some(raw) = raw else { continue };
        if !kept_on(db, task, Some(&assignment))? {
            continue;
        }
        let record: Value = serde_json::from_str(&raw)?;
        summary.push(json!({
            "node":node,"revision":revision,"assignment_ref":assignment,
            "status":"transfer_pending","destination_holders":record["destination_holders"],
            "waiting_for":record["waiting_for"],
        }));
    }
    let mut retained = db.prepare(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type='ASSIGNMENT_WORKTREE_RETIRED' AND json_extract(payload_json,'$.reason') IN (?,?)
         ORDER BY id",
    )?;
    let rows = retained
        .query_map(
            (
                task,
                UNACCEPTED,
                super::disposition::consultation::RUNTIME_RETAINED,
            ),
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for raw in rows {
        let record: Value = serde_json::from_str(&raw)?;
        summary.push(json!({
            "node":record["node"],"revision":record["revision"],
            "assignment_ref":record["assignment_ref"],"status":"kept_separately",
            "node_status":record["node_status"],"path":record["retained_path"],
            "branch":record["branch"],"blocker":record["blocker"],
        }));
    }
    Ok(summary)
}

/// The current wait of a bound copy whose transfer waits for named holders of its
/// files: the copy's latest deferral names them (`waiting_on`, one entry per holder
/// with its files) and at least one named holder is still active (a task that has not
/// ended, or the owner's file lease). The value carries the assignment and the
/// entries of the active holders only. `None` when no copy of the task waits that way.
pub(crate) fn named_wait(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    if !super::installed(db)? {
        return Ok(None);
    }
    let mut rows = db.prepare(&format!(
        "SELECT w.assignment_ref,d.payload_json FROM assignment_worktrees w
         JOIN runtime_events d ON d.id=(SELECT max(x.id) FROM runtime_events x
           WHERE x.task_id=w.task_id AND x.actor='runtime'
             AND x.type='ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED'
             AND json_extract(x.payload_json,'$.assignment_ref')=w.assignment_ref)
         WHERE w.task_id=?1 AND w.state='bound' AND {}
           AND json_extract(d.payload_json,'$.reason')=?2
           AND json_extract(d.payload_json,'$.revision')=w.revision
           AND json_type(d.payload_json,'$.waiting_on')='array'
         ORDER BY d.id DESC",
        recovery::NOT_RETIRED,
    ))?;
    let rows = rows
        .query_map((task, BUSY), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (assignment, raw) in rows {
        let record: Value = serde_json::from_str(&raw)?;
        let mut active = Vec::new();
        for entry in record["waiting_on"].as_array().into_iter().flatten() {
            let Some(holder) = entry["holder_task"].as_str() else {
                continue;
            };
            let live = holder == "owner"
                || db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=?
                       AND state NOT IN ('COMPLETED','CANCELLED','FAILED'))",
                    [holder],
                    |row| row.get::<_, bool>(0),
                )?;
            if live {
                active.push(entry.clone());
            }
        }
        if !active.is_empty() {
            return Ok(Some(
                json!({"assignment_ref":assignment,"waiting_on":active}),
            ));
        }
    }
    Ok(None)
}
