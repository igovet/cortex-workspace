//! Checkout custody for execution assignments. Pending effects survive restart.
use super::{checkout, ExecutionCheckout, Witness, Worktree};
use crate::{
    error::refuse, lifecycle::event_tx, ownership, scheduler::policy, CoreError, CoreResult, Store,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

#[path = "assignments/sprint.rs"]
pub(crate) mod sprint;

pub fn sprint_unsettled_peer_effect(
    db: &Connection,
    task: &str,
    settled_drafts: &std::collections::HashSet<String>,
) -> CoreResult<Option<String>> {
    sprint::unsettled_peer_effect(db, task, settled_drafts)
}

pub const READ_DEPENDENCY_FILE: &str = "dependency_result_read";

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS assignment_worktrees (
 task_id TEXT NOT NULL,
 revision INTEGER NOT NULL,
 node_id TEXT NOT NULL,
 assignment_ref TEXT NOT NULL,
 owner_epoch INTEGER NOT NULL,
 state TEXT NOT NULL CHECK(state IN ('provisioning','bound','integrating','integrated')),
 plan_json TEXT NOT NULL,
 witness_json TEXT,
 integrated_digest TEXT,
 integrated_event INTEGER,
 PRIMARY KEY(task_id,revision,assignment_ref),
 CHECK((state='provisioning')=(witness_json IS NULL)),
 CHECK((state='integrated')=(integrated_digest IS NOT NULL AND integrated_event IS NOT NULL))
);
"#;

/// The journal is additive to format 12. Inspections of old stores can see no
/// assignment worktrees without installing anything.
fn installed(db: &Connection) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='assignment_worktrees')",
        [], |r| r.get(0),
    )?)
}

pub fn unsettled(db: &Connection, task: &str) -> CoreResult<bool> {
    if !installed(db)? {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees WHERE task_id=? AND state!='integrated')",
        [task],
        |r| r.get(0),
    )?)
}

pub(crate) fn integration_holder(db: &Connection, root: &str) -> CoreResult<Option<String>> {
    if !installed(db)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT w.task_id FROM assignment_worktrees w JOIN tasks t ON t.id=w.task_id
         WHERE w.state='integrating' AND coalesce((SELECT workspace_root FROM task_workspaces WHERE task_id=t.id),t.project_root)=?
         ORDER BY w.rowid LIMIT 1",
            [root],
            |r| r.get(0),
        )
        .optional()?)
}

pub(crate) fn require_integrated(db: &Connection, task: &str) -> CoreResult<()> {
    if unsettled(db, task)? {
        return refuse("assignment_worktree_unintegrated");
    }
    Ok(())
}

fn require_target(db: &Connection, task: &str, root: &Path) -> CoreResult<()> {
    let valid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=? AND project_root=?)",
        (task, root.to_str()),
        |r| r.get(0),
    )?;
    if !valid {
        return refuse("worktree_binding_invalid");
    }
    Ok(())
}

/// Keep checkout provenance from the task-level witness. Ordinary assignment
/// worktrees carry their changes to the logical project.
fn destination(
    store: &Store,
    db: &Connection,
    task: &str,
    owner: &ownership::OwnerEpoch,
    sprint: Option<&sprint::Cohort>,
) -> CoreResult<std::path::PathBuf> {
    let logical = store.key().checkout_root();
    require_target(db, task, logical)?;
    if sprint.is_none() {
        return Ok(logical.to_owned());
    }
    let checkout = super::resolve_on(db, store.key(), task, owner)?;
    let path = checkout.path();
    if path.to_str() != Some(policy::root_tx(db, task)?.as_str()) {
        return refuse("worktree_binding_invalid");
    }
    Ok(path.to_owned())
}

fn active_execution(
    db: &Connection,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
) -> CoreResult<i64> {
    let (revision, node, role): (i64, String, String) = db
        .query_row(
            "SELECT t.revision,n.node_id,n.role FROM runtime_tasks t JOIN runtime_nodes n
         ON n.task_id=t.task_id AND n.revision=t.revision
         JOIN task_owners o ON o.task_id=t.task_id
         WHERE t.task_id=? AND t.state='EXECUTING' AND n.assignment_ref=?
           AND o.owner_ref=? AND o.epoch=?
           AND n.stage='execution' AND n.status='running' AND n.result_json IS NULL
           AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_deletions WHERE task_id=t.task_id)",
            (task, assignment, &owner.owner, owner.epoch),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(CoreError::Refused("assignment_worktree_not_executing"))?;
    if policy::node_read_only(db, task, revision, &node, &role, "execution")? {
        return refuse("assignment_worktree_not_writing");
    }
    Ok(revision)
}

fn require_unlaunched(db: &Connection, task: &str, assignment: &str) -> CoreResult<()> {
    let launched: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=? AND idempotency_key=?)",
        (task, assignment), |r| r.get(0),
    )?;
    if launched {
        return refuse("assignment_worktree_already_launched");
    }
    Ok(())
}

/// Record an exact intent before provisioning, then bind the observed filesystem
/// witness. A refusal after the intent keeps it unresolved; retry does not run
/// Git again or let the same assignment fall back to the shared checkout.
pub fn provision(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    directory: &Path,
) -> CoreResult<ExecutionCheckout> {
    let logical = store.key().checkout_root();
    let (revision, prior, sprint, target) = store.read(|db| {
        require_target(db, task, logical)?;
        let revision = active_execution(db, task, owner, assignment)?;
        let sprint = sprint::cohort(db, task)?;
        let target = destination(store, db, task, owner, sprint.as_ref())?;
        Ok((
            revision,
            resolve_on(store.key(), db, task, owner, assignment)?,
            sprint,
            target,
        ))
    })?;
    if let Some(result) = prior {
        return Ok(result);
    }
    let id = format!("{task}:{revision}:{assignment}");
    let digest = crate::digest(logical.as_os_str().as_encoded_bytes());
    let plan = if let Some(sprint) = &sprint {
        sprint.require_target(&target, &sprint.head)?;
        checkout::plan_at(
            logical,
            directory,
            &digest,
            &id,
            "assignment",
            Some(&sprint.head),
        )?
    } else {
        checkout::plan(logical, directory, &digest, &id, "assignment")?
    };
    let encoded_plan = serde_json::to_string(&plan)?;
    store.write(|db| {
        if active_execution(db, task, owner, assignment)? != revision {
            return refuse("assignment_worktree_revision_changed");
        }
        require_unlaunched(db, task, assignment)?;
        let inserted = db.execute(
            "INSERT INTO assignment_worktrees (task_id,revision,node_id,assignment_ref,owner_epoch,state,plan_json)
             SELECT task_id,revision,node_id,assignment_ref,?4,'provisioning',?5
             FROM runtime_nodes WHERE task_id=?1 AND revision=?2 AND assignment_ref=?3
             ON CONFLICT DO NOTHING",
            (task, revision, assignment, owner.epoch, &encoded_plan),
        )?;
        if inserted != 1 {
            return refuse("assignment_worktree_outcome_unknown");
        }
        event_tx(db, task, "ASSIGNMENT_WORKTREE_PROVISIONING", json!({
            "revision":revision, "assignment_ref":assignment, "checkout_id":plan.id
        }))?;
        Ok(())
    })?;
    let started = std::time::Instant::now();
    let witness = plan.provision(logical)?;
    plan.verify_initial(logical, &witness)?;
    let encoded_witness = serde_json::to_string(&witness)?;
    store.write(|db| {
        if active_execution(db, task, owner, assignment)? != revision {
            return refuse("assignment_worktree_revision_changed");
        }
        require_unlaunched(db, task, assignment)?;
        let updated = db.execute(
            "UPDATE assignment_worktrees SET state='bound',witness_json=?
             WHERE task_id=? AND revision=? AND assignment_ref=? AND owner_epoch=?
               AND state='provisioning' AND plan_json=?",
            (
                &encoded_witness,
                task,
                revision,
                assignment,
                owner.epoch,
                &encoded_plan,
            ),
        )?;
        if updated != 1 {
            return refuse("assignment_worktree_outcome_unknown");
        }
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_BOUND",
            json!({
                "revision":revision, "assignment_ref":assignment, "checkout_id":plan.id
            }),
        )?;
        event_tx(
            db,
            task,
            "NATIVE_WORKTREE_PROVISION_TIME",
            json!({
                "checkout_id":plan.id,"assignment_ref":assignment,
                "elapsed_ms":started.elapsed().as_millis().max(1) as u64
            }),
        )?;
        Ok(())
    })?;
    Ok(ExecutionCheckout {
        logical: store.key().clone(),
        worktree: Some(plan),
    })
}

/// Resolve only a currently owned execution assignment and authenticate its
/// retained linked checkout. An existing row with any other state fails closed.
pub fn resolve_on(
    key: &crate::ProjectKey,
    db: &Connection,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
) -> CoreResult<Option<ExecutionCheckout>> {
    if !installed(db)? {
        return Ok(None);
    }
    let row: Option<(i64, i64, String, String, Option<String>)> = db
        .query_row(
            "SELECT revision,owner_epoch,state,plan_json,witness_json FROM assignment_worktrees
         WHERE task_id=? AND assignment_ref=? ORDER BY revision DESC LIMIT 1",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((revision, epoch, state, plan, witness)) = row else {
        return Ok(None);
    };
    if state != "bound" {
        return refuse("assignment_worktree_outcome_unknown");
    }
    if epoch != owner.epoch || active_execution(db, task, owner, assignment)? != revision {
        return refuse("assignment_worktree_stale");
    }
    let witness: Witness = serde_json::from_str(
        &witness.ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?,
    )?;
    let worktree: Worktree = serde_json::from_str(&plan)?;
    require_target(db, task, key.checkout_root())?;
    worktree.verify(key.checkout_root(), &witness)?;
    verify_unlaunched_checkpoint(db, task, revision, assignment, owner.epoch)?;
    Ok(Some(ExecutionCheckout {
        logical: key.clone(),
        worktree: Some(worktree),
    }))
}

/// Existing task-checkout launchers must refuse a custody record they did not
/// resolve. Bound assignments cannot dispatch accidentally on the shared root.
pub fn require_launch(
    db: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    checkout: Option<&str>,
) -> CoreResult<()> {
    if !installed(db)? {
        return Ok(());
    }
    let row: Option<(String, Option<String>, i64)> = db
        .query_row(
            "SELECT state,json_extract(plan_json,'$.id'),owner_epoch FROM assignment_worktrees
         WHERE task_id=? AND assignment_ref=? ORDER BY revision DESC LIMIT 1",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((state, id, epoch)) = row {
        if state == "bound"
            && id.as_deref() == checkout
            && epoch == owner.epoch
            && checkout.is_some()
        {
            let revision = active_execution(db, task, owner, assignment)?;
            verify_unlaunched_checkpoint(db, task, revision, assignment, owner.epoch)?;
            return Ok(());
        }
        return refuse("assignment_worktree_launch_unavailable");
    }
    if selected(db, task, assignment)? {
        return refuse("assignment_worktree_launch_unavailable");
    }
    Ok(())
}

/// The canonical verifier records timing only for settled effects from this
/// revision. Its normal verification decides acceptance separately.
pub fn integrated_checkout_ids(db: &Connection, task: &str) -> CoreResult<Vec<String>> {
    if !installed(db)? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(
        "SELECT json_extract(w.plan_json,'$.id') FROM assignment_worktrees w
         JOIN runtime_tasks t ON t.task_id=w.task_id AND t.revision=w.revision
         WHERE w.task_id=? AND w.state='integrated' ORDER BY w.integrated_event",
    )?;
    let ids = statement.query_map([task], |row| row.get::<_, String>(0))?;
    Ok(ids.collect::<Result<Vec<_>, _>>()?)
}

/// Persisted root for gateway authority checks under the same transaction.
pub fn root_on(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<std::path::PathBuf>> {
    if !installed(db)? {
        return Ok(None);
    }
    let found: Option<(String, String)> = db
        .query_row(
            "SELECT state,json_extract(plan_json,'$.path') FROM assignment_worktrees
         WHERE task_id=? AND assignment_ref=? ORDER BY revision DESC LIMIT 1",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match found {
        Some((state, root)) if state == "bound" => Ok(Some(root.into())),
        _ => Ok(None),
    }
}

pub fn assignment_for_receipt(
    db: &Connection,
    task: &str,
    checkout: &serde_json::Value,
) -> CoreResult<Option<String>> {
    if !installed(db)? || checkout["id"].is_null() {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT assignment_ref FROM assignment_worktrees
         WHERE task_id=? AND json_extract(plan_json,'$.id')=?",
            (task, checkout["id"].as_str()),
            |r| r.get(0),
        )
        .optional()?)
}

fn checkpoint_checkout(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    epoch: i64,
) -> CoreResult<Option<Worktree>> {
    if !installed(db)? {
        return Ok(None);
    }
    let row: Option<(String, i64, String, String, Option<String>, String)> = db
        .query_row(
            "SELECT w.node_id,w.owner_epoch,w.state,w.plan_json,w.witness_json,t.project_root
             FROM assignment_worktrees w JOIN tasks t ON t.id=w.task_id
             WHERE w.task_id=? AND w.revision=? AND w.assignment_ref=?",
            (task, revision, assignment),
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((bound_node, bound_epoch, state, plan, witness, root)) = row else {
        if selected(db, task, assignment)? {
            return refuse("assignment_worktree_outcome_unknown");
        }
        return Ok(None);
    };
    if bound_epoch != epoch || bound_node != node || state != "bound" {
        return refuse("assignment_worktree_stale");
    }
    let worktree: Worktree = serde_json::from_str(&plan)?;
    let witness: Witness = serde_json::from_str(
        &witness.ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?,
    )?;
    worktree.verify_initial(Path::new(&root), &witness)?;
    if !checkout::integration::clean_target_index(&worktree.path)? {
        return refuse("assignment_worktree_conflict");
    }
    Ok(Some(worktree))
}

fn checkpoint_observation(worktree: &Worktree) -> CoreResult<serde_json::Value> {
    let observed = checkout::integration::Transfer::observe(&worktree.path, &worktree.base_sha)?;
    Ok(json!({"checkout_id":worktree.id,"base":worktree.base_sha,"patch_digest":observed.digest()}))
}

fn verify_unlaunched_checkpoint(
    db: &Connection,
    task: &str,
    revision: i64,
    assignment: &str,
    epoch: i64,
) -> CoreResult<()> {
    let expected: Option<(String, String)> = db.query_row(
        "SELECT json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.checkpoint')
         FROM runtime_events e WHERE e.task_id=?1 AND e.type='ASSIGNMENT_WORKTREE_REBOUND'
           AND e.actor='runtime' AND json_extract(e.payload_json,'$.revision')=?2
           AND json_extract(e.payload_json,'$.assignment_ref')=?3
           AND json_extract(e.payload_json,'$.owner_epoch')=?4
           AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
               WHERE p.task_id=e.task_id AND p.idempotency_key=?3)
         ORDER BY e.id DESC LIMIT 1", (task, revision, assignment, epoch),
        |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?;
    if let Some((node, checkpoint)) = expected {
        let Some(worktree) = checkpoint_checkout(db, task, revision, &node, assignment, epoch)?
        else {
            return refuse("assignment_worktree_stale");
        };
        if checkpoint_observation(&worktree)?
            != serde_json::from_str::<serde_json::Value>(&checkpoint)?
        {
            return refuse("assignment_worktree_outcome_unknown");
        }
    }
    Ok(())
}

pub(crate) fn checkpoint_available(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    epoch: i64,
) -> CoreResult<()> {
    if let Some(worktree) = checkpoint_checkout(db, task, revision, node, assignment, epoch)? {
        checkpoint_observation(&worktree)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn settled_checkpoint(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    attempt: &str,
    channel: &str,
    epoch: i64,
) -> CoreResult<serde_json::Value> {
    let Some(worktree) = checkpoint_checkout(db, task, revision, node, assignment, epoch)? else {
        return Ok(serde_json::Value::Null);
    };
    let settled: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN trusted_channels c
           ON c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id AND c.task_id=p.task_id
         JOIN capacity_reservations r ON r.task_id=p.task_id AND r.attempt_id=p.attempt_id
         WHERE p.task_id=? AND p.idempotency_key=? AND p.attempt_id=? AND p.channel_id=?
           AND p.owner_epoch=? AND c.owner_epoch=p.owner_epoch AND c.revoked_at IS NOT NULL
           AND c.assignment_id=p.idempotency_key AND c.role='worker'
           AND p.status='terminated' AND r.assignment_ref=p.idempotency_key
           AND r.kind='worker' AND r.state='released' AND r.release_observation='process_exited')
         AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
           LEFT JOIN capacity_reservations r ON r.task_id=p.task_id AND r.attempt_id=p.attempt_id
           WHERE p.task_id=?1 AND p.idempotency_key=?2
             AND (p.attempt_id!=?3 OR p.status!='terminated' OR r.state IS NOT 'released'
               OR r.assignment_ref IS NOT ?2
               OR EXISTS(SELECT 1 FROM attempt_process_registry q
                   WHERE q.task_id=p.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)))",
        (task, assignment, attempt, channel, epoch), |r| r.get(0),
    )?;
    if !settled {
        return refuse("assignment_worktree_not_settled");
    }
    checkpoint_observation(&worktree)
}

/// Transfer custody without replaying Git or granting the predecessor access.
/// The parked checkpoint binds the exact on-disk contents before a new claim.
#[allow(clippy::too_many_arguments)]
pub(crate) fn rebind_checkpoint(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
    predecessor: &str,
    successor: &str,
    epoch: i64,
    checkpoint: &serde_json::Value,
) -> CoreResult<()> {
    let Some(worktree) = checkpoint_checkout(db, task, revision, node, predecessor, epoch)? else {
        return if checkpoint.is_null() {
            Ok(())
        } else {
            refuse("assignment_worktree_stale")
        };
    };
    if checkpoint_observation(&worktree)? != *checkpoint || predecessor == successor {
        return refuse("assignment_worktree_outcome_unknown");
    }
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(ownership::OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    if active_execution(db, task, &owner, successor)? != revision {
        return refuse("assignment_worktree_stale");
    }
    require_unlaunched(db, task, successor)?;
    let updated = db.execute(
        "UPDATE assignment_worktrees SET assignment_ref=?1,owner_epoch=?2
         WHERE task_id=?3 AND revision=?4 AND node_id=?5 AND assignment_ref=?6 AND owner_epoch=?7
           AND state='bound' AND EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=?3
             AND n.revision=?4 AND n.node_id=?5 AND n.assignment_ref=?1)",
        (
            successor,
            owner.epoch,
            task,
            revision,
            node,
            predecessor,
            epoch,
        ),
    )?;
    if updated != 1 {
        return refuse("assignment_worktree_stale");
    }
    event_tx(
        db,
        task,
        "ASSIGNMENT_WORKTREE_REBOUND",
        json!({
            "revision":revision,"node":node,"checkout_id":worktree.id,
            "predecessor_assignment":predecessor,"assignment_ref":successor,
            "predecessor_epoch":epoch,"owner_epoch":owner.epoch,"checkpoint":checkpoint,
        }),
    )?;
    Ok(())
}

pub(crate) fn retains_checkpoint(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    if !installed(db)? {
        return Ok(false);
    }
    Ok(parked_bound_assignment(db, task, revision, node)?.is_some())
}

fn parked_bound_assignment(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<String>> {
    let has_bound: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees WHERE task_id=? AND revision=?
         AND node_id=? AND state='bound')",
        (task, revision, node),
        |r| r.get(0),
    )?;
    if !has_bound {
        return Ok(None);
    }
    let Some(predecessor) =
        crate::lifecycle::waits::dependency::parked_predecessor(db, task, revision, node)?
    else {
        return Ok(None);
    };
    let exact: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees WHERE task_id=? AND revision=?
         AND node_id=? AND assignment_ref=? AND state='bound')",
        (task, revision, node, &predecessor),
        |r| r.get(0),
    )?;
    Ok(exact.then_some(predecessor))
}

pub(crate) fn checkpoint_claim_ready(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    let wait = crate::lifecycle::waits::projection_tx(db, task)?
        .into_iter()
        .rev()
        .find(|wait| {
            wait["kind"] == "dependency"
                && wait["status"] == "parked"
                && wait["decision"] == "linked"
                && wait["revision"] == revision
                && wait["node_id"] == node
        })
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    let predecessor = crate::lifecycle::waits::field(&wait, "assignment_ref")?;
    let wait_id = crate::lifecycle::waits::field(&wait, "wait_id")?;
    let epoch = wait["owner_epoch"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    let outcome =
        checkpoint_checkout(db, task, revision, node, predecessor, epoch).and_then(|binding| {
            let worktree = binding.ok_or(CoreError::Refused("assignment_worktree_stale"))?;
            if checkpoint_observation(&worktree)? != wait["checkout_checkpoint"] {
                return refuse("assignment_worktree_outcome_unknown");
            }
            Ok(())
        });
    let code = match outcome {
        Ok(()) => return Ok(true),
        Err(CoreError::Refused(code)) => code,
        Err(CoreError::Io(_)) => "worktree_unavailable",
        Err(error) => return Err(error),
    };
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_CHECKPOINT_BLOCKED'
           AND json_extract(payload_json,'$.wait_id')=? AND json_extract(payload_json,'$.reason')=?)",
        (task, wait_id, code), |row|row.get(0),
    )?;
    if !recorded {
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_CHECKPOINT_BLOCKED",
            json!({
                "revision":revision,"node":node,"assignment_ref":predecessor,"wait_id":wait_id,"reason":code,
            }),
        )?;
    }
    Ok(false)
}

/// Find the exact producer's canonical file observation for the current
/// continuation. The caller must compare the bytes before delivering them.
fn dependency_file_digest(
    db: &Connection,
    identity: &crate::channels::Identity,
    wait_id: &str,
    path: &str,
) -> CoreResult<String> {
    let task = &identity.task;
    let unavailable = || CoreError::Refused("dependency_result_file_unavailable");
    let assignment = identity.assignment.as_deref().ok_or_else(unavailable)?;
    if identity.role != "worker" || identity.stage.as_deref() != Some("execution") {
        return Err(unavailable());
    }
    let (revision, node): (i64, String) = db
        .query_row(
            "SELECT n.revision,n.node_id FROM runtime_nodes n JOIN runtime_tasks t
           ON t.task_id=n.task_id AND t.revision=n.revision
         JOIN assignment_worktrees w ON w.task_id=n.task_id AND w.revision=n.revision
           AND w.node_id=n.node_id AND w.assignment_ref=n.assignment_ref
         WHERE n.task_id=? AND n.assignment_ref=? AND w.owner_epoch=?
           AND n.status='running' AND w.state='bound' AND t.state='EXECUTING'",
            (task, assignment, identity.epoch),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(unavailable)?;
    let wait = crate::lifecycle::waits::projection_tx(db, task)?
        .into_iter()
        .find(|wait| {
            wait["kind"] == "dependency"
                && wait["status"] == "continued"
                && wait["wait_id"] == wait_id
                && wait["revision"] == revision
                && wait["node_id"] == node
                && wait["resumed_assignment"] == assignment
        })
        .ok_or_else(unavailable)?;
    let producer = wait["producer_result"]["assignment_ref"]
        .as_str()
        .ok_or_else(unavailable)?;
    let completed = wait["producer_result"]["event_id"]
        .as_i64()
        .ok_or_else(unavailable)?;
    let file: Option<String> = db.query_row(
        "SELECT p.value FROM assignment_worktrees w JOIN runtime_events e
           ON e.id=w.integrated_event AND e.task_id=w.task_id
           JOIN json_each(e.payload_json,'$.path_hashes') p
         WHERE w.task_id=? AND w.revision=? AND w.assignment_ref=? AND w.state='integrated'
           AND e.type='ASSIGNMENT_WORKTREE_INTEGRATED' AND e.actor='runtime' AND e.id>? AND p.key=?",
        (task, revision, producer, completed, path), |r|r.get(0),
    ).optional()?;
    if let Some(file) = file {
        return Ok(file);
    }
    canonical_producer_file_digest(db, task, revision, producer, completed, path)?
        .ok_or_else(unavailable)
}

pub fn dependency_file_binding(
    store: &Store,
    db: &Connection,
    identity: &crate::channels::Identity,
    wait: &str,
    path: &str,
) -> CoreResult<(std::path::PathBuf, String)> {
    let digest = dependency_file_digest(db, identity, wait, path)?;
    let task = &identity.task;
    let owner = db
        .query_row(
            "SELECT owner_ref FROM task_owners WHERE task_id=? AND epoch=?",
            (task, identity.epoch),
            |r| {
                Ok(ownership::OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: identity.epoch,
                })
            },
        )
        .optional()?
        .ok_or(CoreError::Refused("dependency_result_file_unavailable"))?;
    let sprint = sprint::cohort(db, task)?;
    let root = destination(store, db, task, &owner, sprint.as_ref())?;
    Ok((root, digest))
}

fn canonical_producer_file_digest(
    db: &Connection,
    task: &str,
    revision: i64,
    producer: &str,
    completed: i64,
    path: &str,
) -> CoreResult<Option<String>> {
    Ok(db.query_row(
        "SELECT json_extract(e.payload_json,'$.sha256') FROM runtime_events e
         JOIN trusted_channels c ON c.task_id=e.task_id
           AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         WHERE e.task_id=?1 AND e.type='NATIVE_PROJECT_WRITTEN' AND e.actor='runtime' AND e.id<?2
           AND c.assignment_id=?3 AND c.role='worker'
           AND json_extract(e.payload_json,'$.path')=?4 AND json_extract(e.payload_json,'$.revision')=?5
           AND json_type(e.payload_json,'$.checkout') IS NULL
           AND NOT EXISTS(SELECT 1 FROM task_workspaces tw WHERE tw.task_id=e.task_id)
           AND NOT EXISTS(SELECT 1 FROM assignment_worktrees w
               WHERE w.task_id=e.task_id AND w.revision=?5 AND w.assignment_ref=c.assignment_id)
         ORDER BY e.id DESC LIMIT 1",
        (task, completed, producer, path, revision), |r|r.get(0),
    ).optional()?)
}

fn target_has_only_dependency_writes(
    db: &Connection,
    task: &str,
    revision: i64,
    assignment: &str,
    target: &checkout::integration::Transfer,
    history: Option<&serde_json::Value>,
) -> CoreResult<bool> {
    let Some(node): Option<String> = db
        .query_row(
            "SELECT node_id FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=?",
            (task, revision, assignment),
            |r| r.get(0),
        )
        .optional()?
    else {
        return Ok(false);
    };
    let baseline: BTreeMap<String, (u32, String)> = if let Some(history) = history {
        let Some(fingerprints) = history.get("target_fingerprints") else {
            return Ok(false);
        };
        serde_json::from_value(fingerprints.clone())?
    } else {
        BTreeMap::new()
    };
    if baseline
        .keys()
        .any(|path| !target.fingerprints().contains_key(path))
    {
        return Ok(false);
    }
    let waits = crate::lifecycle::waits::projection_tx(db, task)?;
    let mut lineage = db.prepare(
        "WITH RECURSIVE prior(ref) AS (
           SELECT ?4 UNION SELECT json_extract(e.payload_json,'$.predecessor_assignment')
           FROM runtime_events e JOIN prior ON json_extract(e.payload_json,'$.assignment_ref')=prior.ref
           WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='ASSIGNMENT_WORKTREE_REBOUND'
             AND json_extract(e.payload_json,'$.revision')=?2 AND json_extract(e.payload_json,'$.node')=?3
             AND json_extract(e.payload_json,'$.checkout_id')=(
               SELECT json_extract(w.plan_json,'$.id') FROM assignment_worktrees w
               WHERE w.task_id=?1 AND w.revision=?2 AND w.node_id=?3 AND w.assignment_ref=?4)
         ) SELECT ref FROM prior",
    )?;
    let lineage = lineage
        .query_map((task, revision, &node, assignment), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    let producers: Vec<_> = waits
        .iter()
        .filter(|w| {
            w["kind"] == "dependency"
                && w["status"] == "continued"
                && w["revision"] == revision
                && w["node_id"] == node
                && w["resumed_assignment"]
                    .as_str()
                    .is_some_and(|assignment| lineage.contains(assignment))
        })
        .filter_map(|w| {
            Some((
                w["producer_result"]["assignment_ref"].as_str()?,
                w["producer_result"]["event_id"].as_i64()?,
            ))
        })
        .collect();
    if producers.is_empty() {
        return Ok(false);
    }
    for (path, fingerprint) in target.fingerprints() {
        if baseline.get(path) == Some(fingerprint) {
            continue;
        }
        let mode_matches = baseline.get(path).map_or_else(
            || target.preserves_base_mode(path),
            |original| original.0 == fingerprint.0,
        );
        if !mode_matches {
            return Ok(false);
        }
        let mut matched = false;
        for (producer, completed) in &producers {
            if canonical_producer_file_digest(db, task, revision, producer, *completed, path)?
                .as_deref()
                == Some(&fingerprint.1)
            {
                matched = true;
                break;
            }
        }
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Receipt identity for a worker result only. Review and verification continue
/// to resolve the task checkout after integration.
pub(crate) fn worker_receipt_matches(
    db: &Connection,
    task: &str,
    channel: &str,
    receipt: &serde_json::Value,
) -> CoreResult<Option<bool>> {
    if !installed(db)? {
        return Ok(None);
    }
    let row: Option<(String, String, i64)> = db
        .query_row(
            "SELECT w.plan_json,t.project_root,w.owner_epoch FROM assignment_worktrees w
         JOIN trusted_channels c ON c.task_id=w.task_id AND c.assignment_id=w.assignment_ref
          AND c.owner_epoch=w.owner_epoch
         JOIN tasks t ON t.id=w.task_id
         WHERE w.task_id=? AND c.channel_id=? AND w.witness_json IS NOT NULL",
            (task, channel),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((plan, logical, epoch)) = row else {
        return Ok(None);
    };
    let worktree: Worktree = serde_json::from_str(&plan)?;
    let cwd = receipt["cwd"].as_str().map(Path::new);
    Ok(Some(
        receipt["checkout"] == super::receipt_binding(&worktree, Path::new(&logical), epoch)
            && cwd.is_some_and(|cwd| {
                cwd.strip_prefix(&worktree.path).is_ok_and(|tail| {
                    tail.components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                })
            }),
    ))
}

/// A completed node is not a satisfied dependency while its patch lives in its
/// isolated checkout. A replacement cannot start in another checkout while its
/// predecessor attempt or an earlier revision has unsettled checkout effects.
pub(crate) fn pending_dependencies(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    if !installed(db)? {
        return Ok(false);
    }
    let predecessor = parked_bound_assignment(db, task, revision, node)?;
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees w
         WHERE w.task_id=?1 AND w.state!='integrated' AND
           (w.revision!=?2 OR (w.node_id=?3 AND (w.assignment_ref IS NOT ?4 OR w.state!='bound')) OR w.node_id IN
              (SELECT dep.value FROM runtime_nodes next, json_each(next.dependencies_json) dep
               WHERE next.task_id=?1 AND next.revision=?2 AND next.node_id=?3))
        )",
        (task, revision, node, predecessor),
        |r| r.get(0),
    )?)
}

fn completed_scope(
    db: &Connection,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    expected_state: &str,
    preserved_conflict: bool,
) -> CoreResult<(i64, Worktree, Witness, Vec<String>)> {
    let (revision, scope, plan, witness): (i64, String, String, String) = db.query_row(
        "SELECT n.revision,n.scope_json,w.plan_json,w.witness_json
         FROM runtime_nodes n JOIN runtime_tasks t
           ON t.task_id=n.task_id AND t.revision=n.revision
         JOIN assignment_worktrees w
           ON w.task_id=n.task_id AND w.revision=n.revision AND w.assignment_ref=n.assignment_ref
         JOIN task_owners o ON o.task_id=n.task_id
         WHERE n.task_id=?1 AND n.assignment_ref=?2 AND o.owner_ref=?3 AND o.epoch=?4
           AND (w.owner_epoch=o.epoch OR (?6 AND w.owner_epoch<o.epoch))
           AND w.state=?5 AND t.state='EXECUTING'
           AND n.stage='execution' AND n.status='completed' AND n.result_json IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM pending_deletions WHERE task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=t.task_id)
           AND EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations c
               ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
              WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                AND p.owner_epoch=w.owner_epoch AND c.assignment_ref=n.assignment_ref
                AND p.status='terminated' AND c.state='released' AND c.release_observation='process_exited')
           AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
              LEFT JOIN capacity_reservations c ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
              WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                AND (p.status!='terminated' OR c.state IS NOT 'released'
                  OR c.assignment_ref IS NOT n.assignment_ref
                  OR EXISTS(SELECT 1 FROM attempt_process_registry q
                      WHERE q.task_id=p.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)))",
        (task, assignment, &owner.owner, owner.epoch, expected_state, preserved_conflict),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional()?.ok_or(CoreError::Refused("assignment_worktree_not_settled"))?;
    Ok((
        revision,
        serde_json::from_str(&plan)?,
        serde_json::from_str(&witness)?,
        policy::effective_scope_tx(db, task, Some(assignment), &scope)?,
    ))
}

fn require_not_denied(db: &Connection, task: &str, paths: &[String]) -> CoreResult<()> {
    let denials = crate::lifecycle::steering::denials(db, task)?;
    if paths
        .iter()
        .any(|p| denials.iter().any(|deny| policy::overlaps(p, deny)))
    {
        return refuse("assignment_worktree_outside_scope");
    }
    Ok(())
}

fn is_literal_tracked_file_candidate(root: &Path, relative: &str) -> bool {
    use crate::store::owner_file_leases::RelativePath;
    if relative.contains(['*', '?', '[']) || RelativePath::new(relative).is_err() {
        return false;
    }
    let mut path = root.to_path_buf();
    let mut parts = relative.split('/').peekable();
    while let Some(part) = parts.next() {
        path.push(part);
        let Ok(metadata) = path.symlink_metadata() else {
            return false;
        };
        if parts.peek().is_none() {
            return metadata.is_file();
        }
        if !metadata.is_dir() {
            return false;
        }
    }
    false
}

/// Retained exact conflict input for the current plan. A generic integration
/// failure or an unexpected target version cannot create a resolver input.
pub fn active_conflict(db: &Connection, task: &str) -> CoreResult<Option<serde_json::Value>> {
    if !installed(db)? {
        return Ok(None);
    }
    let raw: Option<String> = db
        .query_row(
            "SELECT e.payload_json FROM runtime_events e
         JOIN assignment_worktrees w ON w.task_id=e.task_id AND w.state='bound'
           AND w.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
           AND w.owner_epoch=json_extract(e.payload_json,'$.source_owner_epoch')
         JOIN runtime_tasks t ON t.task_id=w.task_id AND t.revision=w.revision
         JOIN task_owners o ON o.task_id=w.task_id AND o.epoch>=w.owner_epoch
         WHERE e.task_id=? AND e.type='ASSIGNMENT_WORKTREE_CONFLICT'
         ORDER BY e.id LIMIT 1",
            [task],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

/// Read a page from the exact retained base, target, or worker version.
pub fn read_conflict(
    store: &Store,
    db: &Connection,
    task: &str,
    conflict_id: &str,
    path: &str,
    side: &str,
    offset: usize,
    byte_limit: usize,
) -> CoreResult<serde_json::Value> {
    let conflict = active_conflict(db, task)?
        .filter(|value| value["conflict_id"] == conflict_id)
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    let file = conflict["files"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|file| file["path"] == path)
        .ok_or(CoreError::Refused("assignment_worktree_conflict_path"))?;
    let assignment = conflict["assignment_ref"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |row| {
            Ok(ownership::OwnerEpoch {
                owner: row.get(0)?,
                epoch: row.get(1)?,
            })
        },
    )?;
    let sprint = sprint::cohort(db, task)?;
    let target = destination(store, db, task, &owner, sprint.as_ref())?;
    let target = target.as_path();
    let (plan, witness): (String, String) = db.query_row(
        "SELECT plan_json,witness_json FROM assignment_worktrees
         WHERE task_id=? AND assignment_ref=? AND state='bound'",
        (task, assignment),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let source: Worktree = serde_json::from_str(&plan)?;
    let witness: Witness = serde_json::from_str(&witness)?;
    if conflict["source_checkout_id"] != source.id
        || conflict["base"] != source.base_sha
        || conflict["target_root_sha256"] != crate::digest(target.as_os_str().as_encoded_bytes())
    {
        return refuse("assignment_worktree_conflict_changed");
    }
    if let Some(sprint) = &sprint {
        sprint.require_target(target, &source.base_sha)?;
    }
    source.verify(store.key().checkout_root(), &witness)?;
    let (root, base, hash) = match side {
        "base" => (target, Some(source.base_sha.as_str()), &file["base_sha256"]),
        "target" => (target, None, &file["target_sha256"]),
        "source" => (source.path.as_path(), None, &file["source_sha256"]),
        _ => return refuse("assignment_worktree_conflict_side"),
    };
    let hash = hash
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    let text = checkout::integration::conflict_version(root, path, base, hash)?;
    let total = text.chars().count();
    if offset > total || !(4..=crate::lifecycle::shared_conflict::PAGE_BYTES).contains(&byte_limit)
    {
        return refuse("assignment_worktree_conflict_offset");
    }
    let mut content = String::new();
    let mut end = offset;
    for ch in text.chars().skip(offset) {
        if content.len() + ch.len_utf8() > byte_limit {
            break;
        }
        content.push(ch);
        end += 1;
    }
    Ok(json!({
        "conflict_id":conflict_id,"path":path,"side":side,"sha256":hash,
        "offset":offset,"total_characters":total,"next_offset":(end < total).then_some(end),
        "complete":end == total,"content":content
    }))
}

/// Finalization reuses the ordinary integration intent and readback after the
/// conflict resolver submits the exact set of merged contents.
pub fn finalize_conflict(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    conflict: &serde_json::Value,
    resolutions: &serde_json::Value,
) -> CoreResult<()> {
    let assignment = conflict["assignment_ref"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    let resolved = resolutions
        .as_object()
        .ok_or(CoreError::Refused("assignment_worktree_invalid_resolution"))?;
    let expected_paths = conflict["paths"]
        .as_array()
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    if resolved.len() != expected_paths.len()
        || !resolved
            .keys()
            .all(|path| expected_paths.iter().any(|expected| expected == path))
        || resolved.values().any(|value| {
            value
                .as_str()
                .is_none_or(|text| text.len() > 4 * 1024 * 1024 || text.contains('\0'))
        })
    {
        return refuse("assignment_worktree_invalid_resolution");
    }
    integrate_inner(
        store,
        task,
        owner,
        assignment,
        Some((conflict, resolutions)),
    )
}

/// Apply a witnessed assignment's ordinary tracked modifications to the task's
/// canonical checkout. Conflicts discovered by preflight leave both checkouts
/// intact. Ambiguous post-intent effects are never replayed.
pub fn integrate(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
) -> CoreResult<()> {
    integrate_inner(store, task, owner, assignment, None)
}

fn integrate_inner(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    resolution: Option<(&serde_json::Value, &serde_json::Value)>,
) -> CoreResult<()> {
    use checkout::integration::{clean_target_index, Transfer};
    let logical = store.key().checkout_root();
    let ((revision, source, witness, scope), sprint, target) = store.read(|db| {
        // A replacement owner can reconcile a witnessed text conflict.
        let sprint = sprint::cohort(db, task)?;
        let target = destination(store, db, task, owner, sprint.as_ref())?;
        let completed =
            completed_scope(db, task, owner, assignment, "bound", resolution.is_some())?;
        Ok((completed, sprint, target))
    })?;
    let target = target.as_path();
    let root = target
        .to_str()
        .ok_or(CoreError::Refused("invalid_project"))?;
    if let Some(sprint) = &sprint {
        sprint.require_target(target, &source.base_sha)?;
    }
    source.verify(logical, &witness)?;
    let patch = Transfer::observe(&source.path, &source.base_sha)?;
    let paths: Vec<String> = patch.paths().map(str::to_owned).collect();
    // This transport accepts literal file/directory scopes. An ambiguous scope
    // must be resolved by the ordinary shared-checkout route before isolation.
    if paths.iter().any(|path| {
        !scope.iter().any(|raw| {
            raw == "."
                || crate::store::owner_file_leases::RelativePath::new(raw).is_ok()
                    && !raw.contains(['*', '?', '['])
                    && Path::new(path).starts_with(raw)
        })
    }) {
        return refuse("assignment_worktree_outside_scope");
    }

    let started = std::time::Instant::now();
    let prepared = store.write(|db| {
        let (current, _, _, _) = completed_scope(db, task, owner, assignment, "bound", resolution.is_some())?;
        if current != revision || integration_holder(db, root)?.is_some() {
            return refuse("assignment_worktree_target_busy");
        }
        policy::require_assignment_integration(db, task, root, &paths)?;
        require_not_denied(db, task, &paths)?;
        let history: Option<(String, String)> = if let Some(sprint) = &sprint {
            sprint.require_target(target, &source.base_sha)?;
            if sprint.conflict_holder(db, task)? {
                return refuse("assignment_worktree_target_busy");
            }
            sprint::history(db, task, sprint)?
        } else {
            db.query_row(
            "SELECT w.integrated_digest,e.payload_json FROM assignment_worktrees w
             JOIN runtime_events e ON e.id=w.integrated_event AND e.task_id=w.task_id
             WHERE w.task_id=? AND w.state='integrated' ORDER BY w.integrated_event DESC LIMIT 1",
            [task], |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional()?
        };
        let expected = history.as_ref().map(|(digest, _)| digest);
        let before = Transfer::observe(target, &source.base_sha)?;
        if !before.can_combine(&patch) {
            return refuse("assignment_worktree_unsupported_patch");
        }
        if !clean_target_index(target)? {
            return refuse("assignment_worktree_conflict");
        }
        if expected.map_or(before.count() != 0, |digest| before.digest() != *digest) {
            let history = history.as_ref().map(|(_, raw)| serde_json::from_str(raw)).transpose()?;
            if sprint.is_some() || !target_has_only_dependency_writes(db, task, revision, assignment, &before, history.as_ref())? {
                return refuse("assignment_worktree_conflict");
            }
        }
        if let Some((conflict, resolved)) = resolution {
            if active_conflict(db, task)?.as_ref() != Some(conflict)
                || crate::lifecycle::shared_conflict::settled_resolution(db, task, conflict)?.as_ref()
                    != Some(resolved)
                || conflict["source_digest"] != patch.digest()
                || conflict["actual_target_digest"] != before.digest()
                || conflict["source_checkout_id"] != source.id
                || conflict["target_root_sha256"] != crate::digest(target.as_os_str().as_encoded_bytes())
            {
                return refuse("assignment_worktree_conflict_changed");
            }
        }
        let merged = if patch.has_overlap(&before) {
            match patch.prepare_merge(target, &source.path, &source.base_sha, &before,
                resolution.and_then(|(_, resolved)| resolved.as_object()))? {
                Ok(merged) => Some(merged),
                Err(conflicts) => {
                    if resolution.is_some() {
                        return refuse("assignment_worktree_conflict_changed");
                    }
                    let conflicts_paths: Vec<_> = conflicts.iter().map(|file| &file.path).collect();
                    let mut evidence = json!({
                        "revision":revision,"assignment_ref":assignment,
                        "source_checkout_id":source.id,"source_owner_epoch":owner.epoch,
                        "target_root_sha256":crate::digest(target.as_os_str().as_encoded_bytes()),
                        "base":source.base_sha,"source_digest":patch.digest(),"actual_target_digest":before.digest(),
                        "expected_target_digest":expected,"paths":conflicts_paths,
                        "sprint_cohort":sprint.as_ref().map(|cohort| &cohort.id),
                        "source_paths":paths,"files":conflicts,
                    });
                    let fingerprint = crate::digest(&serde_json::to_vec(&json!([task, &evidence]))?);
                    // The public reference has a UUID layout so engine diagnostics
                    // preserve it. The complete digest remains in the retained event.
                    let conflict_id = format!("conflict:{}-{}-{}-{}-{}",
                        &fingerprint[..8], &fingerprint[8..12], &fingerprint[12..16],
                        &fingerprint[16..20], &fingerprint[20..32]);
                    evidence["conflict_digest"] = json!(fingerprint);
                    evidence["conflict_id"] = json!(conflict_id);
                    let recorded: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
                         AND type='ASSIGNMENT_WORKTREE_CONFLICT'
                         AND json_extract(payload_json,'$.conflict_digest')=?)",
                        (task, &fingerprint), |row| row.get(0),
                    )?;
                    if !recorded {
                        event_tx(db, task, "ASSIGNMENT_WORKTREE_CONFLICT", evidence)?;
                    }
                    return Ok(None);
                }
            }
        } else {
            None
        };
        let effect = merged.as_ref().unwrap_or(&patch);
        effect.check(target)?;
        db.execute("UPDATE assignment_worktrees SET state='integrating'
            WHERE task_id=? AND revision=? AND assignment_ref=?", (task, revision, assignment))?;
        event_tx(db, task, "ASSIGNMENT_WORKTREE_INTEGRATING", json!({"revision":revision,
            "assignment_ref":assignment,"checkout_id":source.id,"base":source.base_sha,
            "patch_digest":patch.digest(),"effect_digest":effect.digest(),"target_before":before.digest(),
            "conflict_id":resolution.map(|(conflict, _)| &conflict["conflict_id"])}))?;
        Ok(Some((before, merged)))
    })?;
    let Some((before, merged)) = prepared else {
        return refuse("assignment_worktree_conflict");
    };
    // No retry after this point. The immediate transaction stops a concurrent
    // runtime owner operation or lease admission between observation and apply.
    store.write(|db| {
        completed_scope(db, task, owner, assignment, "integrating", resolution.is_some())?;
        policy::require_assignment_integration(db, task, root, &paths)?;
        require_not_denied(db, task, &paths)?;
        if let Some((conflict, resolved)) = resolution {
            if crate::lifecycle::shared_conflict::settled_resolution(db, task, conflict)?.as_ref()
                != Some(resolved)
            {
                return refuse("assignment_worktree_conflict_changed");
            }
        }
        if let Some(sprint) = &sprint {
            if destination(store, db, task, owner, Some(sprint))? != target {
                return refuse("assignment_worktree_outcome_unknown");
            }
            sprint.require_target(target, &source.base_sha)?;
        }
        if !clean_target_index(target)?
            || Transfer::observe(target, &source.base_sha)?.digest() != before.digest()
        {
            return refuse("assignment_worktree_outcome_unknown");
        }
        source.verify(logical, &witness)?;
        if Transfer::observe(&source.path, &source.base_sha)?.digest() != patch.digest() {
            return refuse("assignment_worktree_outcome_unknown");
        }
        let effect = merged.as_ref().unwrap_or(&patch);
        effect.apply_to(target)?;
        let after = Transfer::observe(target, &source.base_sha)?;
        if !clean_target_index(target)? || !after.matches_combined(&before, effect, &patch)
        {
            return refuse("assignment_worktree_outcome_unknown");
        }
        let after_digest = after.digest();
        let event = event_tx(db, task, "ASSIGNMENT_WORKTREE_INTEGRATED", json!({
            "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,
            "base":source.base_sha,"target_after":after_digest,"paths":paths,
            "path_hashes":after.path_hashes_after(&patch),
            "target_fingerprints":after.fingerprints(),
            "sprint_cohort":sprint.as_ref().map(|cohort| &cohort.id),
            "sprint_target":sprint.as_ref().map(|_| crate::digest(root.as_bytes())),
            "three_way":merged.is_some(),"elapsed_ms":started.elapsed().as_millis().max(1) as u64,
            "conflict_id":resolution.map(|(conflict, _)| &conflict["conflict_id"])
        }))?;
        let updated = db.execute("UPDATE assignment_worktrees SET state='integrated',integrated_digest=?,integrated_event=?
             WHERE task_id=? AND revision=? AND assignment_ref=? AND state='integrating'",
            (after_digest, event, task, revision, assignment))?;
        if updated != 1 {
            return refuse("assignment_worktree_outcome_unknown");
        }
        Ok(())
    })
}

fn integration_candidates(db: &Connection, task: &str) -> CoreResult<Vec<String>> {
    if !installed(db)? {
        return Ok(Vec::new());
    }
    let mut sql = db.prepare(
        "SELECT w.assignment_ref FROM assignment_worktrees w
             JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
               AND n.assignment_ref=w.assignment_ref
             JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
             WHERE w.task_id=? AND w.state='bound' AND n.status='completed'
             ORDER BY w.rowid",
    )?;
    let rows = sql
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Avoid taking the repository lock when the batch has no completed checkout.
pub fn has_integration_candidates(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(!integration_candidates(db, task)?.is_empty())
}

/// Recheck process-exit evidence and custody for every completed checkout.
pub fn integrate_ready(store: &Store, task: &str, owner: &ownership::OwnerEpoch) -> CoreResult<()> {
    if let Some(conflict) = store.read(|db| active_conflict(db, task))? {
        let resolution = store.read(|db| {
            crate::lifecycle::shared_conflict::settled_resolution(db, task, &conflict)
        })?;
        let Some(resolution) = resolution else {
            // Keep the entire canonical target observed at detection stable
            // until the resolver settles. Other isolated peers can finish.
            return Ok(());
        };
        finalize_conflict(store, task, owner, &conflict, &resolution)?;
    }
    let ready = store.read(|db| integration_candidates(db, task))?;
    let mut deferred = None;
    for assignment in ready {
        match integrate(store, task, owner, &assignment) {
            Err(error) if error.code() == "assignment_worktree_not_settled" => {
                deferred = Some(error);
            }
            Err(error)
                if error.code() == "assignment_worktree_conflict"
                    && store.read(|db| active_conflict(db, task))?.is_some() =>
            {
                return Ok(());
            }
            result => result?,
        }
    }
    deferred.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};
    use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("cw-assignments-{}", uuid::Uuid::new_v4().simple()));
            fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let output = std::process::Command::new("/usr/bin/git")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(root)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?}: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn setup(fixture: &Fixture) -> (Store, PathBuf, ownership::OwnerEpoch) {
        let root = fixture.0.join("project");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        fs::write(root.join("alpha.txt"), "base alpha\n").unwrap();
        fs::write(root.join("beta.txt"), "base beta\n").unwrap();
        fs::write(root.join(".gitignore"), "/.cortex-dev/\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "Base"]);
        let worktrees = fixture.0.join("worktrees");
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&worktrees)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("fixture", "Exercise checkout custody", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='fixture'", [])?;
            for (node, assignment, file) in [("first","a1","alpha.txt"), ("second","a2","beta.txt")] {
                db.execute("INSERT INTO runtime_nodes VALUES ('fixture',1,?,'worker-backend-dev','Work','[]',?,
                    'execution','running',?,NULL)", (node, json!([file]).to_string(), assignment))?;
            }
            db.execute("INSERT INTO runtime_nodes VALUES ('fixture',1,'dependent','worker-backend-dev','Work',
                '[\"first\"]','[\"next.txt\"]','execution','pending',NULL,NULL)", [])?;
            Ok(())
        }).unwrap();
        (store, worktrees, owner)
    }

    /// The Git and custody operations are real. Worker observations use the
    /// settled records of this offline fixture without launching a model.
    fn settle(store: &Store, assignment: &str) {
        let attempt = format!("attempt-{assignment}");
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE assignment_ref=?",
                [assignment])?;
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                VALUES (?,'fixture',?,'worker-backend-dev','ready','terminated',1,'now','now')",
                (assignment, &attempt))?;
            db.execute("INSERT INTO capacity_reservations VALUES
                (?,'fixture','fixture',?,?,'worker','released','now','now','process_exited')",
                (&attempt, assignment, &attempt))?;
            Ok(())
        }).unwrap();
    }

    fn sprint_pair(store: &Store) -> (ownership::OwnerEpoch, serde_json::Value) {
        let root = store.key().checkout_root();
        git(root, &["checkout", "-qb", "sprint"]);
        fs::write(
            root.join("alpha.txt"),
            "first\nunchanged\nunchanged\nunchanged\nlast\n",
        )
        .unwrap();
        git(root, &["commit", "-qam", "Sprint base"]);
        let head = checkout::rework_base(root, Some("sprint"), true).unwrap();
        let other = TaskMachine::new(store)
            .create("peer", "Independent sprint member", "owner")
            .unwrap();
        let event = json!({"sprint_id":"sprint","batch_id":"batch","members":["draft-one","draft-two"],
                           "cohort":{"id":"batch","branch":"sprint","head":head}});
        store.write(|db| {
            db.execute("INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)", [root.to_str().unwrap()])?;
            for (runtime, draft, execution, session) in [
                ("fixture","draft-one","one","session-one"), ("peer","draft-two","two","session-two"),
            ] {
                db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                    VALUES (?,'project','draft',?,'now')", (draft,execution))?;
                db.execute("INSERT INTO workspace_executions VALUES (?,?,?,?,1,1,'now')",
                    (execution,draft,runtime,session))?;
                event_tx(db, runtime, "SPRINT_PARALLEL_ADMITTED", event.clone())?;
            }
            db.execute("DELETE FROM runtime_nodes WHERE task_id='fixture' AND node_id!='first'", [])?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'write','worker-backend-dev','Edit','[]',
                    ?,'execution','running','peer-a',NULL)", [json!(["alpha.txt"]).to_string()])?;
            Ok(())
        }).unwrap();
        (other, event)
    }

    fn settle_sprint_peer(store: &Store) {
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                VALUES ('peer-a','peer','peer-attempt','worker-backend-dev','ready','terminated',1,'now','now')", [])?;
            db.execute("INSERT INTO capacity_reservations VALUES
                ('peer-attempt','peer','peer','peer-a','peer-attempt','worker','released','now','now','process_exited')", [])?;
            Ok(())
        }).unwrap();
    }

    #[test]
    fn sprint_temp_checkouts_claim_the_same_file_in_parallel() {
        struct TestHost;
        impl crate::scheduler::SchedulingPolicy for TestHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }
            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }
        let fixture = Fixture::new();
        let (store, trees, first) = setup(&fixture);
        let (second, _) = sprint_pair(&store);
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let left =
            crate::scheduler::claim_ready(&store, "fixture", &first, "native", &TestHost).unwrap();
        let right =
            crate::scheduler::claim_ready(&store, "peer", &second, "native", &TestHost).unwrap();
        assert_eq!((left.len(), right.len()), (1, 1));
        assert!(store.read(|db| selected(db, "fixture", &left[0])).unwrap());
        assert!(store.read(|db| selected(db, "peer", &right[0])).unwrap());
        let a = provision(&store, "fixture", &first, &left[0], &trees).unwrap();
        let b = provision(&store, "peer", &second, &right[0], &trees).unwrap();
        assert_ne!(a.path(), b.path());
    }

    #[test]
    fn sprint_temp_checkouts_merge_same_file_before_review() {
        let fixture = Fixture::new();
        let (store, trees, first) = setup(&fixture);
        let (second, _) = sprint_pair(&store);
        let a = provision(&store, "fixture", &first, "a1", &trees).unwrap();
        let b = provision(&store, "peer", &second, "peer-a", &trees).unwrap();
        assert_ne!(a.path(), b.path());
        fs::write(
            a.path().join("alpha.txt"),
            "FIRST\nunchanged\nunchanged\nunchanged\nlast\n",
        )
        .unwrap();
        fs::write(
            b.path().join("alpha.txt"),
            "first\nunchanged\nunchanged\nunchanged\nLAST\n",
        )
        .unwrap();
        settle(&store, "a1");
        integrate(&store, "fixture", &first, "a1").unwrap();
        assert_eq!(
            store
                .read(|db| sprint::review_peer(db, "fixture"))
                .unwrap()
                .as_deref(),
            Some("peer")
        );
        settle_sprint_peer(&store);
        integrate(&store, "peer", &second, "peer-a").unwrap();
        assert_eq!(
            store.read(|db| sprint::review_peer(db, "fixture")).unwrap(),
            None
        );
        let root = store.key().checkout_root();
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "FIRST\nunchanged\nunchanged\nunchanged\nLAST\n"
        );
        assert!(checkout::integration::clean_target_index(root).unwrap());
    }

    #[test]
    fn sprint_temp_checkouts_use_the_bound_shared_destination() {
        let fixture = Fixture::new();
        let (store, trees, first) = setup(&fixture);
        let (second, mut event) = sprint_pair(&store);
        let root = store.key().checkout_root();
        let shared = checkout::plan(root, &trees, "project", "shared", "Sprint").unwrap();
        let witness = shared.provision(root).unwrap();
        event["cohort"]["branch"] = json!(shared.branch);
        let plan = serde_json::to_string(&shared).unwrap();
        let witness = serde_json::to_string(&witness).unwrap();
        store.write(|db| {
            for (runtime, draft) in [("fixture","draft-one"), ("peer","draft-two")] {
                db.execute("INSERT INTO native_worktree_starts
                    (project_id,actor_id,request_id,draft_id,draft_version,digest,intent_version,state,
                     plan_json,witness_json,runtime_task_id)
                    VALUES ('project','owner',?1,?1,1,'fixture',1,'bound',?2,?3,?4)",
                    (draft,&plan,&witness,runtime))?;
                db.execute("INSERT INTO task_workspaces VALUES (?,?,'now')",
                    (runtime, shared.path.to_str()))?;
                event_tx(db, runtime, "SPRINT_PARALLEL_ADMITTED", event.clone())?;
            }
            Ok(())
        }).unwrap();
        let a = provision(&store, "fixture", &first, "a1", &trees).unwrap();
        let b = provision(&store, "peer", &second, "peer-a", &trees).unwrap();
        fs::write(
            a.path().join("alpha.txt"),
            "FIRST\nunchanged\nunchanged\nunchanged\nlast\n",
        )
        .unwrap();
        fs::write(
            b.path().join("alpha.txt"),
            "first\nunchanged\nunchanged\nunchanged\nLAST\n",
        )
        .unwrap();
        settle(&store, "a1");
        settle_sprint_peer(&store);
        integrate(&store, "fixture", &first, "a1").unwrap();
        integrate(&store, "peer", &second, "peer-a").unwrap();
        assert_eq!(
            fs::read_to_string(shared.path.join("alpha.txt")).unwrap(),
            "FIRST\nunchanged\nunchanged\nunchanged\nLAST\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "first\nunchanged\nunchanged\nunchanged\nlast\n"
        );
    }

    #[test]
    fn sprint_temp_checkouts_serialize_a_canonical_writer_through_finish() {
        let fixture = Fixture::new();
        let (store, _, _) = setup(&fixture);
        sprint_pair(&store);
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json=? WHERE assignment_ref='a1'", [json!(["."]).to_string()])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE assignment_ref='peer-a'", [])?;
            assert!(matches!(sprint::admission(db, "peer", 1, "write")?,
                sprint::Admission::Wait(ref holder) if holder == "fixture"));
            assert!(sprint::review_peer(db, "fixture")?.is_none());
            event_tx(db, "fixture", "SPRINT_PARALLEL_WRITER_RELEASED",
                json!({"batch_id":"batch","sprint_id":"sprint","draft_id":"draft-one"}))?;
            assert!(matches!(sprint::admission(db, "peer", 1, "write")?, sprint::Admission::Isolate));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn sprint_temp_checkouts_preserve_unexpected_owner_changes() {
        let fixture = Fixture::new();
        let (store, trees, first) = setup(&fixture);
        let (second, _) = sprint_pair(&store);
        let a = provision(&store, "fixture", &first, "a1", &trees).unwrap();
        let b = provision(&store, "peer", &second, "peer-a", &trees).unwrap();
        fs::write(a.path().join("alpha.txt"), "first effect\n").unwrap();
        fs::write(b.path().join("alpha.txt"), "preserved peer effect\n").unwrap();
        settle(&store, "a1");
        integrate(&store, "fixture", &first, "a1").unwrap();
        settle_sprint_peer(&store);
        let root = store.key().checkout_root();
        fs::write(root.join("alpha.txt"), "owner change\n").unwrap();
        assert_eq!(
            integrate(&store, "peer", &second, "peer-a")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict"
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "owner change\n"
        );
        assert_eq!(
            fs::read_to_string(b.path().join("alpha.txt")).unwrap(),
            "preserved peer effect\n"
        );
        assert!(store
            .read(|db| active_conflict(db, "peer"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn dependency_checkpoint_rebinds_exact_settled_checkout_after_reopen() {
        let fixture = Fixture::new();
        let (store, trees, old_owner) = setup(&fixture);
        let checkout = provision(&store, "fixture", &old_owner, "a1", &trees).unwrap();
        let producer = provision(&store, "fixture", &old_owner, "a2", &trees).unwrap();
        let file = checkout.path().join("alpha.txt");
        fs::write(&file, "preserved work\n").unwrap();
        fs::write(producer.path().join("beta.txt"), "producer result\n").unwrap();
        settle(&store, "a2");
        let completed = store
            .write(|db| {
                event_tx(
                    db,
                    "fixture",
                    "WORKER_COMPLETED",
                    json!({"assignment_ref":"a2","result":{"report_ref":"producer-report"}}),
                )
            })
            .unwrap();
        integrate(&store, "fixture", &old_owner, "a2").unwrap();
        settle(&store, "a1");
        let checkpoint = |db: &Connection| {
            settled_checkpoint(
                db,
                "fixture",
                1,
                "first",
                "a1",
                "attempt-a1",
                "old-channel",
                old_owner.epoch,
            )
        };
        assert_eq!(
            store.read(checkpoint).unwrap_err().code(),
            "assignment_worktree_not_settled"
        );
        store.write(|db| {
            db.execute("UPDATE delegation_provisioning SET channel_id='old-channel' WHERE idempotency_key='a1'", [])?;
            db.execute("INSERT INTO trusted_channels VALUES
                ('old-channel','hash','fixture','old-thread',NULL,'worker','a1','attempt-a1',NULL,NULL,1,'now',NULL,'now')", [])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL
                WHERE task_id='fixture' AND node_id='first'", [])?;
            let observation = checkpoint(db)?;
            event_tx(db, "fixture", "WORKER_WAIT_CHANGED", json!({
                "wait_id":"parked","task_id":"fixture","kind":"dependency","status":"parked",
                "decision":"linked","revision":1,"node_id":"first","assignment_ref":"a1",
                "checkout_checkpoint":observation,"owner_epoch":old_owner.epoch,
            }))?;
            Ok(())
        }).unwrap();
        let before = store.read(checkpoint).unwrap();
        let key = store.key().clone();
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        assert!(store
            .read(|db| retains_checkpoint(db, "fixture", 1, "first"))
            .unwrap());
        assert!(!store
            .read(|db| pending_dependencies(db, "fixture", 1, "first"))
            .unwrap());
        assert!(store
            .read(|db| pending_dependencies(db, "fixture", 1, "dependent"))
            .unwrap());

        let claim = |db: &Transaction<'_>| {
            db.execute(
                "UPDATE runtime_nodes SET status='running',assignment_ref='successor'
                WHERE task_id='fixture' AND node_id='first'",
                [],
            )?;
            rebind_checkpoint(
                db,
                "fixture",
                1,
                "first",
                "a1",
                "successor",
                old_owner.epoch,
                &before,
            )
        };
        fs::write(&file, "unobserved drift\n").unwrap();
        assert!(!store
            .write(|db| checkpoint_claim_ready(db, "fixture", 1, "first"))
            .unwrap());
        assert_eq!(
            store.write(claim).unwrap_err().code(),
            "assignment_worktree_outcome_unknown"
        );
        fs::write(&file, "preserved work\n").unwrap();
        assert!(store
            .write(|db| checkpoint_claim_ready(db, "fixture", 1, "first"))
            .unwrap());
        let owner = store
            .write(|db| {
                db.execute(
                    "UPDATE task_owners SET owner_ref='resumed-owner',epoch=epoch+1
                WHERE task_id='fixture'",
                    [],
                )?;
                claim(db)?;
                event_tx(db, "fixture", "WORKER_WAIT_CHANGED", json!({
                    "wait_id":"parked","task_id":"fixture","kind":"dependency","status":"continued",
                    "decision":"linked","revision":1,"node_id":"first","assignment_ref":"a1",
                    "resumed_assignment":"successor",
                    "producer_result":{"assignment_ref":"a2","event_id":completed},
                }))?;
                Ok(ownership::OwnerEpoch {
                    owner: "resumed-owner".into(),
                    epoch: old_owner.epoch + 1,
                })
            })
            .unwrap();
        let resumed = store
            .read(|db| resolve_on(store.key(), db, "fixture", &owner, "successor"))
            .unwrap()
            .unwrap();
        assert_eq!(resumed.path(), checkout.path());
        assert_eq!(fs::read_to_string(&file).unwrap(), "preserved work\n");
        assert!(store
            .read(|db| root_on(db, "fixture", "a1"))
            .unwrap()
            .is_none());
        assert_eq!(
            store
                .read(|db| assignment_for_receipt(
                    db,
                    "fixture",
                    &resumed.evidence(owner.epoch).unwrap()["checkout"]
                ))
                .unwrap()
                .as_deref(),
            Some("successor")
        );
        fs::write(&file, "drift after rebinding\n").unwrap();
        assert_eq!(
            store
                .write(|db| require_launch(
                    db,
                    "fixture",
                    &owner,
                    "successor",
                    resumed.worktree.as_ref().map(|tree| tree.id.as_str())
                ))
                .unwrap_err()
                .code(),
            "assignment_worktree_outcome_unknown"
        );
        fs::write(&file, "preserved work\n").unwrap();
        let identity = crate::channels::Identity {
            task: "fixture".into(),
            attempt: "new-attempt".into(),
            principal: "new-principal".into(),
            epoch: owner.epoch,
            role: "worker".into(),
            profile: None,
            stage: Some("execution".into()),
            read_only: false,
            assignment: Some("successor".into()),
            session: None,
        };
        let (root, digest) = store
            .read(|db| dependency_file_binding(&store, db, &identity, "parked", "beta.txt"))
            .unwrap();
        assert_eq!(root.as_path(), store.key().checkout_root());
        assert_eq!(digest, crate::digest(b"producer result\n"));
        assert_eq!(
            store
                .read(|db| dependency_file_digest(db, &identity, "parked", "alpha.txt"))
                .unwrap_err()
                .code(),
            "dependency_result_file_unavailable"
        );
        assert_eq!(
            fs::read_to_string(resumed.path().join("beta.txt")).unwrap(),
            "base beta\n"
        );
        let canonical_beta = store.key().checkout_root().join("beta.txt");
        let written = "shared producer result\n";
        fs::write(&canonical_beta, written).unwrap();
        store.write(|db| {
            db.execute("INSERT INTO trusted_channels VALUES
                ('shared-channel','hash','fixture','shared-thread',NULL,'worker','shared-producer','shared-attempt',NULL,NULL,2,'now',NULL,'now')", [])?;
            event_tx(db, "fixture", "NATIVE_PROJECT_WRITTEN", json!({
                "path":"beta.txt","channel_id":"shared-channel","revision":1,
                "sha256":crate::digest(written.as_bytes()),
            }))?;
            let completed = event_tx(db, "fixture", "WORKER_COMPLETED",
                json!({"assignment_ref":"shared-producer","result":{"report_ref":"shared-report"}}))?;
            event_tx(db, "fixture", "WORKER_WAIT_CHANGED", json!({
                "wait_id":"prior-park","task_id":"fixture","kind":"dependency","status":"continued",
                "decision":"linked","revision":1,"node_id":"first","assignment_ref":"earlier",
                "resumed_assignment":"a1",
                "producer_result":{"assignment_ref":"shared-producer","event_id":completed},
            }))?;
            Ok(())
        }).unwrap();
        settle(&store, "successor");
        store.write(|db| {
            db.execute("UPDATE delegation_provisioning SET owner_epoch=? WHERE idempotency_key='successor'", [owner.epoch])?;
            Ok(())
        }).unwrap();
        fs::write(&canonical_beta, "unattributed drift\n").unwrap();
        assert_eq!(
            integrate(&store, "fixture", &owner, "successor")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict"
        );
        fs::write(&canonical_beta, written).unwrap();
        integrate(&store, "fixture", &owner, "successor").unwrap();
        assert_eq!(fs::read_to_string(&canonical_beta).unwrap(), written);
        assert_eq!(
            fs::read_to_string(store.key().checkout_root().join("alpha.txt")).unwrap(),
            "preserved work\n"
        );
    }

    #[test]
    fn disjoint_assignment_worktrees_integrate_in_order_and_unblock_dependents() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
        assert_ne!(a.path(), b.path());
        assert_eq!(a.logical.database(), b.logical.database());
        let linked = ProjectKey::new(b.path(), StoreChannel::Dev).unwrap();
        assert_eq!(linked.database(), store.key().database());
        let isolated_evidence = a.evidence(owner.epoch).unwrap();
        assert!(!store
            .read(|db| super::super::receipt_matches(db, "fixture", &isolated_evidence, true))
            .unwrap());
        assert_eq!(
            a.path(),
            provision(&store, "fixture", &owner, "a1", &trees)
                .unwrap()
                .path()
        );
        assert_eq!(
            store
                .write(|db| require_launch(db, "fixture", &owner, "a1", None))
                .unwrap_err()
                .code(),
            "assignment_worktree_launch_unavailable"
        );
        fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
        fs::write(b.path().join("beta.txt"), "changed beta\n").unwrap();
        settle(&store, "a1");
        settle(&store, "a2");
        assert!(store
            .read(|db| pending_dependencies(db, "fixture", 1, "dependent"))
            .unwrap());
        assert_eq!(
            store
                .read(|db| require_integrated(db, "fixture"))
                .unwrap_err()
                .code(),
            "assignment_worktree_unintegrated"
        );
        assert_eq!(
            store
                .write(|db| crate::lifecycle::completion::add_review_tx(
                    db,
                    "fixture",
                    &Default::default()
                ))
                .unwrap_err()
                .code(),
            "assignment_worktree_unintegrated"
        );
        integrate(&store, "fixture", &owner, "a1").unwrap();
        assert!(!store
            .read(|db| pending_dependencies(db, "fixture", 1, "dependent"))
            .unwrap());
        assert!(store.read(|db| unsettled(db, "fixture")).unwrap());
        integrate(&store, "fixture", &owner, "a2").unwrap();
        assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
        let root = store.key().checkout_root();
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "changed alpha\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("beta.txt")).unwrap(),
            "changed beta\n"
        );
        assert!(checkout::integration::clean_target_index(root).unwrap());
        let actual = ["alpha.txt", "beta.txt"]
            .into_iter()
            .map(|path| {
                (
                    path.to_owned(),
                    crate::digest(&fs::read(root.join(path)).unwrap()),
                )
            })
            .collect();
        let packet = store
            .read(|db| {
                crate::lifecycle::reconciliation::review_packet_tx(
                    db,
                    "fixture",
                    "_review_1",
                    None,
                    None,
                    &actual,
                )
            })
            .unwrap();
        assert_eq!(
            packet["review_binding"]["paths"],
            json!(["alpha.txt", "beta.txt"])
        );
        let source = a.worktree.as_ref().unwrap();
        let observed = checkout::integration::Transfer::observe(root, &source.base_sha).unwrap();
        let mut verification = crate::lifecycle::completion::EvidenceSnapshot {
            project_digest: Some(observed.digest()),
            ..Default::default()
        };
        assert_eq!(
            store
                .read(|db| crate::lifecycle::completion::current_binding_digest(
                    db,
                    "fixture",
                    &verification
                ))
                .unwrap(),
            observed.digest()
        );
        verification.checkout_evidence = Some(isolated_evidence);
        assert_eq!(
            store
                .read(|db| crate::lifecycle::completion::current_binding_digest(
                    db,
                    "fixture",
                    &verification
                ))
                .unwrap_err()
                .code(),
            "worktree_binding_invalid"
        );
        assert!(integrate(&store, "fixture", &owner, "a1").is_err());
    }

    #[test]
    fn shared_assignment_worktrees_merge_disjoint_regions_against_their_base() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        // The text exceeds half the patch transport limit. A full-file patch
        // would exceed it even though the two changes only need small hunks.
        let mut base = String::from("first\n");
        for line in 0..40_000 {
            use std::fmt::Write as _;
            writeln!(base, "unchanged line {line:05}: ........................................................").unwrap();
        }
        base.push_str("last");
        assert!((2 * 1024 * 1024..4 * 1024 * 1024).contains(&base.len()));
        fs::write(root.join("alpha.txt"), &base).unwrap();
        git(root, &["add", "alpha.txt"]);
        git(root, &["commit", "-qm", "Shared file"]);
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json='[\"alpha.txt\"]' WHERE assignment_ref='a2'", [])?;
            for (assignment, peer) in [("a1", "second"), ("a2", "first")] {
                event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED", json!({
                    "assignment_ref":assignment,"shared_peer_node":peer,"revision":1
                }))?;
                assert_eq!(shared_paths(db, "fixture", assignment)?, vec!["alpha.txt"]);
                assert!(shares_with(db, "fixture", assignment, peer)?);
            }
            Ok(())
        }).unwrap();
        let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
        let first = base.replace("first", "first worker");
        let second = base.replace("last", "second worker");
        fs::write(a.path().join("alpha.txt"), &first).unwrap();
        fs::write(b.path().join("alpha.txt"), &second).unwrap();
        settle(&store, "a1");
        settle(&store, "a2");
        integrate(&store, "fixture", &owner, "a1").unwrap();
        integrate(&store, "fixture", &owner, "a2").unwrap();
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            first.replace("last", "second worker")
        );
        assert_eq!(
            fs::read_to_string(b.path().join("alpha.txt")).unwrap(),
            second
        );
        assert!(checkout::integration::clean_target_index(root).unwrap());
        assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
        assert!(store.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_INTEGRATED'
               AND json_extract(payload_json,'$.three_way')=1 AND json_extract(payload_json,'$.elapsed_ms')>0",
            [], |row| row.get::<_, i64>(0),
        )?)).unwrap() == 1);
    }

    #[test]
    fn shared_assignment_worktree_conflicts_retain_both_versions() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json='[\"alpha.txt\",\"beta.txt\"]' WHERE assignment_ref='a2'", [])?;
            Ok(())
        }).unwrap();
        let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
        fs::write(a.path().join("alpha.txt"), "first worker\n").unwrap();
        fs::write(b.path().join("alpha.txt"), "second worker\n").unwrap();
        fs::write(
            b.path().join("beta.txt"),
            "second worker's independent edit\n",
        )
        .unwrap();
        settle(&store, "a1");
        settle(&store, "a2");
        integrate(&store, "fixture", &owner, "a1").unwrap();
        assert_eq!(
            integrate(&store, "fixture", &owner, "a2")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict",
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "first worker\n"
        );
        assert_eq!(
            fs::read_to_string(b.path().join("alpha.txt")).unwrap(),
            "second worker\n"
        );
        assert!(store.read(|db| unsettled(db, "fixture")).unwrap());
        assert!(checkout::integration::clean_target_index(root).unwrap());
        let conflict = store
            .read(|db| active_conflict(db, "fixture"))
            .unwrap()
            .unwrap();
        let id = conflict["conflict_id"].as_str().unwrap();
        assert_eq!(conflict["paths"], json!(["alpha.txt"]));
        assert_eq!(conflict["source_paths"], json!(["alpha.txt", "beta.txt"]));
        for (side, expected) in [
            ("base", "base alpha\n"),
            ("target", "first worker\n"),
            ("source", "second worker\n"),
        ] {
            let page = store
                .read(|db| read_conflict(&store, db, "fixture", id, "alpha.txt", side, 0, 6000))
                .unwrap();
            assert_eq!(page["content"], expected);
            assert_eq!(page["complete"], true);
        }
        assert_eq!(
            finalize_conflict(
                &store,
                "fixture",
                &owner,
                &conflict,
                &json!({"alpha.txt":"unbound draft\n"})
            )
            .unwrap_err()
            .code(),
            "assignment_worktree_conflict_changed",
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "first worker\n"
        );
        fs::write(root.join("alpha.txt"), "unexpected target version\n").unwrap();
        assert_eq!(
            store
                .read(|db| read_conflict(&store, db, "fixture", id, "alpha.txt", "target", 0, 6000))
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict_changed"
        );
        assert_eq!(
            finalize_conflict(
                &store,
                "fixture",
                &owner,
                &conflict,
                &json!({"alpha.txt":"resolved\n"})
            )
            .unwrap_err()
            .code(),
            "assignment_worktree_conflict"
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "unexpected target version\n"
        );

        // The authorized resolver attempt is settled in the fixture just as
        // the two producing attempts are. Recreate the recorded target after
        // testing that unexpected bytes block finalization.
        fs::write(root.join("alpha.txt"), "first worker\n").unwrap();
        use crate::channels::{self, Principal};
        use crate::lifecycle::shared_conflict as resolution;
        let page_texts = [
            format!("both workers' resolved change\n{}", "é\n".repeat(29_000)),
            "A large resolved portion.\n".repeat(3_300),
            "Final portion.\n".repeat(2_000),
        ];
        let resolved_text = page_texts.concat();
        assert!(resolved_text.len() > 2 * resolution::PAGE_BYTES);
        let (worker, attempt, assignment) = store
            .write(|db| {
                assert!(crate::scheduler::claim_ready_tx(
                    db,
                    "fixture",
                    &owner,
                    "fixture",
                    &policy::NativePolicy::default(),
                )?
                .is_empty());
                let wrong_id = channels::issue_tx(
                    db,
                    "fixture",
                    &owner,
                    Principal::SharedConflict { conflict: "stale" },
                )
                .err()
                .expect("stale conflict refused");
                assert_eq!(wrong_id.code(), "shared_conflict_not_current");
                let coordinator = channels::issue_tx(
                    db,
                    "fixture",
                    &owner,
                    Principal::SharedConflict { conflict: id },
                )?;
                channels::bind_session_tx(db, &coordinator, "coordinator-session")?;
                let identity = channels::authenticate(
                    db,
                    &coordinator.channel_id,
                    coordinator.secret(),
                    true,
                )?;
                let request = json!({"conflict_id":id,"request_key":"resolve"});
                let receipt =
                    resolution::assign_tx(db, &identity, &coordinator.channel_id, &request)?;
                assert_eq!(
                    receipt,
                    resolution::assign_tx(db, &identity, &coordinator.channel_id, &request)?
                );
                assert_eq!(
                    resolution::assign_tx(
                        db,
                        &identity,
                        &coordinator.channel_id,
                        &json!({"conflict_id":id,"request_key":"duplicate"})
                    )
                    .unwrap_err()
                    .code(),
                    "shared_conflict_not_current"
                );
                channels::revoke_tx(db, &coordinator.channel_id)?;
                let assignments = crate::scheduler::claim_ready_tx(
                    db,
                    "fixture",
                    &owner,
                    "fixture",
                    &policy::NativePolicy::default(),
                )?;
                assert_eq!(assignments.len(), 1);
                let assignment = assignments.into_iter().next().unwrap();
                let worker = channels::issue_tx(
                    db,
                    "fixture",
                    &owner,
                    Principal::Worker {
                        assignment: &assignment,
                    },
                )?;
                channels::bind_session_tx(db, &worker, "resolver-session")?;
                let identity =
                    channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
                assert!(identity.read_only);
                assert_eq!(
                    resolution::require_submission(db, &identity)
                        .unwrap_err()
                        .code(),
                    "shared_conflict_submission_required"
                );
                let wrong_path = json!({"conflict_id":id,"request_key":"wrong-path",
                "files":[{"path":"beta.txt","text":"disallowed"}]});
                assert_eq!(
                    resolution::submit_tx(db, &identity, &worker.channel_id, &wrong_path)
                        .unwrap_err()
                        .code(),
                    "invalid_shared_conflict"
                );
                let seal = json!({"conflict_id":id,"request_key":"seal","seal":true});
                assert_eq!(
                    resolution::submit_tx(db, &identity, &worker.channel_id, &seal).unwrap_err().code(),
                    "shared_conflict_pages_incomplete",
                );
                let wrong_offset = json!({"conflict_id":id,"request_key":"wrong-offset",
                    "page":{"path":"alpha.txt","offset":1,"text":"gap","complete":false}});
                assert_eq!(
                    resolution::submit_tx(db, &identity, &worker.channel_id, &wrong_offset).unwrap_err().code(),
                    "shared_conflict_page_offset",
                );
                let mut offset = 0;
                for (index, text) in page_texts.iter().enumerate() {
                    let page = json!({"conflict_id":id,"request_key":format!("page-{index}"),
                        "page":{"path":"alpha.txt","offset":offset,"text":text,"complete":index+1==page_texts.len()}});
                    let retained = resolution::submit_tx(db, &identity, &worker.channel_id, &page)?;
                    assert_eq!(retained, resolution::submit_tx(db, &identity, &worker.channel_id, &page)?);
                    offset += text.len();
                    assert_eq!(retained["next_offset"], offset);
                }
                let retained = resolution::submit_tx(db, &identity, &worker.channel_id, &seal)?;
                assert_eq!(retained, resolution::submit_tx(db, &identity, &worker.channel_id, &seal)?);
                resolution::require_submission(db, &identity)?;
                assert!(resolution::settled_resolution(db, "fixture", &conflict)?.is_none());
                Ok((worker, identity.attempt, assignment))
            })
            .unwrap();
        // Settlement records substitute for the engine process in this offline fixture.
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE assignment_ref=?", [&assignment])?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE attempt_id=?", [&attempt])?;
            db.execute("INSERT INTO capacity_reservations VALUES
                (?,'fixture','fixture',?,?,'worker','released','now','now','process_exited')",
                (&attempt, &assignment, &attempt))?;
            assert!(resolution::settled_resolution(db, "fixture", &conflict)?.is_none());
            channels::revoke_tx(db, &worker.channel_id)
        }).unwrap();
        let current_owner = store
            .write(|db| {
                crate::ownership::acquire_tx(db, "fixture", "recovered-owner", Some(owner.epoch))
            })
            .unwrap();
        assert_eq!(
            store.read(|db| active_conflict(db, "fixture")).unwrap(),
            Some(conflict.clone())
        );
        assert!(integrate_ready(&store, "fixture", &owner).is_err());
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "first worker\n"
        );
        integrate_ready(&store, "fixture", &current_owner).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            resolved_text
        );
        assert_eq!(
            fs::read_to_string(root.join("beta.txt")).unwrap(),
            "second worker's independent edit\n"
        );
        assert_eq!(
            fs::read_to_string(b.path().join("alpha.txt")).unwrap(),
            "second worker\n"
        );
        assert!(checkout::integration::clean_target_index(root).unwrap());
        assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
        let actual = ["alpha.txt", "beta.txt"]
            .into_iter()
            .map(|path| {
                (
                    path.to_owned(),
                    crate::digest(&fs::read(root.join(path)).unwrap()),
                )
            })
            .collect();
        let review = store
            .read(|db| {
                crate::lifecycle::reconciliation::review_packet_tx(
                    db,
                    "fixture",
                    "_review_1",
                    None,
                    None,
                    &actual,
                )
            })
            .unwrap();
        assert_eq!(
            review["review_binding"]["paths"],
            json!(["alpha.txt", "beta.txt"])
        );
        assert!(store.read(|db| require_integrated(db, "fixture")).is_ok());
        // An identical baseline would ordinarily waive review. A conflict
        // resolution needs a fresh review of its decision and current bytes.
        let source = b.worktree.as_ref().unwrap();
        let fingerprint = checkout::integration::Transfer::observe(root, &source.base_sha)
            .unwrap()
            .digest();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='fixture' AND node_id='dependent'", [])?;
            event_tx(db, "fixture", "EXECUTION_BASELINE", json!({
                "kind":"observed","revision":1,"revision_digest":fingerprint,"head":null,
                "ignored_digest":fingerprint
            }))?;
            crate::lifecycle::completion::add_review_tx(db, "fixture", &crate::lifecycle::completion::EvidenceSnapshot {
                project_digest: Some(fingerprint.clone()),
                ignored_digest: Some(fingerprint.clone()),
                ..Default::default()
            })?;
            assert_eq!(crate::lifecycle::domain::task_tx(db, "fixture")?.0, crate::TaskState::Reviewing);
            Ok(())
        }).unwrap();
        assert!(store
            .read(|db| active_conflict(db, "fixture"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn target_conflict_keeps_checkout_bytes_and_unsettled_custody() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        fs::write(source.path().join("alpha.txt"), "isolated\n").unwrap();
        settle(&store, "a1");
        settle(&store, "a2");
        let root = store.key().checkout_root().to_owned();
        fs::write(root.join("alpha.txt"), "external\n").unwrap();
        assert_eq!(
            integrate(&store, "fixture", &owner, "a1")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict"
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "external\n"
        );
        assert_eq!(
            fs::read_to_string(source.path().join("alpha.txt")).unwrap(),
            "isolated\n"
        );
        git(&root, &["update-index", "--assume-unchanged", "alpha.txt"]);
        assert_eq!(
            integrate(&store, "fixture", &owner, "a1")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict"
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "external\n"
        );
        let key = store.key().clone();
        drop(store);
        let reopened = Store::open(key, OpenMode::Initialize).unwrap();
        assert!(reopened.read(|db| unsettled(db, "fixture")).unwrap());
        assert!(reopened
            .read(|db| pending_dependencies(db, "fixture", 1, "dependent"))
            .unwrap());
    }

    #[test]
    fn measured_review_pressure_can_select_a_disjoint_writer() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let lifecycle = TaskMachine::new(&store);
        lifecycle
            .create(
                "holder",
                "Hold the shared checkout for an independent review",
                "owner",
            )
            .unwrap();
        let timed = lifecycle
            .create("timings", "Observe checkout and worker durations", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE task_id='fixture' AND node_id='first'", [])?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='holder'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('holder',1,'write','worker-backend-dev','Fixture','[]','[\"beta.txt\"]','execution','completed',NULL,NULL),
                ('holder',1,'review','worker-code-reviewer','Fixture','[\"write\"]','[]','review','running','review-live',NULL)", [])?;
            event_tx(db,"holder","REVIEW_STARTED",json!({"assignment_ref":"review-live","binding":"checkout"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='timings'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('timings',1,'checkout','worker-backend-dev','Fixture','[]','[\"alpha.txt\"]',
                'execution','running','time-checkout',NULL)", [])?;
            Ok(())
        }).unwrap();
        let measured = provision(&store, "timings", &timed, "time-checkout", &trees).unwrap();
        let verify = std::time::Instant::now();
        git(measured.path(), &["diff", "--exit-code", "HEAD"]);
        let verify_ms = verify.elapsed().as_millis().max(1) as u64;
        let checkout = measured.worktree.unwrap().id;
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET status='completed' WHERE task_id='timings'",
                    [],
                )?;
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='timings'",
                    [],
                )?;
                event_tx(
                    db,
                    "timings",
                    "NATIVE_WORKTREE_VERIFICATION_TIME",
                    json!({"checkout_id":checkout,"run":"git-check","elapsed_ms":verify_ms}),
                )?;
                Ok(())
            })
            .unwrap();
        let platform_cost = store.read(observed_checkout_cost).unwrap().unwrap();
        // Keep the real Git preparation and verification samples. Backdate
        // only the fixture's historical worker deliveries, so contention from
        // the parallel test harness cannot exhaust a sub-second review window.
        let delivery = (chrono::Utc::now()
            - chrono::Duration::milliseconds(i64::try_from(platform_cost).unwrap() + 900_000))
        .to_rfc3339();
        for (index, role) in ["worker-backend-dev", "worker-code-reviewer"]
            .into_iter()
            .enumerate()
        {
            let assignment = format!("timed-{index}");
            let attempt = format!("attempt-{index}");
            let routing = json!({});
            let (kind, complexity) = crate::scheduler::node_classification(role, &routing);
            let route = store
                .write(|db| {
                    event_tx(
                        db,
                        "timings",
                        "NATIVE_ROUTE_SELECTED",
                        json!({"assignment_ref":assignment,
                "timing_work_kind":kind,"timing_complexity":complexity}),
                    )
                })
                .unwrap();
            store.write(|db| {
                db.execute("INSERT INTO attempt_route_audit
                    (id,attempt_id,task_id,role,engine,connection_id,model,params_fingerprint,decision,decision_detail_json,recorded_at)
                    VALUES (?,?,'timings',?,'engine','connection','model','digest','authorized',?,?)",
                    (&assignment,&attempt,role,json!({"route_event":route}).to_string(),&delivery))?;
                let event = event_tx(db,"timings","NATIVE_ATTEMPT_DELIVERY",json!({"assignment_ref":assignment,"attempt":attempt,
                    "first":true,"delivered_at":delivery,"route_event":route}))?;
                db.execute("UPDATE runtime_events SET created_at=? WHERE id=?", (&delivery,event))?;
                event_tx(db, "timings", "WORKER_COMPLETED",
                    json!({"assignment_ref":assignment,"attempt_id":attempt}))?;
                Ok(())
            }).unwrap();
        }
        store
            .write(|db| {
                event_tx(
                    db,
                    "holder",
                    "ASSIGNMENT_CREATED",
                    json!({"assignment_ref":"review-live","node":"review","revision":1}),
                )
            })
            .unwrap();

        struct TestHost;
        impl crate::scheduler::SchedulingPolicy for TestHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }
            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }
        assert!(store
            .read(|db| beneficial(db, "fixture", 1, "first"))
            .unwrap());
        let claims =
            crate::scheduler::claim_ready(&store, "fixture", &owner, "adaptive-fixture", &TestHost)
                .unwrap();
        assert_eq!(claims.len(), 1);
        assert!(store
            .read(|db| selected(db, "fixture", &claims[0]))
            .unwrap());
        assert_eq!(
            store
                .write(|db| require_launch(db, "fixture", &owner, &claims[0], None))
                .unwrap_err()
                .code(),
            "assignment_worktree_launch_unavailable"
        );
    }

    #[test]
    fn first_run_can_select_both_independent_writers_of_a_shared_file() {
        struct TestHost(bool);
        impl crate::scheduler::SchedulingPolicy for TestHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }

            fn supports_assignment_worktrees(&self) -> bool {
                self.0
            }

            fn supports_shared_file_proposals(&self) -> bool {
                true
            }
        }

        let fixture = Fixture::new();
        let (store, _, _) = setup(&fixture);
        let lifecycle = TaskMachine::new(&store);
        let pair = lifecycle
            .create("paired", "Parallel changes to one file", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='fixture'", [])?;
            let history: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE type IN ('NATIVE_WORKTREE_PROVISION_TIME','NATIVE_WORKTREE_VERIFICATION_TIME','WORKER_COMPLETED')", [], |row| row.get(0))?;
            assert_eq!(history, 0);
            db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='paired'", [])?;
            for (node, scope) in [("pair-a", json!(["alpha.txt"])), ("pair-b", json!(["alpha.txt", "beta.txt"]))] {
                db.execute("INSERT INTO runtime_nodes VALUES ('paired',1,?,'worker-backend-dev','Work',
                    '[]',?,'execution','pending',NULL,NULL)", (node, scope.to_string()))?;
            }
            Ok(())
        }).unwrap();
        let claims =
            crate::scheduler::claim_ready(&store, "paired", &pair, "paired", &TestHost(true))
                .unwrap();
        assert_eq!(claims.len(), 2);
        for assignment in &claims {
            assert_eq!(
                store
                    .read(|db| shared_paths(db, "paired", assignment))
                    .unwrap(),
                vec!["alpha.txt"]
            );
        }

        // A failed isolation preflight still admits both workers. Only one
        // receives canonical write authority for the shared path.
        store
            .write(|db| {
                for assignment in &claims {
                    defer(db, "paired", &pair, assignment, "worktree_host_unavailable")?;
                }
                Ok(())
            })
            .unwrap();
        let fallback =
            crate::scheduler::claim_ready(&store, "paired", &pair, "paired", &TestHost(false))
                .unwrap();
        assert_eq!(fallback.len(), 2);
        store
            .read(|db| {
                let writer = &fallback[0];
                let proposer = &fallback[1];
                assert!(!selected(db, "paired", writer)?);
                assert!(!selected(db, "paired", proposer)?);
                assert_eq!(policy::proposal_scope(db, "paired", writer)?, vec![]);
                assert_eq!(
                    policy::proposal_scope(db, "paired", proposer)?,
                    vec![policy::SharedProposalFile {
                        path: "alpha.txt".into(),
                        holder_assignment: writer.clone()
                    }]
                );
                assert_eq!(
                    policy::incoming_proposal_paths(db, "paired", writer)?,
                    vec!["alpha.txt"]
                );
                assert_eq!(
                    policy::effective_scope_tx(
                        db,
                        "paired",
                        Some(proposer),
                        "[\"alpha.txt\",\"beta.txt\"]"
                    )?,
                    vec!["beta.txt"]
                );
                Ok(())
            })
            .unwrap();
    }
}

/// The ordinary desktop host is opt-in to measured isolation. Its provider
/// compatibility and live clean checkout are rechecked before provisioning.
pub(crate) fn beneficial(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    use crate::scheduler::node_duration;
    let logical: String =
        db.query_row("SELECT project_root FROM tasks WHERE id=?", [task], |r| {
            r.get(0)
        })?;
    if policy::root_tx(db, task)? != logical {
        return Ok(false);
    }
    let scope: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, node),
        |r| r.get(0),
    )?;
    let scope: Vec<String> = serde_json::from_str(&scope)?;
    let Some((holder, _)) =
        policy::review_holder_tx(db, task, &policy::absolute(&logical, &scope))?
    else {
        return Ok(false);
    };
    let root = Path::new(&logical);
    if scope.is_empty()
        || scope.len() > checkout::integration::MAX_FILES
        || scope
            .iter()
            .any(|path| !is_literal_tracked_file_candidate(root, path))
    {
        return Ok(false);
    }
    if selection_deferred(db, task, revision, node)? {
        return Ok(false);
    }
    // A clean canonical checkout under review may be read in parallel only
    // when all of the holder's writing scopes are disjoint.
    let mut held = db.prepare(
        "SELECT n.revision,n.node_id,n.role,n.scope_json FROM runtime_nodes n
         JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
         WHERE n.task_id=? AND n.stage='execution'",
    )?;
    let held = held
        .query_map([&holder], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (revision, node, role, paths) in held {
        if policy::node_read_only(db, &holder, revision, &node, &role, "execution")? {
            continue;
        }
        let paths: Vec<String> = serde_json::from_str(&paths)?;
        if scope
            .iter()
            .any(|path| paths.iter().any(|other| policy::overlaps(path, other)))
        {
            return Ok(false);
        }
    }
    let reviewer: Option<(String, String)> = db
        .query_row(
            "SELECT n.node_id,e.created_at FROM runtime_tasks t JOIN runtime_nodes n
          ON n.task_id=t.task_id AND n.revision=t.revision
         JOIN runtime_events e ON e.task_id=n.task_id AND e.type='ASSIGNMENT_CREATED'
          AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE t.task_id=? AND t.state='REVIEWING' AND n.stage='review' AND n.status='running'
         ORDER BY e.id DESC LIMIT 1",
            [&holder],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((reviewer, started)) = reviewer else {
        return Ok(false);
    };
    let (Some(worker_ms), Some(review_ms)) = (
        node_duration(db, task, node)?,
        node_duration(db, &holder, &reviewer)?,
    ) else {
        return Ok(false);
    };
    let Ok(started) = chrono::DateTime::parse_from_rfc3339(&started) else {
        return Ok(false);
    };
    let age = chrono::Utc::now()
        .signed_duration_since(started)
        .num_milliseconds();
    let Ok(age) = u64::try_from(age) else {
        return Ok(false);
    };
    // Charge two preparations, the most expensive observed integration for
    // that checkout and a complete verifier run. Require observed preparation
    // and verification from the same checkout identity.
    Ok(observed_checkout_cost(db)?
        .is_some_and(|ms| worker_ms.min(review_ms.saturating_sub(age)) > ms))
}

fn observed_checkout_cost(db: &Connection) -> CoreResult<Option<u64>> {
    let cost: Option<i64> = db.query_row(
        "SELECT max(cost) FROM (
           SELECT 2*json_extract(p.payload_json,'$.elapsed_ms')+json_extract(v.payload_json,'$.elapsed_ms')
             +coalesce((SELECT max(json_extract(m.payload_json,'$.elapsed_ms'))
               FROM runtime_events m WHERE m.task_id=v.task_id AND m.id<v.id
                 AND m.type='ASSIGNMENT_WORKTREE_INTEGRATED'
                 AND json_extract(m.payload_json,'$.checkout_id')=json_extract(v.payload_json,'$.checkout_id')
                 AND json_extract(m.payload_json,'$.elapsed_ms') BETWEEN 1 AND 86400000),0) AS cost
           FROM runtime_events v JOIN runtime_events p ON p.task_id=v.task_id AND p.id<v.id
             AND p.type='NATIVE_WORKTREE_PROVISION_TIME'
             AND json_extract(p.payload_json,'$.checkout_id')=json_extract(v.payload_json,'$.checkout_id')
           WHERE v.type='NATIVE_WORKTREE_VERIFICATION_TIME'
             AND json_extract(v.payload_json,'$.elapsed_ms') BETWEEN 1 AND 86400000
             AND json_extract(p.payload_json,'$.elapsed_ms') BETWEEN 1 AND 3600000
           ORDER BY v.id DESC LIMIT 8)", [], |r| r.get(0),
    )?;
    Ok(cost.and_then(|ms| u64::try_from(ms).ok()))
}

/// Admit overlapping Workspace writers when two independent nodes are ready
/// and their exact file scopes support separate checkouts.
pub(crate) fn shared_peer(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    ready: &[String],
    slots: i64,
) -> CoreResult<Option<String>> {
    let root = policy::root_tx(db, task)?;
    let logical: String =
        db.query_row("SELECT project_root FROM tasks WHERE id=?", [task], |row| {
            row.get(0)
        })?;
    if root != logical && sprint::cohort(db, task)?.is_none() {
        return Ok(None);
    }
    let rows = db
        .prepare(
            "SELECT node_id,role,scope_json,status,assignment_ref FROM runtime_nodes
         WHERE task_id=? AND revision=? AND stage='execution' AND status IN ('pending','running')
         ORDER BY status DESC,node_id",
        )?
        .query_map((task, revision), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let Some((_, role, scope, _, _)) = rows.iter().find(|r| r.0 == node) else {
        return Ok(None);
    };
    if policy::node_read_only(db, task, revision, node, role, "execution")?
        || selection_deferred(db, task, revision, node)?
    {
        return Ok(None);
    }
    let scope: Vec<String> = serde_json::from_str(scope)?;
    if scope.is_empty()
        || scope.len() > checkout::integration::MAX_FILES
        || !scope
            .iter()
            .all(|p| is_literal_tracked_file_candidate(Path::new(&root), p))
    {
        return Ok(None);
    }
    for (peer, role, paths, status, assignment) in rows {
        if peer == node
            || policy::node_read_only(db, task, revision, &peer, &role, "execution")?
            || selection_deferred(db, task, revision, &peer)?
        {
            continue;
        }
        let eligible_peer = if status == "pending" {
            slots >= 2 && ready.contains(&peer)
        } else if let Some(assignment) = assignment {
            // Restrict overlap to the exact pair named at first admission.
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_SELECTED'
                    AND json_extract(payload_json,'$.assignment_ref')=?
                    AND json_extract(payload_json,'$.shared_peer_node')=?)",
                (task, &assignment, node), |row| row.get(0),
            )? && selected(db, task, &assignment)?
        } else {
            false
        };
        if !eligible_peer {
            continue;
        }
        let paths: Vec<String> = serde_json::from_str(&paths)?;
        if paths.len() <= checkout::integration::MAX_FILES
            && paths.iter().any(|p| scope.contains(p))
            && paths
                .iter()
                .all(|p| is_literal_tracked_file_candidate(Path::new(&root), p))
        {
            return Ok(Some(peer));
        }
    }
    Ok(None)
}

/// Keep the worker's warning bound to its own selected assignment and current
/// plan. The peer node is data within the same owner task.
pub fn shared_paths(db: &Connection, task: &str, assignment: &str) -> CoreResult<Vec<String>> {
    if !selected(db, task, assignment)? {
        return Ok(Vec::new());
    }
    let paths: Option<(String, String)> = db
        .query_row(
            "SELECT n.scope_json,p.scope_json
         FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
            AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
         JOIN runtime_nodes p ON p.task_id=n.task_id AND p.revision=n.revision
            AND p.node_id=json_extract(e.payload_json,'$.shared_peer_node')
         WHERE e.task_id=? AND e.type='ASSIGNMENT_WORKTREE_SELECTED' AND n.assignment_ref=?
         ORDER BY e.id DESC LIMIT 1",
            (task, assignment),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((scope, peer_scope)) = paths else {
        return Ok(Vec::new());
    };
    let scope: Vec<String> = serde_json::from_str(&scope)?;
    let peer_scope: Vec<String> = serde_json::from_str(&peer_scope)?;
    Ok(scope
        .into_iter()
        .filter(|p| peer_scope.contains(p))
        .collect())
}

pub(crate) fn shares_with(
    db: &Connection,
    task: &str,
    assignment: &str,
    node: &str,
) -> CoreResult<bool> {
    Ok(selected(db, task, assignment)? && db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_SELECTED'
            AND json_extract(payload_json,'$.assignment_ref')=?
            AND json_extract(payload_json,'$.shared_peer_node')=?)",
        (task, assignment, node), |row| row.get(0),
    )?)
}

fn selection_deferred(db: &Connection, task: &str, revision: i64, node: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_SELECTION_DEFERRED'
         AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?)",
        (task, revision, node), |r| r.get(0),
    )?)
}

pub fn selected(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT type='ASSIGNMENT_WORKTREE_SELECTED' FROM runtime_events
           WHERE task_id=? AND type IN ('ASSIGNMENT_WORKTREE_SELECTED','ASSIGNMENT_WORKTREE_SELECTION_DEFERRED','ASSIGNMENT_CREATED')
           AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1),0)",
        (task, assignment), |r| r.get(0),
    )?)
}

/// Skip an unusable selection before any filesystem effect. A later normal
/// claim may use the project folder once the native checkout reservation permits.
pub fn defer(
    tx: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    reason: &str,
) -> CoreResult<()> {
    let revision = active_execution(tx, task, owner, assignment)?;
    require_unlaunched(tx, task, assignment)?;
    if !selected(tx, task, assignment)? || tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktrees WHERE task_id=? AND assignment_ref=?)",
        (task, assignment), |r| r.get::<_,bool>(0),
    )? {
        return refuse("assignment_worktree_outcome_unknown");
    }
    let node: String = tx.query_row(
        "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL
         WHERE task_id=? AND revision=? AND assignment_ref=? RETURNING node_id",
        (task, revision, assignment),
        |r| r.get(0),
    )?;
    event_tx(
        tx,
        task,
        "ASSIGNMENT_WORKTREE_SELECTION_DEFERRED",
        json!({"revision":revision,"node":node,"assignment_ref":assignment,"reason":reason}),
    )?;
    Ok(())
}

/// Check for a matching clean committed canonical checkout before provisioning.
pub fn eligible_target(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
) -> CoreResult<bool> {
    let (scope, shared, sprint, root) = store.read(|db| {
        let sprint = sprint::cohort(db, task)?;
        let root = destination(store, db, task, owner, sprint.as_ref())?;
        let revision = active_execution(db, task, owner, assignment)?;
        let scope: String = db.query_row(
            "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=?",
            (task, revision, assignment), |r| r.get(0),
        )?;
        Ok((scope, shared_paths(db, task, assignment)?, sprint, root))
    })?;
    let root = root.as_path();
    let scope: Vec<String> = serde_json::from_str(&scope)?;
    if scope.is_empty()
        || scope.len() > checkout::integration::MAX_FILES
        || scope
            .iter()
            .any(|path| !is_literal_tracked_file_candidate(root, path))
        || !checkout::integration::index_tracks(root, &scope)?
        || !checkout::integration::shared_merge_available(
            root,
            if sprint.is_some() { &scope } else { &shared },
        )
    {
        return Ok(false);
    }
    let Ok(base) = checkout::rework_base(root, None, true) else {
        return Ok(false);
    };
    let expected = if let Some(sprint) = &sprint {
        if sprint.require_target(root, &base).is_err() {
            return Ok(false);
        }
        store.read(|db| Ok(sprint::history(db, task, sprint)?.map(|(digest, _)| digest)))?
    } else {
        None
    };
    match checkout::integration::Transfer::observe(root, &base) {
        Ok(observation) => Ok(expected.map_or(observation.count() == 0, |digest| {
            observation.digest() == digest
        }) && checkout::integration::clean_target_index(root)?),
        Err(_) => Ok(false),
    }
}
