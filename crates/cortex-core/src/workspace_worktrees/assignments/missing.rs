//! Assignment checkouts whose folder is gone and that can hold no work.
//!
//! A record can outlive its folder: the owner removed the copy by hand, or its creation
//! never completed. When nothing was accepted from the copy and no worker is live in it,
//! there is nothing to integrate, so the runtime closes the record itself (the same
//! `ASSIGNMENT_WORKTREE_RETIRED` the other disposition routes write) instead of refusing
//! the next plan or asking the owner to repair a record. A branch the copy left behind is
//! never touched here; the cleanup pass prunes it only while it still sits at its base.
use super::{event_tx, installed, recovery, CoreResult, Path, Worktree};
use rusqlite::Connection;
use serde_json::json;

/// Reason recorded for a bound copy that was removed outside Cortex with nothing accepted.
pub(crate) const REMOVED_BY_HAND: &str = "removed_outside_cortex_no_unique_work";
/// Reason recorded for a copy whose creation never completed and whose folder is absent.
pub(crate) const NEVER_CREATED: &str = "creation_never_completed_folder_absent";

/// True when the runtime holds a result accepted from this assignment or a transfer began.
pub(super) fn accepted_work(
    db: &Connection,
    task: &str,
    revision: i64,
    assignment: &str,
    checkout_id: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=?1 AND n.revision=?2
           AND (n.assignment_ref=?3 OR n.node_id=(SELECT node_id FROM assignment_worktrees
             WHERE task_id=?1 AND revision=?2 AND assignment_ref=?3))
           AND n.status='completed' AND n.result_json IS NOT NULL)
         OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
           AND e.type='ASSIGNMENT_WORKTREE_INTEGRATING'
           AND json_extract(e.payload_json,'$.checkout_id')=?4)",
        (task, revision, assignment, checkout_id),
        |r| r.get(0),
    )?)
}

fn worker_live(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capacity_reservations c WHERE c.task_id=?1
            AND c.assignment_ref=?2 AND c.state!='released')
         OR EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.task_id=?1
            AND p.idempotency_key=?2 AND p.status!='terminated')",
        (task, assignment),
        |r| r.get(0),
    )?)
}

fn folder_absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        // An absent parent can be an unmounted volume, not a removed copy.
        && path.parent().is_some_and(|parent| parent.is_dir())
}

/// Close the task's unsettled records whose folder is absent and that hold no work.
/// Returns how many were closed. A paused or finished task is left to its own routes.
pub(crate) fn close_missing_tx(db: &Connection, task: &str) -> CoreResult<usize> {
    if !installed(db)? {
        return Ok(0);
    }
    let phase: Option<String> = db
        .query_row(
            "SELECT state FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .ok();
    let Some(phase) = phase else {
        return Ok(0);
    };
    if matches!(
        phase.as_str(),
        "PAUSED" | "FAILED" | "CANCELLED" | "COMPLETED"
    ) {
        return Ok(0);
    }
    let rows = db
        .prepare(&format!(
            "SELECT w.revision,w.assignment_ref,w.state,w.plan_json FROM assignment_worktrees w
             WHERE w.task_id=? AND w.state IN ('provisioning','bound') AND {}
             ORDER BY w.rowid",
            recovery::NOT_RETIRED
        ))?
        .query_map([task], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut closed = 0;
    for (revision, assignment, state, raw) in rows {
        let Ok(plan) = serde_json::from_str::<Worktree>(&raw) else {
            continue;
        };
        if !folder_absent(&plan.path) || worker_live(db, task, &assignment)? {
            continue;
        }
        let reason = if state == "provisioning" {
            // Creation is only abandoned while no dispatch can be starting it.
            if !matches!(phase.as_str(), "PLANNING" | "RECONCILING" | "WAITING_USER") {
                continue;
            }
            NEVER_CREATED
        } else {
            if accepted_work(db, task, revision, &assignment, &plan.id)? {
                continue;
            }
            REMOVED_BY_HAND
        };
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_RETIRED",
            json!({
                "revision":revision,"assignment_ref":assignment,"checkout_id":plan.id,
                "reason":reason,"path":plan.path,"branch":plan.branch,"closed_by":"runtime",
            }),
        )?;
        closed += 1;
    }
    Ok(closed)
}

/// Every task of the store with an unsettled record, for the service's reconcile pass.
pub(crate) fn close_missing_all(db: &Connection) -> CoreResult<usize> {
    if !installed(db)? {
        return Ok(0);
    }
    let tasks = db
        .prepare(&format!(
            "SELECT DISTINCT w.task_id FROM assignment_worktrees w
             WHERE w.state IN ('provisioning','bound') AND {} LIMIT 256",
            recovery::NOT_RETIRED
        ))?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut closed = 0;
    for task in tasks {
        closed += close_missing_tx(db, &task)?;
    }
    Ok(closed)
}
