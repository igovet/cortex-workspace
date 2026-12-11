//! Assignment checkouts whose folder is gone and that can hold no work.
//!
//! A record can outlive its folder: the owner removed the copy by hand, or its creation
//! never completed. When nothing was accepted from the copy and no worker is live in it,
//! there is nothing to integrate, so the runtime closes the record itself (the same
//! `ASSIGNMENT_WORKTREE_RETIRED` the other disposition routes write) instead of refusing
//! the next plan or asking the owner to repair a record. A branch the copy left behind is
//! never touched here; the cleanup pass prunes it only while it still sits at its base.
//!
//! When the copy held a result the runtime had accepted but not yet integrated, or its
//! folder is still there but no longer registered with Git, the plan judgment settles it
//! as well ([`settle_unreachable_tx`]): the record is closed, a folder that is still present
//! is left in place untouched, and lost accepted work is recorded on the task so the
//! coordinator plans it again. No owner question is opened for either.
use super::{event_tx, installed, recovery, CoreResult, Path, Worktree};
use rusqlite::Connection;
use serde_json::json;

/// Reason recorded for a bound copy that was removed outside Cortex with nothing accepted.
pub(crate) const REMOVED_BY_HAND: &str = "removed_outside_cortex_no_unique_work";
/// Reason recorded for a copy whose creation never completed and whose folder is absent.
pub(crate) const NEVER_CREATED: &str = "creation_never_completed_folder_absent";
/// Reason recorded for a bound copy removed outside Cortex after its result was accepted
/// and before that result was integrated.
pub(crate) const ACCEPTED_WORK_LOST: &str = "removed_outside_cortex_accepted_work_lost";
/// Reason recorded for a copy whose folder exists but whose Git registration is gone.
pub(crate) const UNREGISTERED: &str = "git_registration_removed_folder_left_in_place";
/// Event naming accepted work the runtime can no longer reach, for the coordinator.
pub(crate) const WORK_LOST: &str = "ASSIGNMENT_WORKTREE_WORK_LOST";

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

/// Record the runtime's own disposition of a copy it could no longer reach.
fn decided(
    db: &Connection,
    task: &str,
    assignment: &str,
    checkout: &str,
    decision: &str,
    reason: &str,
) -> CoreResult<()> {
    event_tx(
        db,
        task,
        super::disposition::consultation::RUNTIME_DECIDED,
        json!({"assignment_ref":assignment,"checkout_id":checkout,"decision":decision,
            "blocker":reason,"why":"The runtime can no longer reach this copy (its folder or Git registration is gone); the record is closed instead of holding the plan."}),
    )?;
    Ok(())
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

/// The copy is gone for good: its folder is absent and so is its Git registration
/// (the worktree's administrative directory), while the project's Git directory that
/// held that registration is present. This covers a copy whose parent folder was
/// removed too (for example the task's whole copies folder), which [`folder_absent`]
/// alone cannot tell from an unmounted volume.
fn gone(path: &Path, witness: Option<&serde_json::Value>) -> bool {
    if folder_absent(path) {
        return true;
    }
    let Some(admin) = witness.and_then(|w| w["admin"].as_str()).map(Path::new) else {
        return false;
    };
    absent(path)
        && absent(admin)
        && admin
            .parent()
            .and_then(Path::parent)
            .is_some_and(|common| common.is_dir())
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
            "SELECT w.revision,w.assignment_ref,w.state,w.plan_json,w.witness_json
             FROM assignment_worktrees w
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
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut closed = 0;
    for (revision, assignment, state, raw, witness) in rows {
        let Ok(plan) = serde_json::from_str::<Worktree>(&raw) else {
            continue;
        };
        let witness = witness.and_then(|w| serde_json::from_str::<serde_json::Value>(&w).ok());
        if !gone(&plan.path, witness.as_ref()) || worker_live(db, task, &assignment)? {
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
        decided(db, task, &assignment, &plan.id, "retire", reason)?;
        closed += 1;
    }
    Ok(closed)
}

fn integration_began(db: &Connection, task: &str, checkout_id: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
           AND e.type='ASSIGNMENT_WORKTREE_INTEGRATING'
           AND json_extract(e.payload_json,'$.checkout_id')=?2)",
        (task, checkout_id),
        |r| r.get(0),
    )?)
}

fn absent(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// The folder is present but Git no longer knows it as a worktree: its `.git` file or its
/// administrative directory was removed (for example by `git worktree prune`).
fn unregistered(path: &Path, witness: &serde_json::Value) -> bool {
    path.is_dir()
        && (absent(&path.join(".git"))
            || witness["admin"]
                .as_str()
                .is_some_and(|admin| absent(Path::new(admin))))
}

/// Settle the bound copies of a planning task that the runtime can no longer reach and that
/// [`close_missing_tx`] left alone: a removed folder whose result was accepted but not yet
/// integrated, and a present folder whose Git registration is gone. Each record is closed
/// (`ASSIGNMENT_WORKTREE_RETIRED`, `closed_by: runtime`); a present folder is left in place
/// and the cleanup pass never removes it without a proof it cannot make. Accepted work that
/// is gone is recorded (`ASSIGNMENT_WORKTREE_WORK_LOST`) and returned, so the plan reply
/// tells the coordinator to plan it again. A copy with a live worker, one whose integration
/// began (integration recovery owns it) or one on an unreachable volume keeps its route.
pub(crate) fn settle_unreachable_tx(
    db: &Connection,
    task: &str,
) -> CoreResult<Vec<serde_json::Value>> {
    if !installed(db)? {
        return Ok(Vec::new());
    }
    let phase: Option<String> = db
        .query_row(
            "SELECT state FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .ok();
    if !matches!(phase.as_deref(), Some("PLANNING" | "RECONCILING")) {
        return Ok(Vec::new());
    }
    let rows = db
        .prepare(&format!(
            "SELECT w.revision,w.node_id,w.assignment_ref,w.plan_json,w.witness_json
             FROM assignment_worktrees w
             WHERE w.task_id=? AND w.state='bound' AND w.witness_json IS NOT NULL AND {}
             ORDER BY w.rowid",
            recovery::NOT_RETIRED
        ))?
        .query_map([task], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut lost = Vec::new();
    for (revision, node, assignment, raw, witness) in rows {
        let Ok(plan) = serde_json::from_str::<Worktree>(&raw) else {
            continue;
        };
        let witness: serde_json::Value = serde_json::from_str(&witness).unwrap_or_default();
        let removed = gone(&plan.path, Some(&witness));
        if !(removed || unregistered(&plan.path, &witness))
            || worker_live(db, task, &assignment)?
            || integration_began(db, task, &plan.id)?
        {
            continue;
        }
        let accepted = accepted_work(db, task, revision, &assignment, &plan.id)?;
        let reason = match (removed, accepted) {
            (true, true) => ACCEPTED_WORK_LOST,
            (true, false) => REMOVED_BY_HAND,
            (false, _) => UNREGISTERED,
        };
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_RETIRED",
            json!({
                "revision":revision,"assignment_ref":assignment,"checkout_id":plan.id,
                "reason":reason,"path":plan.path,"branch":plan.branch,"closed_by":"runtime",
                "folder_left_in_place":!removed,
            }),
        )?;
        decided(db, task, &assignment, &plan.id, "retire", reason)?;
        if accepted {
            let entry = json!({
                "revision":revision,"node":node,"assignment_ref":assignment,
                "checkout_id":plan.id,"path":plan.path,"branch":plan.branch,"reason":reason,
            });
            event_tx(db, task, WORK_LOST, entry.clone())?;
            lost.push(entry);
        }
    }
    Ok(lost)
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
