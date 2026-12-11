//! Assignment copies that hold only what provisioning seeded into them.
//!
//! An ordinary-isolation copy starts with the project checkout's uncommitted state
//! copied in, and provisioning records every seeded path with its content fingerprint
//! in the baseline journal (`assignment_worktree_baseline_files`). Those files are the
//! owner's or another task's in-progress work, not this assignment's. When the copy has
//! no commit above its base and every file still equals that journal (no path changed,
//! added or restored, and only seeded or reproducible ignored output), it holds no work
//! of this task. The runtime then closes the record itself instead of asking the owner:
//! the record is retired with [`REASON`] and the folder is left in place untouched. The
//! normal cleanup pass removes it only after the task is over and its own unchanged
//! proof passes. Any difference from the seed still counts as work.
use super::{
    baseline_delta, event_tx, missing, policy, record_ignored_custody, retained_ignored,
    visit_journal, CoreResult, Worktree,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;
use sha2::{Digest, Sha256};

/// Reason recorded on `ASSIGNMENT_WORKTREE_RETIRED` for a copy holding only its seed.
pub(crate) const REASON: &str = "runtime_retained_seeded_checkout";

/// The seed journal of one copy: number of seeded paths and a digest of paths and
/// fingerprints, in path order.
fn seed_digest(db: &Connection, task: &str, checkout: &str) -> CoreResult<(u64, String)> {
    let mut hash = Sha256::new();
    let mut count = 0u64;
    visit_journal(db, task, checkout, &mut |path, fingerprint| {
        let value = serde_json::to_vec(&json!([path, fingerprint]))?;
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(&value);
        count += 1;
        Ok(())
    })?;
    Ok((count, format!("{:x}", hash.finalize())))
}

/// Retire `assignment`'s bound copy when it holds only its seed. Returns false, changing
/// nothing, when the copy is not an ordinary-isolation copy, has a commit, differs from
/// its seed in any path, holds unclassified ignored output, has an accepted result, or
/// cannot be observed.
pub(super) fn retire_tx(
    db: &Connection,
    task: &str,
    assignment: &str,
    tree: &Worktree,
    current_revision: i64,
    source_head: &str,
) -> CoreResult<bool> {
    let Some(baseline) = tree.ordinary_baseline.as_ref() else {
        return Ok(false);
    };
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT w.revision,n.scope_json FROM assignment_worktrees w
             JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
               AND n.node_id=w.node_id
             WHERE w.task_id=? AND w.assignment_ref=? AND w.state='bound'
               AND json_extract(w.plan_json,'$.id')=?",
            (task, assignment, &tree.id),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((revision, scope)) = row else {
        return Ok(false);
    };
    if source_head != tree.base_sha
        || missing::accepted_work(db, task, revision, assignment, &tree.id)?
    {
        return Ok(false);
    }
    let scope = policy::effective_scope_tx(db, task, Some(assignment), &scope)?;
    let Ok(delta) = baseline_delta(db, task, tree, &scope, baseline) else {
        return Ok(false);
    };
    if !delta.is_empty() {
        return Ok(false);
    }
    let Ok(custody) =
        retained_ignored::observe_reproducible_only(db, task, assignment, tree, &scope, baseline)
    else {
        return Ok(false);
    };
    if let Some(custody) = custody {
        record_ignored_custody(db, task, assignment, revision, &tree.id, &custody)?;
    }
    let (seeded_files, seed_digest) = seed_digest(db, task, &tree.id)?;
    event_tx(
        db,
        task,
        "ASSIGNMENT_WORKTREE_RETIRED",
        json!({
            "revision":revision,"current_revision":current_revision,
            "assignment_ref":assignment,"checkout_id":tree.id,"reason":REASON,
            "closed_by":"runtime","source_head":source_head,"path":tree.path,
            "branch":tree.branch,"folder_left_in_place":true,
            "seeded_files":seeded_files,"seed_digest":seed_digest,
        }),
    )?;
    Ok(true)
}
