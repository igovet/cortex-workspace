//! An owner may preserve an incompatible earlier checkout without applying it.
use super::{
    checkout, event_tx, ordinary, ownership, policy, CoreError, CoreResult, Store, Witness,
    Worktree,
};
use crate::{error::refuse, lifecycle::domain};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;

#[path = "disposition/consultation.rs"]
pub mod consultation;

const QUESTION: &str = "assignment_checkout_disposition";
const RETAINED: &str = "ASSIGNMENT_WORKTREE_RETIRED";
pub(crate) const DEDUP_PREFIX: &str = "assignment-checkout-disposition:";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Binding {
    revision: i64,
    current_revision: i64,
    current_plan_event: i64,
    owner_epoch: i64,
    assignment_ref: String,
    checkout_id: String,
    plan_digest: String,
    witness_digest: String,
    source_head: String,
}

struct Retained {
    logical: std::path::PathBuf,
    binding: Binding,
    path: std::path::PathBuf,
    tree: Worktree,
}

pub(super) const DISCARD_DECIDED: &str = "ASSIGNMENT_WORKTREE_DISCARD_DECIDED";
const DISCARD_ACTION: &str = "discard_worktree";
const DISCARD_PATCH_ACTION: &str = "discard_worktree_save_patch";
/// Longest file list carried in the owner's question; the digest covers all files.
const DISCARD_SHOWN_FILES: usize = 50;

/// The two owner-only options the runtime appends to an authored checkout
/// question that holds unintegrated changes. They are never part of the
/// action list a coordinator may author, recommend or decide.
fn discard_options(retained: &Retained) -> CoreResult<Vec<Value>> {
    let loss = retained.tree.loss()?;
    if loss.files.is_empty() && loss.commits == 0 {
        return Ok(Vec::new());
    }
    let facts = |save_patch: bool| {
        json!({
            "files":loss.files.iter().take(DISCARD_SHOWN_FILES).map(|(path, _)| path).collect::<Vec<_>>(),
            "file_count":loss.files.len(),"commits":loss.commits,"bytes":loss.bytes(),
            "digest":loss.digest(),"save_patch":save_patch,
        })
    };
    let summary = format!(
        "{} changed file(s), {} byte(s), {} unmerged commit(s). The worktree, its branch and its directory are deleted permanently and this cannot be undone.",
        loss.files.len(), loss.bytes(), loss.commits
    );
    Ok(vec![
        json!({"label":"Discard the worktree and its changes","detail":summary,
            "action":DISCARD_ACTION,"destructive":true,"discard":facts(false)}),
        json!({"label":"Save a patch, then discard the worktree","detail":format!("{summary} A patch of every change is first saved to the task's attachments."),
            "action":DISCARD_PATCH_ACTION,"destructive":true,"discard":facts(true)}),
    ])
}

fn observed(db: &Connection, task: &str, assignment: &str) -> CoreResult<Option<Retained>> {
    let row: Option<(i64, i64, i64, String, String, String)> = db.query_row(&format!(
        "SELECT w.revision,t.revision,o.epoch,w.plan_json,w.witness_json,base.project_root
         FROM assignment_worktrees w JOIN runtime_tasks t ON t.task_id=w.task_id
         JOIN tasks base ON base.id=w.task_id JOIN task_owners o ON o.task_id=w.task_id
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
           AND n.node_id=w.node_id AND {}
         WHERE w.task_id=?1 AND w.assignment_ref=?2 AND (w.state='bound' OR (w.state='integrating' AND t.state='WAITING_USER')) AND w.owner_epoch<=o.epoch
           AND ((w.revision<t.revision AND t.state='EXECUTING')
             OR (w.revision<=t.revision AND t.state IN ('PLANNING','RECONCILING','WAITING_USER')))
           AND n.stage='execution' AND n.status IN ('completed','cancelled','failed')
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=w.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_deletions p WHERE p.task_id=w.task_id)
           AND EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations cap
             ON cap.task_id=p.task_id AND cap.attempt_id=p.attempt_id
             WHERE p.task_id=w.task_id AND p.idempotency_key=w.assignment_ref
               AND p.owner_epoch=w.owner_epoch AND cap.assignment_ref=w.assignment_ref
               AND p.status='terminated' AND cap.state='released' AND cap.release_observation='process_exited')
           AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p LEFT JOIN capacity_reservations cap
             ON cap.task_id=p.task_id AND cap.attempt_id=p.attempt_id
             WHERE p.task_id=w.task_id AND p.idempotency_key=w.assignment_ref AND
               (p.status!='terminated' OR cap.state IS NOT 'released' OR cap.assignment_ref IS NOT w.assignment_ref
                 OR EXISTS(SELECT 1 FROM trusted_channels c WHERE c.task_id=p.task_id
                   AND c.attempt_id=p.attempt_id AND c.revoked_at IS NULL)
                 OR EXISTS(SELECT 1 FROM attempt_process_registry q WHERE q.task_id=p.task_id
                   AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)))
           AND {}", super::recovery::MATCH_NODE, super::recovery::NOT_RETIRED),
        (task, assignment),
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
    ).optional()?;
    let Some((revision, current_revision, owner_epoch, plan, witness, logical)) = row else {
        return Ok(None);
    };
    let tree: Worktree = serde_json::from_str(&plan)?;
    let proof: Witness = serde_json::from_str(&witness)?;
    tree.verify(Path::new(&logical), &proof)?;
    let source_head = checkout::rework_base(&tree.path, None, true)?;
    let current_plan_event = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events
         WHERE task_id=? AND actor='runtime' AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
           AND json_extract(payload_json,'$.revision')=?",
        (task, current_revision),
        |row| row.get(0),
    )?;
    Ok(Some(Retained {
        logical: Path::new(&logical).to_path_buf(),
        binding: Binding {
            revision,
            current_revision,
            current_plan_event,
            owner_epoch,
            assignment_ref: assignment.to_owned(),
            checkout_id: tree.id.clone(),
            plan_digest: crate::digest(plan.as_bytes()),
            witness_digest: crate::digest(witness.as_bytes()),
            source_head,
        },
        path: tree.path.clone(),
        tree,
    }))
}

pub(super) fn pending_on(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
) -> CoreResult<bool> {
    pending_bound(db, task, assignment, None)
}

pub(crate) fn question_is_current(db: &Connection, task: &str, question: &str) -> CoreResult<bool> {
    pending_bound(db, task, None, Some(question))
}

fn pending_bound(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
    question: Option<&str>,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions q
          JOIN runtime_events e ON e.task_id=q.task_id AND e.actor='runtime'
            AND e.type='USER_QUESTION_REQUESTED' AND json_extract(e.payload_json,'$.question_id')=q.id
          JOIN runtime_tasks t ON t.task_id=q.task_id
          JOIN task_owners o ON o.task_id=q.task_id
          WHERE q.task_id=?1 AND (?2 IS NULL OR q.assignment_ref=?2) AND (?3 IS NULL OR q.id=?3)
            AND json_type(e.payload_json,'$.assignment_checkout_disposition')='object'
            AND json_extract(e.payload_json,'$.assignment_checkout_disposition.current_revision')=t.revision
            AND (json_extract(e.payload_json,'$.assignment_checkout_disposition.owner_epoch')=o.epoch
              OR (json_extract(e.payload_json,'$.required_retry')=1
                AND json_extract(e.payload_json,'$.assignment_checkout_disposition.owner_epoch')<o.epoch))
            AND json_extract(e.payload_json,'$.assignment_checkout_disposition.current_plan_event')=(
              SELECT coalesce(max(plan.id),0) FROM runtime_events plan
              WHERE plan.task_id=q.task_id AND plan.actor='runtime'
                AND plan.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                AND json_extract(plan.payload_json,'$.revision')=t.revision)
            AND q.status='open')",
        (task, assignment, question), |row| row.get(0),
    )?)
}

/// An answered decision applies to the exact earlier checkout and current plan.
/// Runtime ownership can advance on restart while the user's answer remains in force.
fn required_bindings(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
) -> CoreResult<Vec<Binding>> {
    if !super::installed(db)? {
        return Ok(Vec::new());
    }
    let mut statement = db.prepare(&format!(
        "SELECT json_extract(held.payload_json,'$.binding'),w.plan_json,w.witness_json
         FROM runtime_events held
         JOIN pending_questions q ON q.task_id=held.task_id AND q.status='answered'
           AND q.id=json_extract(held.payload_json,'$.question_id')
         JOIN runtime_events requested ON requested.task_id=q.task_id AND requested.id<held.id
           AND requested.actor='runtime' AND requested.type='USER_QUESTION_REQUESTED'
           AND json_extract(requested.payload_json,'$.question_id')=q.id
           AND coalesce(json_extract(requested.payload_json,'$.options[1].label'),
             json_extract(requested.payload_json,'$.options[1]'))=q.answer_text
         JOIN assignment_worktrees w ON w.task_id=q.task_id AND w.assignment_ref=q.assignment_ref
           AND w.state IN ('bound','integrating') AND {retained}
         JOIN runtime_tasks t ON t.task_id=w.task_id AND w.revision<=t.revision
         JOIN task_owners o ON o.task_id=w.task_id
         WHERE held.task_id=?1 AND (?2 IS NULL OR w.assignment_ref=?2)
           AND held.actor='runtime' AND held.type='ASSIGNMENT_WORKTREE_DISPOSITION_WAIT'
           AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
           AND json_extract(held.payload_json,'$.binding.assignment_ref')=w.assignment_ref
           AND json_extract(held.payload_json,'$.binding.checkout_id')=json_extract(w.plan_json,'$.id')
           AND json_extract(held.payload_json,'$.binding.revision')=w.revision
           AND json_extract(held.payload_json,'$.binding.current_revision')=t.revision
           AND json_extract(held.payload_json,'$.binding.owner_epoch') BETWEEN w.owner_epoch AND o.epoch
           AND json_extract(held.payload_json,'$.binding.current_plan_event')=(
             SELECT coalesce(max(p.id),0) FROM runtime_events p WHERE p.task_id=w.task_id
               AND p.actor='runtime' AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
               AND json_extract(p.payload_json,'$.revision')=t.revision)
         ORDER BY held.id DESC",
        retained = super::recovery::NOT_RETIRED,
    ))?;
    let mut bindings = Vec::new();
    for row in statement.query_map((task, assignment), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })? {
        let (raw, plan, witness) = row?;
        let binding: Binding = serde_json::from_str(&raw)?;
        if binding.plan_digest == crate::digest(plan.as_bytes())
            && binding.witness_digest == crate::digest(witness.as_bytes())
            && !bindings
                .iter()
                .any(|b: &Binding| b.assignment_ref == binding.assignment_ref)
        {
            bindings.push(binding);
        }
    }
    Ok(bindings)
}

pub(super) fn required_on(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
) -> CoreResult<bool> {
    Ok(!required_bindings(db, task, assignment)?.is_empty())
}

/// Bind recovery of an older Workspace writer to the plan in which the owner
/// required its transfer. Ordinary callers and planning holds keep their own routes.
pub(super) fn resolver_plan(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<(i64, i64)>> {
    let executing: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_executions w JOIN runtime_tasks t
         ON t.task_id=w.runtime_task_id WHERE t.task_id=? AND t.state='EXECUTING')",
        [task],
        |row| row.get(0),
    )?;
    if !executing {
        return Ok(None);
    }
    Ok(required_bindings(db, task, Some(assignment))?
        .into_iter()
        .find(|b| b.revision < b.current_revision)
        .map(|b| (b.current_revision, b.current_plan_event)))
}

pub(super) fn required_source(
    db: &Connection,
    task: &str,
    assignment: &str,
    source: &Worktree,
) -> CoreResult<()> {
    let binding = required_bindings(db, task, Some(assignment))?
        .into_iter()
        .next()
        .ok_or(CoreError::Refused("assignment_worktree_disposition_stale"))?;
    if source.base_sha != binding.source_head {
        return refuse("assignment_worktree_disposition_stale");
    }
    Ok(())
}

fn transfer_conflict(
    db: &Connection,
    task: &str,
    binding: &Binding,
    cutoff: i64,
) -> CoreResult<Option<(i64, Value)>> {
    let entry: Option<(i64, String)> = db.query_row(
        "SELECT id,payload_json FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND id<?4
          AND type IN ('ASSIGNMENT_WORKTREE_TRANSFER_CONFLICT','ASSIGNMENT_WORKTREE_REMOVAL_CONFLICT')
          AND json_extract(payload_json,'$.assignment_ref')=?2
          AND json_extract(payload_json,'$.checkout_id')=?3 ORDER BY id DESC LIMIT 1",
        (task, &binding.assignment_ref, &binding.checkout_id, cutoff),
        |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional()?;
    entry
        .map(|(id, raw)| Ok((id, serde_json::from_str(&raw)?)))
        .transpose()
}

fn ignored_output_blocker(
    db: &Connection,
    task: &str,
    assignment: &str,
    cutoff: i64,
) -> CoreResult<Option<(i64, Value)>> {
    let entry: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND id<?3
           AND type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_BLOCKED'
           AND json_extract(payload_json,'$.assignment_ref')=?2
         ORDER BY id DESC LIMIT 1",
            (task, assignment, cutoff),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    entry
        .map(|(id, raw)| Ok((id, serde_json::from_str(&raw)?)))
        .transpose()
}

pub(super) fn offers_ignored_keep_both(
    db: &Connection,
    task: &str,
    question: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND type='USER_QUESTION_REQUESTED'
           AND json_extract(payload_json,'$.question_id')=?2
           AND json_type(payload_json,'$.ignored_output_blocker_event')='integer'
           AND json_type(payload_json,'$.keep_both_index')='integer')",
        (task, question),
        |row| row.get(0),
    )?)
}

fn refusal_evidence(
    db: &Connection,
    task: &str,
    binding: &Binding,
    reason: &str,
    cutoff: i64,
) -> CoreResult<Option<(i64, Value)>> {
    match reason {
        "assignment_worktree_conflict" => transfer_conflict(db, task, binding, cutoff),
        "assignment_worktree_cancelled_changes" => {
            ignored_output_blocker(db, task, &binding.assignment_ref, cutoff)
        }
        _ => Ok(None),
    }
}

fn retry_already_refused(
    db: &Connection,
    task: &str,
    binding: &Binding,
    reason: &str,
    evidence: Option<&Value>,
) -> CoreResult<bool> {
    let recent: Option<(i64, String)> = db
        .query_row(
            "SELECT requested.id,json_extract(held.payload_json,'$.binding')
         FROM runtime_events held
         JOIN pending_questions q ON q.task_id=held.task_id AND q.status='answered'
           AND q.id=json_extract(held.payload_json,'$.question_id')
         JOIN runtime_events requested ON requested.task_id=q.task_id AND requested.id<held.id
           AND requested.type='USER_QUESTION_REQUESTED' AND requested.actor='runtime'
           AND json_extract(requested.payload_json,'$.question_id')=q.id
         WHERE held.task_id=?1 AND held.actor='runtime'
           AND held.type='ASSIGNMENT_WORKTREE_DISPOSITION_WAIT'
           AND q.assignment_ref=?2 AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
           AND json_extract(requested.payload_json,'$.required_retry')=1
           AND json_extract(requested.payload_json,'$.reason')=?3
           AND coalesce(json_extract(requested.payload_json,'$.options[1].label'),
             json_extract(requested.payload_json,'$.options[1]'))=q.answer_text
         ORDER BY held.id DESC LIMIT 1",
            (task, &binding.assignment_ref, reason),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((request, raw)) = recent else {
        return Ok(false);
    };
    let mut previous: Binding = serde_json::from_str(&raw)?;
    if previous.owner_epoch <= binding.owner_epoch {
        previous.owner_epoch = binding.owner_epoch;
    }
    Ok(&previous == binding
        && evidence
            == refusal_evidence(db, task, binding, reason, request)?
                .as_ref()
                .map(|(_, value)| value))
}

fn blocked_retry_changed(
    db: &Connection,
    task: &str,
    retained: &Retained,
    reason: &str,
    observed_id: i64,
) -> CoreResult<bool> {
    let Some((id, conflict)) = refusal_evidence(
        db,
        task,
        &retained.binding,
        reason,
        observed_id.saturating_add(1),
    )?
    else {
        return Ok(false);
    };
    if id != observed_id {
        return Ok(false);
    }
    let Some(path) = conflict["path"].as_str() else {
        return Ok(false);
    };
    let target: String =
        db.query_row("SELECT project_root FROM tasks WHERE id=?", [task], |row| {
            row.get(0)
        })?;
    let (root_digest, source, prior_target) =
        if let Some(pair) = conflict.get("keep_both").filter(|pair| pair.is_object()) {
            (
                &pair["target_root_sha256"],
                &pair["source"],
                &pair["target"],
            )
        } else {
            (
                &conflict["target_root_sha256"],
                &conflict["proposed"],
                &conflict["actual_target"],
            )
        };
    let actual_root = if root_digest == &json!(crate::digest(target.as_bytes())) {
        target
    } else {
        policy::root_tx(db, task)?
    };
    if root_digest != &json!(crate::digest(actual_root.as_bytes())) {
        return Ok(false);
    }
    let changed = |root: &Path, observed: &Value| {
        ordinary::version(root, path)
            .ok()
            .is_some_and(|version| json!(version) != *observed)
    };
    Ok(changed(Path::new(&actual_root), prior_target) || changed(&retained.path, source))
}

/// Reconsider an exact retry card issued by an earlier admission rule.
pub(super) fn outdated_transfer_retry(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<(String, String)>> {
    if !required_on(db, task, Some(assignment))? {
        return Ok(None);
    }
    let retry: Option<(String, String, String, Option<i64>, bool, bool)> = db.query_row(
        &format!("SELECT q.id,json_extract(e.payload_json,'$.assignment_checkout_disposition'),
             json_extract(e.payload_json,'$.reason'),
             json_extract(e.payload_json,'$.retry_evidence_event'),
             coalesce(json_extract(e.payload_json,'$.retry_blocked'),0),
             json_extract(e.payload_json,'$.reason')='assignment_worktree_conflict'
               AND json_extract(e.payload_json,'$.text_resolver_checked') IS NULL
         FROM pending_questions q
         JOIN runtime_events e ON e.task_id=q.task_id AND e.actor='runtime'
           AND e.type='USER_QUESTION_REQUESTED' AND json_extract(e.payload_json,'$.question_id')=q.id
         JOIN assignment_worktrees w ON w.task_id=q.task_id AND w.assignment_ref=q.assignment_ref
           AND w.state='bound'
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
           AND n.node_id=w.node_id AND {}
         WHERE q.task_id=? AND q.assignment_ref=? AND q.status='open'
           AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
           AND json_extract(e.payload_json,'$.required_retry')=1
           AND json_extract(e.payload_json,'$.node_question')=1
           AND ((json_extract(e.payload_json,'$.reason')='assignment_worktree_conflict'
                 AND json_extract(e.payload_json,'$.text_resolver_checked') IS NULL)
             OR json_extract(e.payload_json,'$.retry_blocked')=1 OR ((n.status='failed' AND n.result_json IS NOT NULL
                 AND json_extract(e.payload_json,'$.reason')='assignment_worktree_not_settled')
             OR (((n.status='cancelled' AND n.result_json IS NULL) OR (n.status='failed' AND n.result_json IS NOT NULL))
                 AND json_extract(e.payload_json,'$.reason')='assignment_worktree_cancelled_changes'
                 AND coalesce(json_extract(e.payload_json,'$.custody_policy'),0)<?3))
           AND NOT EXISTS(SELECT 1 FROM runtime_events probed WHERE probed.task_id=q.task_id
             AND probed.actor='runtime' AND probed.type='ASSIGNMENT_WORKTREE_DISPOSITION_RECHECKED'
             AND json_extract(probed.payload_json,'$.question_id')=q.id
             AND (json_extract(probed.payload_json,'$.blocker') IS NOT 'assignment_worktree_cancelled_changes'
                  OR coalesce(json_extract(probed.payload_json,'$.custody_policy'),0)>=?3)) )",
            super::recovery::MATCH_NODE),
        (task,assignment,super::retained_ignored::POLICY_VERSION),
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
    ).optional()?;
    let Some((id, raw, reason, conflict_id, blocked, old_conflict)) = retry else {
        return Ok(None);
    };
    let Some(retained) = observed(db, task, assignment)? else {
        return Ok(None);
    };
    let mut binding: Binding = serde_json::from_str(&raw)?;
    if binding.owner_epoch <= retained.binding.owner_epoch {
        binding.owner_epoch = retained.binding.owner_epoch;
    }
    if binding != retained.binding {
        return Ok(None);
    }
    if old_conflict && resolver_plan(db, task, assignment)?.is_some() {
        let prior = transfer_conflict(db, task, &binding, i64::MAX)?;
        if prior.as_ref().is_some_and(|(event, facts)| {
            Some(*event) == conflict_id
                && ["original", "actual_target", "proposed"]
                    .iter()
                    .all(|key| facts[key].is_array())
        }) {
            return Ok(Some((id, "retained_text_resolver_available".to_owned())));
        }
        if !blocked {
            return Ok(None);
        }
    } else if old_conflict && !blocked {
        return Ok(None);
    }
    if blocked
        && !conflict_id
            .map(|id| blocked_retry_changed(db, task, &retained, &reason, id))
            .transpose()?
            .unwrap_or(false)
    {
        return Ok(None);
    }
    Ok(Some((
        id,
        if blocked {
            "blocked_retry_input_changed".to_owned()
        } else {
            reason
        },
    )))
}

/// Return true only if this failure is represented by a current owner decision.
pub(super) fn ask(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    reason: &str,
) -> CoreResult<bool> {
    store.write(|db| {
        ownership::check_tx(db, task, owner)?;
        ask_tx(db, task, assignment, reason)
    })
}

pub(super) fn ask_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
) -> CoreResult<bool> {
    if !matches!(
        reason,
        "assignment_worktree_not_settled"
            | "assignment_worktree_unsupported_patch"
            | "assignment_worktree_unobserved"
            | "assignment_worktree_patch_unavailable"
            | "assignment_worktree_conflict"
            | "assignment_worktree_outside_scope"
            | "assignment_worktree_untracked_files"
            | "assignment_worktree_cancelled_changes"
            | "assignment_worktree_disposition_stale"
            | "assignment_worktree_unintegrated"
            | "native_continuation_unavailable"
            | "worktree_binding_invalid"
    ) {
        return Ok(false);
    }
    let (state, _) = domain::task_tx(db, task)?;
    if !matches!(
        state,
        crate::TaskState::Executing
            | crate::TaskState::Planning
            | crate::TaskState::Reconciling
            | crate::TaskState::WaitingUser
    ) {
        return Ok(false);
    }
    if reason == "worktree_binding_invalid" && !required_on(db, task, Some(assignment))? {
        return Ok(false);
    }
    if pending_on(db, task, Some(assignment))? {
        return Ok(true);
    }
    if auto_dispose_tx(db, task, assignment)? {
        // Nothing unique was left in the copy: the runtime retired it itself and there is
        // no owner question. The cleanup pass removes the folder and branch.
        return Ok(true);
    }
    // A failed or cancelled attempt holds no accepted work: the runtime keeps its copy
    // separately (folder and branch stay) and lists it for the coordinator.
    if super::busy_transfer::retain_unaccepted_tx(db, task, assignment)? {
        return Ok(true);
    }
    consultation::request(db, task, assignment, reason)
}

/// True when a process has its working directory inside `path`.
fn process_inside(path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
            && std::fs::read_link(e.path().join("cwd")).is_ok_and(|cwd| cwd.starts_with(path))
    })
}

/// Retire a leftover assignment copy without asking the owner when it provably holds no
/// unique work: every commit's patch is already in the project's HEAD, every changed path has
/// the same content in that HEAD or in the project checkout, and no process works inside it.
/// The decision is recorded as the same discard decision the owner would make, bound to the
/// copy's exact loss digest, so the cleanup pass removes the folder (forced) and its branch.
/// A copy whose only content is the uncommitted state seeded into it at provisioning is
/// closed without a question and left in place ([`super::seeded::retire_tx`]).
pub(super) fn auto_dispose_tx(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    let Some(retained) = observed(db, task, assignment)? else {
        return Ok(false);
    };
    if retained.path.exists() && process_inside(&retained.path) {
        return Ok(false);
    }
    let unique = if retained.tree.has_ignored_entries().unwrap_or(true) {
        None
    } else {
        retained.tree.unique_work(&retained.logical).ok()
    };
    if !unique.as_ref().is_some_and(|unique| unique.is_empty()) {
        // The copy may still hold only the uncommitted project state that provisioning
        // seeded into it (another task's or the owner's work, recorded in the baseline
        // journal). That is no work of this assignment: close the record and keep the
        // folder, without a question.
        let binding = &retained.binding;
        return super::seeded::retire_tx(
            db,
            task,
            assignment,
            &retained.tree,
            binding.current_revision,
            &binding.source_head,
        );
    }
    let loss = retained.tree.loss()?;
    let binding = &retained.binding;
    let why = "no commit or changed file is missing from the project; every content is already present";
    event_tx(
        db,
        task,
        DISCARD_DECIDED,
        json!({
            "revision":binding.revision,"current_revision":binding.current_revision,
            "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
            "decided_by":"runtime","witness_digest":binding.witness_digest,
            "source_head":binding.source_head,"retained_path":retained.path,
            "file_list_digest":loss.digest(),"file_count":loss.files.len(),
            "bytes":loss.bytes(),"commits":loss.commits,"save_patch":false,
        }),
    )?;
    event_tx(
        db,
        task,
        RETAINED,
        json!({
            "revision":binding.revision,"current_revision":binding.current_revision,
            "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
            "reason":"runtime_discarded_checkout_without_unique_work",
            "witness_digest":binding.witness_digest,"source_head":binding.source_head,
            "retained_path":retained.path,
        }),
    )?;
    event_tx(
        db,
        task,
        "ASSIGNMENT_WORKTREE_AUTO_DISPOSED",
        json!({
            "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
            "path":retained.path,"branch":retained.tree.branch,"why":why,
            "files_checked":loss.files.len(),"commits_checked":loss.commits,
        }),
    )?;
    Ok(true)
}

struct QuestionPolicy {
    required: bool,
    blocked: bool,
    facts: Option<(i64, Value)>,
    keep_both_event: Option<i64>,
    resume_state: Option<String>,
}

impl QuestionPolicy {
    fn actions(&self) -> Vec<&'static str> {
        let mut actions = vec!["preserve_separate"];
        if !self.blocked {
            actions.push(if self.required {
                "retry_integration"
            } else {
                "keep_integration_required"
            });
        }
        if self.keep_both_event.is_some() {
            actions.push("keep_both");
        }
        actions
    }
}

fn question_policy(
    db: &Connection,
    task: &str,
    retained: &Retained,
    reason: &str,
) -> CoreResult<QuestionPolicy> {
    let assignment = &retained.binding.assignment_ref;
    let (state, _) = domain::task_tx(db, task)?;
    let resume_state = match state {
        crate::TaskState::Planning | crate::TaskState::Reconciling => Some(state.as_str().to_owned()),
        crate::TaskState::WaitingUser => db.query_row(
            "SELECT json_extract(e.payload_json,'$.resume_state')
             FROM runtime_events e JOIN pending_questions q ON q.task_id=e.task_id
               AND q.id=json_extract(e.payload_json,'$.question_id')
             WHERE e.task_id=?1 AND e.type='USER_QUESTION_REQUESTED' AND q.assignment_ref=?2
               AND q.status IN ('open','superseded') AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
               AND json_extract(e.payload_json,'$.resume_state') IN ('PLANNING','RECONCILING')
             ORDER BY e.id DESC LIMIT 1",
            (task,assignment), |row| row.get::<_, String>(0),
        ).optional()?,
        _ => None,
    };
    let required = required_on(db, task, Some(assignment))?;
    let facts = refusal_evidence(db, task, &retained.binding, reason, i64::MAX)?;
    let blocked = required
        && resume_state.is_none()
        && retry_already_refused(
            db,
            task,
            &retained.binding,
            reason,
            facts.as_ref().map(|(_, value)| value),
        )?;
    let keep_both_event = facts
        .as_ref()
        .filter(|(_, value)| value["keep_both"].is_object())
        .filter(|_| required && reason == "assignment_worktree_cancelled_changes")
        .map(|(id, _)| *id);
    Ok(QuestionPolicy {
        required,
        blocked,
        facts,
        keep_both_event,
        resume_state,
    })
}

fn publish_authored_question(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
    consultation: &str,
    authored: &crate::channels::TechnicalRecoveryQuestion,
) -> CoreResult<Option<String>> {
    let Some(retained) = observed(db, task, assignment)? else {
        return Ok(None);
    };
    let policy = question_policy(db, task, &retained, reason)?;
    if authored.action_ids() != policy.actions() {
        return Ok(None);
    }
    let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
    let saved = serde_json::to_value(&retained.binding)?;
    let supersedes = db.prepare(
        "SELECT id FROM pending_questions WHERE task_id=?1 AND assignment_ref=?2
          AND dedup_key LIKE 'assignment-checkout-disposition:%'
          AND (status='open' OR (status='superseded' AND EXISTS(
            SELECT 1 FROM runtime_events r WHERE r.task_id=pending_questions.task_id
              AND r.type='ASSIGNMENT_WORKTREE_LEGACY_QUESTION_PARKED'
              AND json_extract(r.payload_json,'$.question_id')=pending_questions.id
              AND NOT EXISTS(SELECT 1 FROM runtime_events other WHERE other.task_id=r.task_id
                AND other.type='USER_QUESTION_REQUESTED' AND EXISTS(
                  SELECT 1 FROM json_each(other.payload_json,'$.supersedes') WHERE value=pending_questions.id)))))
          ORDER BY rowid",
    )?.query_map((task, assignment), |row| row.get::<_,String>(0))?
      .collect::<Result<Vec<_>, _>>()?;
    db.execute(
        "UPDATE pending_questions SET status='superseded',answered_at=?1
         WHERE task_id=?2 AND assignment_ref=?3 AND status='open'
           AND dedup_key LIKE 'assignment-checkout-disposition:%'",
        (crate::now(), task, assignment),
    )?;
    let mut options = authored.stored_options();
    let discard_from = options.len();
    options.extend(discard_options(&retained)?);
    let discard_indices: Vec<usize> = (discard_from..options.len()).collect();
    let keep_both_index = authored
        .action_ids()
        .iter()
        .position(|action| *action == "keep_both");
    db.execute(
        "INSERT INTO pending_questions (id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
         VALUES (?,?,?,?,?,?,'open',?)",
        (&id, task, assignment, format!("{DEDUP_PREFIX}{id}"),
            &authored.text, json!(options).to_string(), crate::now()),
    )?;
    event_tx(
        db,
        task,
        "USER_QUESTION_REQUESTED",
        json!({
            "question_id":id,"assignment_ref":assignment,"question":authored.text,"description":authored.description,
            "options":options,"asked_by":"coordinator","node_question":policy.resume_state.is_none(),
            "technical_recovery_request":consultation,
            "revision":saved["current_revision"],"reason":reason,"assignment_checkout_disposition":saved,
            "required_retry":policy.required,"retry_blocked":policy.blocked,"retry_evidence_event":policy.facts.map(|(id,_)|id),
            "text_resolver_checked":(reason=="assignment_worktree_conflict").then_some(true),
            "keep_both_index":keep_both_index,"ignored_output_blocker_event":policy.keep_both_event,
            "custody_policy":(reason=="assignment_worktree_cancelled_changes").then_some(super::retained_ignored::POLICY_VERSION),
            "resume_state":policy.resume_state,"supersedes":supersedes,"option_ids":authored.action_ids(),
            "discard_indices":discard_indices
        }),
    )?;
    if policy.resume_state.is_some()
        && domain::task_tx(db, task)?.0 != crate::TaskState::WaitingUser
    {
        domain::state_tx(db, task, crate::TaskState::WaitingUser, None)?;
    }
    Ok(Some(id))
}

pub(crate) fn require_purge_safe(db: &Connection, task: &str) -> CoreResult<()> {
    let mut query = db.prepare(
        "SELECT json_extract(payload_json,'$.retained_path') FROM runtime_events
         WHERE task_id=? AND actor='runtime'
           AND ((type='ASSIGNMENT_WORKTREE_RETIRED'
                 AND json_extract(payload_json,'$.reason') IN ('owner_retained_checkout','coordinator_retained_checkout',
                   'runtime_retained_unaccepted_checkout'))
              OR type='ASSIGNMENT_WORKTREE_IGNORED_RETAINED')",
    )?;
    let mut rows = query.query([task])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        if !Path::new(&path)
            .symlink_metadata()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return refuse("assignment_worktree_retained_checkout");
        }
    }
    Ok(())
}

/// The real owner-decision adapter supplies the selected option index. A
/// general owner message or a coordinator's interpretation confers no authority.
pub(crate) fn answer_tx(
    db: &Transaction<'_>,
    task: &str,
    question: &str,
    text: &str,
    selected: Option<usize>,
) -> CoreResult<bool> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events e
         WHERE e.task_id=? AND e.actor='runtime' AND e.type='USER_QUESTION_REQUESTED'
           AND json_extract(e.payload_json,'$.question_id')=?
           AND json_type(e.payload_json,'$.assignment_checkout_disposition')='object'
         ORDER BY e.id DESC LIMIT 1",
            (task, question),
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(false) };
    let packet: Value = serde_json::from_str(&raw)?;
    let selected = selected
        .filter(|index| packet["options"].get(*index).is_some())
        .ok_or(CoreError::Refused(
            "assignment_worktree_disposition_option_required",
        ))?;
    if crate::lifecycle::waits::option_label(&packet["options"][selected]) != Some(text) {
        return refuse("assignment_worktree_disposition_option_required");
    }
    let mut binding: Binding = serde_json::from_value(packet[QUESTION].clone())?;
    let retained = observed(db, task, &binding.assignment_ref)?
        .ok_or(CoreError::Refused("assignment_worktree_disposition_stale"))?;
    if packet["required_retry"] == true
        && binding.owner_epoch < retained.binding.owner_epoch
        && required_on(db, task, Some(&binding.assignment_ref))?
    {
        binding.owner_epoch = retained.binding.owner_epoch;
    }
    if retained.binding != binding {
        return refuse("assignment_worktree_disposition_stale");
    }
    let discard = packet["discard_indices"]
        .as_array()
        .is_some_and(|all| all.iter().any(|i| i.as_u64() == Some(selected as u64)));
    if discard {
        // Irreversible and owner-only: this is the only caller that records it, and
        // only for an option the runtime itself appended and the owner selected.
        let facts = &packet["options"][selected]["discard"];
        let loss = retained.tree.loss()?;
        if facts["digest"].as_str() != Some(loss.digest().as_str()) {
            return refuse("assignment_worktree_disposition_stale");
        }
        let save_patch = facts["save_patch"] == true;
        event_tx(
            db,
            task,
            DISCARD_DECIDED,
            json!({
                "revision":binding.revision,"current_revision":binding.current_revision,
                "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
                "question_id":question,"decided_by":"owner","witness_digest":binding.witness_digest,
                "source_head":binding.source_head,"retained_path":retained.path,
                "file_list_digest":loss.digest(),"file_count":loss.files.len(),
                "bytes":loss.bytes(),"commits":loss.commits,"save_patch":save_patch,
            }),
        )?;
        event_tx(
            db,
            task,
            RETAINED,
            json!({
                "revision":binding.revision,"current_revision":binding.current_revision,
                "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
                "question_id":question,"reason":"owner_discarded_checkout","witness_digest":binding.witness_digest,
                "source_head":binding.source_head,"retained_path":retained.path,
            }),
        )?;
    } else if selected == 0 {
        event_tx(
            db,
            task,
            RETAINED,
            json!({
                "revision":binding.revision,"current_revision":binding.current_revision,
                "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
                "question_id":question,"reason":"owner_retained_checkout","witness_digest":binding.witness_digest,
                "source_head":binding.source_head,"retained_path":retained.path,
            }),
        )?;
    } else if packet["keep_both_index"].as_u64() == Some(selected as u64) {
        let blocker = packet["ignored_output_blocker_event"]
            .as_i64()
            .ok_or(CoreError::Refused("assignment_worktree_disposition_stale"))?;
        if ignored_output_blocker(db, task, &binding.assignment_ref, i64::MAX)?
            .is_none_or(|(id, value)| id != blocker || !value["keep_both"].is_object())
        {
            return refuse("assignment_worktree_disposition_stale");
        }
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH",
            json!({
                "assignment_ref":binding.assignment_ref,"checkout_id":binding.checkout_id,
                "current_revision":binding.current_revision,"current_plan_event":binding.current_plan_event,
                "blocker_event":blocker,"question_id":question
            }),
        )?;
    } else {
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_DISPOSITION_WAIT",
            json!({"question_id":question,"binding":binding}),
        )?;
    }
    if domain::task_tx(db, task)?.0 == crate::TaskState::WaitingUser {
        if let Some(resume) = packet["resume_state"].as_str() {
            event_tx(
                db,
                task,
                "NATIVE_COORDINATOR_RELAUNCH_REQUIRED",
                json!({"question_id":question,"resume_state":resume}),
            )?;
            domain::state_tx(db, task, resume.parse().map_err(CoreError::Refused)?, None)?;
        }
    }
    Ok(true)
}

pub(super) fn scopes_disjoint(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    allow_read_only_without_scope: bool,
) -> CoreResult<bool> {
    let row: Option<(String, String, String, String)> = db
        .query_row(
            &format!(
                "SELECT n.scope_json,next.scope_json,next.role,next.stage
         FROM assignment_worktrees w JOIN runtime_nodes n ON n.task_id=w.task_id
           AND n.revision=w.revision AND n.node_id=w.node_id AND {}
         JOIN runtime_nodes next ON next.task_id=n.task_id
         WHERE w.task_id=?1 AND w.assignment_ref=?2 AND next.revision=?3 AND next.node_id=?4
           AND n.node_id!=next.node_id AND NOT EXISTS(
             SELECT 1 FROM json_each(next.dependencies_json) dep WHERE dep.value=n.node_id)",
                super::recovery::MATCH_NODE
            ),
            (task, assignment, revision, node),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((old, next, role, stage)) = row else {
        return Ok(false);
    };
    if allow_read_only_without_scope
        && policy::node_read_only(db, task, revision, node, &role, &stage)?
    {
        return Ok(true);
    }
    let next: Vec<String> = serde_json::from_str(&next)?;
    let old = policy::effective_scope_tx(db, task, Some(assignment), &old)?;
    let clean = |scope: &[String]| {
        !scope.is_empty()
            && scope
                .iter()
                .all(|path| crate::store::owner_file_leases::RelativePath::new(path).is_ok())
    };
    Ok(clean(&old)
        && clean(&next)
        && !old
            .iter()
            .any(|a| next.iter().any(|b| policy::overlaps(a, b))))
}
