//! Reconcile a committed integration intent without assuming that Git ran.
use super::{
    baseline_delta, destination, installed, ordinary, require_dirty_batch, require_not_denied,
    ORDINARY_BASELINE_BYTES,
};
use crate::{
    error::refuse,
    lifecycle::{domain, event_tx, question_routing},
    ownership::OwnerEpoch,
    scheduler::policy,
    CoreError, CoreResult, Store, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) fn candidate(db: &Connection, task: &str) -> CoreResult<Option<String>> {
    if !installed(db)? {
        return Ok(None);
    }
    Ok(db.query_row(
        "SELECT assignment_ref FROM assignment_worktrees WHERE task_id=? AND state='integrating'
         ORDER BY rowid LIMIT 1",
        [task],
        |row| row.get(0),
    ).optional()?)
}

#[derive(Deserialize)]
struct Evidence {
    source_owner_epoch: i64,
    preparing_owner_epoch: i64,
    target_ref: String,
    before: ordinary::Baseline,
    after: ordinary::Baseline,
    three_way: bool,
}

enum Observed {
    Before,
    After(ordinary::Baseline, bool),
    Uncertain,
}

fn observe(
    store: &Store,
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    intent: &Value,
) -> CoreResult<Observed> {
    let Ok(evidence) = serde_json::from_value::<Evidence>(intent["recovery"].clone()) else {
        return Ok(Observed::Uncertain);
    };
    let resolution = intent["conflict_id"].is_string();
    let (revision, source, witness, scope) =
        super::completed_scope_for(db, task, owner, assignment, "integrating", resolution, true)?;
    let Some(baseline) = source.ordinary_baseline.as_ref() else {
        return Ok(Observed::Uncertain);
    };
    let source_owner: i64 = db.query_row(
        "SELECT owner_epoch FROM assignment_worktrees WHERE task_id=? AND revision=? AND assignment_ref=?",
        (task, revision, assignment),
        |row| row.get(0),
    )?;
    if source_owner != evidence.source_owner_epoch
        || evidence.preparing_owner_epoch < source_owner
        || evidence.preparing_owner_epoch > owner.epoch
        || intent["revision"] != revision
        || intent["checkout_id"] != source.id
        || intent["base"] != source.base_sha
        || source.ordinary_target_ref.as_deref() != Some(&evidence.target_ref)
        || intent["sprint_dirty_batch"] != json!(source.ordinary_batch_id)
        || evidence.before.keys().ne(evidence.after.keys())
    {
        return Ok(Observed::Uncertain);
    }
    require_dirty_batch(db, task, &source)?;
    let target = destination(store, db, task, owner, source.ordinary_batch_id.is_some())?;
    let root = target
        .to_str()
        .ok_or(CoreError::Refused("invalid_project"))?;
    let head = intent["target_head"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?;
    let index = intent["target_index"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?;
    let paths = evidence.before.keys().cloned().collect::<Vec<_>>();
    if intent["target_root_sha256"] != crate::digest(root.as_bytes())
        || intent["effect_paths"] != json!(paths)
        || intent["target_before"]
            != crate::digest(&serde_json::to_vec(&json!([&evidence.before, index]))?)
    {
        return Ok(Observed::Uncertain);
    }
    require_not_denied(db, task, &paths)?;
    policy::require_ordinary_assignment_integration(db, task, root, &paths)?;
    ordinary::require_target(&target, head, Some(&evidence.target_ref))?;
    source.verify(store.key().checkout_root(), &witness)?;
    let delta = baseline_delta(db, task, &source, &scope, baseline)?;
    if intent["patch_digest"] != crate::digest(&serde_json::to_vec(&delta)?)
        || ordinary::index_digest(&target, &paths)? != index
    {
        return Ok(Observed::Uncertain);
    }
    let actual = paths
        .iter()
        .map(|path| Ok((path.clone(), ordinary::version(&target, path)?)))
        .collect::<CoreResult<ordinary::Baseline>>()?;
    // Recheck the checkout identity and index after reading the working files.
    ordinary::require_target(&target, head, Some(&evidence.target_ref))?;
    if ordinary::index_digest(&target, &paths)? != index {
        return Ok(Observed::Uncertain);
    }
    let after_matches =
        actual
            .values()
            .zip(evidence.after.values())
            .all(|(actual, expected)| match (actual, expected) {
                (Some((actual_mode, actual_hash)), Some((expected_mode, expected_hash))) => {
                    actual_mode & 0o100 == expected_mode & 0o100 && actual_hash == expected_hash
                }
                (None, None) => true,
                _ => false,
            });
    let keep_both = serde_json::from_value::<
        Option<BTreeMap<String, super::retained_ignored::Pair>>,
    >(intent["ignored_keep_both"].clone())?;
    let retained_pairs_match = match keep_both {
        Some(pairs) => super::retained_ignored::recheck_pairs(&pairs, &source.path, &target)?,
        None => true,
    };
    let outcome = if after_matches && retained_pairs_match {
        Observed::After(actual, evidence.three_way)
    } else if actual == evidence.before {
        Observed::Before
    } else {
        Observed::Uncertain
    };
    Ok(outcome)
}

fn record_after(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    intent_id: i64,
    intent: &Value,
    after: ordinary::Baseline,
    merged: bool,
) -> CoreResult<()> {
    let paths = after.keys().collect::<Vec<_>>();
    let removed = after
        .iter()
        .filter(|(_, fingerprint)| fingerprint.is_none())
        .map(|(path, _)| path)
        .collect::<Vec<_>>();
    let hashes = after
        .iter()
        .filter_map(|(path, value)| value.as_ref().map(|value| (path, &value.1)))
        .collect::<BTreeMap<_, _>>();
    let digest = crate::digest(&serde_json::to_vec(&after)?);
    let revision = intent["revision"]
        .as_i64()
        .ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?;
    if !intent["partial"].is_null() {
        // Only the free files of the copy were in this transfer: record them and keep
        // the copy bound for its held files.
        let checkout = intent["checkout_id"]
            .as_str()
            .ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?;
        let present = serde_json::from_value::<std::collections::BTreeSet<String>>(
            intent["already_present"].clone(),
        )
        .unwrap_or_default();
        super::record_partial(
            db,
            task,
            assignment,
            revision,
            checkout,
            &after,
            &present,
            &json!({"base":intent["base"],"ordinary_target":intent["target_root_sha256"],
                "sprint_dirty_batch":intent["sprint_dirty_batch"],"target_head":intent["target_head"],
                "reconciled_intent":intent_id}),
        )?;
        let changed = db.execute(
            "UPDATE assignment_worktrees SET state='bound'
             WHERE task_id=? AND revision=? AND assignment_ref=? AND state='integrating'",
            (task, revision, assignment),
        )?;
        if changed != 1 {
            return refuse("assignment_worktree_outcome_unknown");
        }
        return Ok(());
    }
    let event = event_tx(
        db,
        task,
        "ASSIGNMENT_WORKTREE_INTEGRATED",
        json!({
            "revision":revision,"assignment_ref":assignment,"checkout_id":intent["checkout_id"],"base":intent["base"],
            "target_after":digest,"paths":paths,"path_hashes":hashes,"target_fingerprints":after,
            "removed_paths":removed,"ordinary_target":intent["target_root_sha256"],
            "sprint_dirty_batch":intent["sprint_dirty_batch"],"target_head":intent["target_head"],
            "three_way":merged,"conflict_id":intent["conflict_id"],"reconciled_intent":intent_id,
        }),
    )?;
    let changed = db.execute(
        "UPDATE assignment_worktrees SET state='integrated',integrated_digest=?,integrated_event=?
         WHERE task_id=? AND revision=? AND assignment_ref=? AND state='integrating'",
        (digest, event, task, revision, assignment),
    )?;
    if changed != 1 {
        return refuse("assignment_worktree_outcome_unknown");
    }
    super::consultation::supersede_after_transfer(db, task, assignment, event)?;
    let checkout = intent["checkout_id"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?;
    db.execute(
        "DELETE FROM runtime_requests WHERE task_id=?1 AND request_key=?2 AND actor=?3 AND operation=?3",
        (task, checkout, ORDINARY_BASELINE_BYTES),
    )?;
    db.execute(
        "DELETE FROM assignment_worktree_baseline_files WHERE task_id=? AND checkout_id=?",
        (task, checkout),
    )?;
    Ok(())
}

fn ask_owner(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    intent_id: Option<i64>,
    intent: &Value,
) -> CoreResult<()> {
    let reason = "assignment_worktree_outcome_unknown";
    let paths = intent["effect_paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect::<Vec<_>>();
    event_tx(
        db,
        task,
        "ASSIGNMENT_WORKTREE_INTEGRATION_UNCERTAIN",
        json!({
            "assignment_ref":assignment,"intent_event":intent_id,"paths":paths,"reason":reason,
        }),
    )?;
    let (state, _) = domain::task_tx(db, task)?;
    question_routing::stage(db, task, question_routing::Request {
        kind: "checkout_integration_uncertain",
        facts: json!({"assignment_ref":assignment,"intent_event":intent_id,"paths":paths,
            "instruction":"The transfer stopped before a verified receipt was recorded. Both checkouts are preserved. Explain how to compare the affected files, restore the complete version from before or after the transfer, and ask for another read-only observation. If no path is known, state that explicitly."}),
        ordered_actions: &[("recheck_checkout_integration", "Observe the retained before and after fingerprints again without replaying the interrupted transfer or accepting an uncertain outcome.")],
        required_literals: paths.iter().take(6).cloned().collect(),
        opening: json!({"blocker":reason,"coordinator":state==TaskState::Planning,
            "checkout_integration_intent":intent_id}),
        retry: true,
    })
}

/// Returns false when an owner decision is needed. The unresolved paths
/// stay protected while independent tasks keep access to their own paths.
pub(super) fn reconcile(store: &Store, task: &str, owner: &OwnerEpoch) -> CoreResult<bool> {
    let Some(assignment) = store.read(|db| candidate(db, task))? else {
        return Ok(true);
    };
    store.write(|db| {
        crate::ownership::check_tx(db, task, owner)?;
        let state = domain::task_tx(db, task)?.0;
        let planning_settlement = state == TaskState::WaitingUser
            && super::consultation::planning_settlement(db, task)?.as_deref() == Some(assignment.as_str());
        if !planning_settlement && !matches!(state, TaskState::Executing | TaskState::Planning | TaskState::Reconciling) {
            return Ok(false);
        }
        let interrupted: Option<(i64, String)> = db.query_row(
            "SELECT e.id,e.payload_json FROM runtime_events e JOIN assignment_worktrees w ON w.task_id=e.task_id
             WHERE w.task_id=?1 AND w.assignment_ref=?2 AND w.state='integrating' AND e.actor='runtime'
             AND e.type='ASSIGNMENT_WORKTREE_INTEGRATING'
             AND json_extract(e.payload_json,'$.assignment_ref')=w.assignment_ref
             AND json_extract(e.payload_json,'$.revision')=w.revision
             AND json_extract(e.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
             ORDER BY e.id DESC LIMIT 1",
            (task, &assignment), |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        let (id, intent) = match interrupted {
            Some((id, raw)) => (Some(id), serde_json::from_str(&raw)?),
            None => (None, Value::Null),
        };
        let observed = match observe(store, db, task, owner, &assignment, &intent) {
            Ok(observed) => observed,
            Err(error) if matches!(error.code(), "busy" | "assignment_worktree_target_busy") => return Err(error),
            Err(CoreError::Sql(error)) => return Err(CoreError::Sql(error)),
            Err(_) => Observed::Uncertain,
        };
        match observed {
            Observed::After(after, merged) => {
                let id = id.ok_or(CoreError::Refused("assignment_worktree_outcome_unknown"))?;
                record_after(db, task, &assignment, id, &intent, after, merged)?;
                Ok(true)
            }
            Observed::Before => {
                let retry_plan_event: i64 = db.query_row(
                    "SELECT coalesce(max(e.id),0) FROM runtime_events e JOIN runtime_tasks t USING(task_id)
                     WHERE e.task_id=? AND e.actor='runtime' AND e.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                     AND json_extract(e.payload_json,'$.revision')=t.revision",
                    [task], |row| row.get(0),
                )?;
                db.execute(
                    "UPDATE assignment_worktrees SET state='bound' WHERE task_id=? AND assignment_ref=? AND state='integrating'",
                    (task, &assignment),
                )?;
                event_tx(db, task, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED", json!({
                    "assignment_ref":assignment,"revision":intent["revision"],"checkout_id":intent["checkout_id"],
                    "reason":"verified_before_image","reconciled_intent":id,
                    "retry_owner_epoch":owner.epoch,"retry_plan_event":retry_plan_event,
                }))?;
                Ok(true)
            }
            Observed::Uncertain => {
                if !planning_settlement {
                    ask_owner(db, task, &assignment, id, &intent)?;
                }
                Ok(false)
            }
        }
    })
}
