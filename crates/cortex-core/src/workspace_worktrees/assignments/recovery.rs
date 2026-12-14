//! Reconcile witnessed assignment checkouts retained by an automatic replan.
use super::{
    baseline_delta, event_tx, ownership, policy, record_ignored_custody, retained_ignored,
    CoreError, CoreResult, Store, Witness, Worktree,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;

pub(super) const NOT_RETIRED: &str = "NOT EXISTS (
    SELECT 1 FROM runtime_events r WHERE r.task_id=w.task_id
      AND r.actor='runtime' AND r.type='ASSIGNMENT_WORKTREE_RETIRED'
      AND json_extract(r.payload_json,'$.revision')=w.revision
      AND json_extract(r.payload_json,'$.assignment_ref')=w.assignment_ref
      AND json_extract(r.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id'))";

// Retry clears the node's assignment reference before it is cancelled. Only
// the runtime's exact create, bind and retry records can recover that lineage.
pub(super) const MATCH_NODE: &str = "(n.assignment_ref=w.assignment_ref OR (
    n.assignment_ref IS NULL AND n.status='cancelled' AND n.result_json IS NULL
    AND EXISTS(SELECT 1 FROM runtime_events retry
      JOIN runtime_events bound ON bound.task_id=retry.task_id AND bound.id<retry.id
        AND bound.actor='runtime' AND bound.type IN ('ASSIGNMENT_WORKTREE_BOUND','ASSIGNMENT_WORKTREE_REBOUND')
        AND json_extract(bound.payload_json,'$.revision')=w.revision
        AND json_extract(bound.payload_json,'$.assignment_ref')=w.assignment_ref
        AND json_extract(bound.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
      JOIN runtime_events created ON created.task_id=retry.task_id AND created.id<bound.id
        AND created.actor='runtime' AND created.type='ASSIGNMENT_CREATED'
        AND json_extract(created.payload_json,'$.assignment_ref')=w.assignment_ref
        AND json_extract(created.payload_json,'$.revision')=w.revision
        AND json_extract(created.payload_json,'$.node')=w.node_id
      WHERE retry.task_id=w.task_id AND retry.actor='runtime' AND retry.type='ASSIGNMENT_RETRIED'
        AND (json_extract(retry.payload_json,'$.previous_assignment')=w.assignment_ref
          OR (json_type(retry.payload_json,'$.previous_assignment') IS NULL
            AND json_extract(retry.payload_json,'$.reason') IN ('dependency_checkpoint','external_job_watch')
            AND json_extract(retry.payload_json,'$.assignment_ref')=w.assignment_ref))
        AND json_extract(retry.payload_json,'$.revision')=w.revision
        AND json_extract(retry.payload_json,'$.node')=w.node_id)))";

/// An old checkout may land only for a compatible execution responsibility in a
/// later plan of the same task after a runtime-classified checkout failure.
/// A model's description of an owner answer does not confer authority.
pub(super) fn compatible_completed(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    compatible_with_plan(db, task, assignment, false)
}

pub(super) fn waiting_compatible(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let bound = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees
            WHERE task_id=? AND assignment_ref=? AND state='bound')",
        (task, assignment),
        |row| row.get::<_, bool>(0),
    )?;
    Ok(bound && compatible_completed(db, task, assignment)?)
}

pub(super) fn has_compatible_bound(db: &Connection, task: &str) -> CoreResult<bool> {
    let mut statement = db.prepare(
        "SELECT w.assignment_ref FROM assignment_worktrees w JOIN runtime_tasks t ON t.task_id=w.task_id
         WHERE w.task_id=? AND w.state='bound' AND w.revision<t.revision",
    )?;
    for row in statement.query_map([task], |row| row.get::<_, String>(0))? {
        if compatible_completed(db, task, &row?)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn compatible_with_plan(
    db: &Connection,
    task: &str,
    assignment: &str,
    planning: bool,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees w
         JOIN runtime_tasks t ON t.task_id=w.task_id AND w.revision<t.revision
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
           AND n.assignment_ref=w.assignment_ref
         JOIN runtime_events done ON done.task_id=w.task_id AND done.actor='runtime'
           AND done.type='WORKER_COMPLETED'
           AND json_extract(done.payload_json,'$.assignment_ref')=w.assignment_ref
           AND json_extract(done.payload_json,'$.result')=json(n.result_json)
         JOIN runtime_events advance ON advance.task_id=w.task_id AND advance.actor='runtime'
           AND advance.type='AUTOMATIC_CONTINUATION' AND advance.id>done.id
           AND json_extract(advance.payload_json,'$.revision')=w.revision
           AND json_extract(advance.payload_json,'$.strategy')='repair'
           AND json_extract(advance.payload_json,'$.reason')='assignment_worktree_unsupported_patch'
         WHERE w.task_id=?1 AND w.assignment_ref=?2
           AND n.status='completed' AND n.stage='execution'
           AND json_array_length(n.dependencies_json)=0
           AND json_type(w.plan_json,'$.ordinary_baseline')='object'
           AND json_extract(n.result_json,'$.report_ref') IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM runtime_events grant
             WHERE grant.task_id=w.task_id AND grant.type='ACCESS_GRANTED'
               AND json_extract(grant.payload_json,'$.assignment_ref')=w.assignment_ref)
           AND EXISTS(SELECT 1 FROM runtime_nodes next
             JOIN runtime_events old_plan ON old_plan.id=(
               SELECT max(e.id) FROM runtime_events e WHERE e.task_id=w.task_id
                 AND e.actor='runtime' AND e.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                 AND json_extract(e.payload_json,'$.revision')=w.revision AND e.id<done.id)
             JOIN runtime_events next_plan ON next_plan.id=(
               SELECT max(e.id) FROM runtime_events e WHERE e.task_id=w.task_id
                 AND e.actor='runtime' AND e.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                 AND json_extract(e.payload_json,'$.revision')=t.revision)
             JOIN json_each(old_plan.payload_json,'$.plan.tasks') old_node
               ON json_extract(old_node.value,'$.id')=n.node_id
             JOIN json_each(next_plan.payload_json,'$.plan.tasks') next_node
               ON json_extract(next_node.value,'$.id')=next.node_id
             WHERE next.task_id=t.task_id AND next.revision=t.revision
               AND next.stage='execution'
               AND (next.status='pending' OR (?3 AND next.status='cancelled'))
               AND json_array_length(next.dependencies_json)=0
               AND next.role=n.role
               AND json_array_length(old_node.value,'$.delivers')>0
               AND NOT EXISTS(SELECT value FROM json_each(n.scope_json)
                              EXCEPT SELECT value FROM json_each(next.scope_json))
               AND NOT EXISTS(SELECT value FROM json_each(next.scope_json)
                              EXCEPT SELECT value FROM json_each(n.scope_json))
               AND NOT EXISTS(SELECT 1 FROM json_each(old_node.value,'$.delivers') delivery
                 WHERE NOT EXISTS(SELECT 1 FROM json_each(next_node.value,'$.delivers') retained
                    JOIN json_each(old_plan.payload_json,'$.plan.outcomes') old_outcome
                      ON json_extract(old_outcome.value,'$.id')=delivery.value
                    JOIN json_each(next_plan.payload_json,'$.plan.outcomes') next_outcome
                      ON json_extract(next_outcome.value,'$.id')=delivery.value
                    WHERE retained.value=delivery.value
                      AND json_extract(old_outcome.value,'$.statement')=
                          json_extract(next_outcome.value,'$.statement'))))
           AND NOT EXISTS(SELECT 1 FROM runtime_events changed
             WHERE changed.task_id=w.task_id AND changed.id>done.id
               AND changed.type IN ('TASK_REOPENED','USER_STEERING','TASK_GOAL_CHANGED'))
         )",
        (task, assignment, planning),
        |row| row.get(0),
    )?)
}

pub(crate) fn planning_summary(db: &Connection, task: &str) -> CoreResult<Vec<serde_json::Value>> {
    if !super::installed(db)? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT n.assignment_ref,n.revision,n.node_id,n.scope_json,json_extract(n.result_json,'$.report_ref')
         FROM assignment_worktrees w JOIN runtime_tasks t ON t.task_id=w.task_id
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
           AND n.assignment_ref=w.assignment_ref
         WHERE w.task_id=? AND w.state='bound' AND n.revision<t.revision
           AND n.status='completed' AND json_type(n.result_json,'$.report_ref')='text'
         ORDER BY n.revision DESC,w.rowid LIMIT 8",
    )?;
    let mut candidates = Vec::new();
    for row in statement.query_map([task], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })? {
        let (assignment, revision, node, scope, report) = row?;
        if compatible_with_plan(db, task, &assignment, true)? {
            candidates.push(
                json!({"source_revision":revision,"node":node,"report_ref":report,
                "scope":serde_json::from_str::<serde_json::Value>(&scope)?}),
            );
        }
    }
    Ok(candidates)
}

pub(crate) fn needs_execution_recovery(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<bool> {
    if !super::installed(db)? {
        return Ok(false);
    }
    let (total, eligible): (i64, i64) = db.query_row(
        &format!(
            "SELECT count(*),coalesce(sum(CASE WHEN w.revision<?2
          AND w.state IN ('bound','integrating') AND n.status IN ('completed','cancelled','failed')
          AND json_type(w.plan_json,'$.ordinary_baseline')='object' THEN 1 ELSE 0 END),0)
         FROM assignment_worktrees w LEFT JOIN runtime_nodes n ON n.task_id=w.task_id
           AND n.revision=w.revision AND n.node_id=w.node_id AND {MATCH_NODE}
         WHERE w.task_id=?1 AND w.state!='integrated' AND {NOT_RETIRED}"
        ),
        (task, revision),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(total > 0 && total == eligible)
}

pub(super) fn retire_cancelled(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
) -> CoreResult<()> {
    store.write(|db| {
        ownership::check_tx(db, task, owner)?;
        let entry: Option<(i64, String, String, String)> = db.query_row(&format!(
            "SELECT w.revision,w.plan_json,w.witness_json,n.scope_json
             FROM assignment_worktrees w JOIN runtime_tasks t ON t.task_id=w.task_id
             JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
               AND n.node_id=w.node_id AND {MATCH_NODE}
             WHERE w.task_id=?1 AND w.assignment_ref=?2 AND w.state='bound'
               AND n.status='cancelled' AND n.result_json IS NULL
               AND w.revision<t.revision AND w.owner_epoch<=?3 AND t.state='EXECUTING'
               AND NOT EXISTS(SELECT 1 FROM pending_deletions WHERE task_id=w.task_id)
               AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=w.task_id)
               AND EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations c
                 ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
                 WHERE p.task_id=w.task_id AND p.idempotency_key=w.assignment_ref
                   AND p.owner_epoch=w.owner_epoch AND c.assignment_ref=w.assignment_ref
                   AND p.status='terminated' AND c.state='released'
                   AND c.release_observation='process_exited')
               AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
                 LEFT JOIN capacity_reservations c ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
                 WHERE p.task_id=w.task_id AND p.idempotency_key=w.assignment_ref
                   AND (p.status!='terminated' OR c.state IS NOT 'released'
                     OR c.assignment_ref IS NOT w.assignment_ref
                     OR EXISTS(SELECT 1 FROM attempt_process_registry q
                       WHERE q.task_id=p.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)
                     OR EXISTS(SELECT 1 FROM trusted_channels ch
                       WHERE ch.task_id=p.task_id AND ch.attempt_id=p.attempt_id AND ch.revoked_at IS NULL)))
               AND {NOT_RETIRED}"), (task, assignment, owner.epoch),
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        ).optional()?;
        let (revision, raw_plan, raw_witness, scope) = entry
            .ok_or(CoreError::Refused("assignment_worktree_not_settled"))?;
        let source: Worktree = serde_json::from_str(&raw_plan)?;
        let witness: Witness = serde_json::from_str(&raw_witness)?;
        source.verify(store.key().checkout_root(), &witness)?;
        let scope = policy::effective_scope_tx(db, task, Some(assignment), &scope)?;
        let baseline = source.ordinary_baseline.as_ref()
            .ok_or(CoreError::Refused("assignment_worktree_cancelled_changes"))?;
        if !baseline_delta(db, task, &source, &scope, baseline)?.is_empty() {
            return Err(CoreError::Refused("assignment_worktree_cancelled_changes"));
        }
        if let Some(custody) =
            retained_ignored::observe_reproducible_only(db, task, assignment, &source, &scope, baseline)?
        {
            record_ignored_custody(db, task, assignment, revision, &source.id, &custody)?;
        }
        // Keep the physical checkout and its baseline. Retirement removes its
        // scheduling obligation only and never deletes the owner's artifacts.
        event_tx(db, task, "ASSIGNMENT_WORKTREE_RETIRED", json!({
            "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,
            "reason":"cancelled_without_effect"
        }))?;
        Ok(())
    })
}
