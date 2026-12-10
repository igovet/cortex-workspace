//! Guaranteed cleanup of automatic worker checkouts.
//!
//! A worker checkout is removed once its content is proven to be integrated, or
//! proven unchanged while its task is over. A copy holding changes that were never
//! integrated is kept until the owner decides; nothing here discards it. Removal
//! is split so that no database lane waits for a large tree: [`candidates`] and
//! [`begin`] / [`finish`] are short database steps, [`execute`] is filesystem and
//! Git only. [`reconcile`] runs all of them for callers that own a [`Store`].
use super::{
    checkout::{self, integration::Transfer, ordinary},
    event_tx, installed, retained_ignored, Path, Witness, Worktree,
};
use crate::{error::refuse, CoreError, CoreResult, Store};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Removals per pass. Each can be many gigabytes, so a pass stays bounded.
pub const PASS_REMOVALS: usize = 16;
const PASS_ROWS: usize = 128;
const BATCH_ROWS: i64 = 32;
const ORPHAN_LIMIT: usize = 128;

const REMOVING: &str = "ASSIGNMENT_WORKTREE_REMOVING";
const REMOVED: &str = "ASSIGNMENT_WORKTREE_REMOVED";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cursor(String, i64, String);

#[derive(Clone, Debug, Default)]
pub struct CleanupReport {
    pub removed: u32,
    pub pruned: u32,
    pub reclaimed_bytes: u64,
    /// Copies left in place, with the reason each was kept.
    pub retained: Vec<Value>,
}

#[derive(Clone, Debug)]
enum Subject {
    Recorded {
        task: String,
        revision: i64,
        assignment: String,
        witness: Witness,
    },
    Unrecorded {
        branch: Option<String>,
    },
}

/// One removal that passed its proof.
#[derive(Clone, Debug)]
pub struct Candidate {
    subject: Subject,
    plan: Option<Worktree>,
    path: PathBuf,
    why: &'static str,
    /// The directory is already gone (or a removal was interrupted).
    missing: bool,
    resume: bool,
    /// The owner's recorded decision to discard this copy with its changes.
    discard: Option<Discard>,
}

#[derive(Clone, Debug)]
struct Discard {
    digest: String,
    save_patch: bool,
    patch_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub bytes: u64,
    pub branch_deleted: bool,
    pub pruned: bool,
    /// Where the patch of a discarded copy was saved, and its SHA-256.
    pub patch: Option<(PathBuf, String)>,
}

struct Row {
    task: String,
    revision: i64,
    assignment: String,
    state: String,
    plan_raw: String,
    witness_raw: Option<String>,
    task_state: Option<String>,
    deleting: bool,
    retired_unchanged: bool,
    owner_kept: bool,
    engine_live: bool,
    removing: bool,
    /// The task is paused: resume needs its copies.
    paused: bool,
    /// Payload of the owner's discard decision for this checkout.
    discard: Option<Value>,
}

const SELECT: &str = "SELECT w.task_id,w.revision,w.assignment_ref,w.state,w.plan_json,w.witness_json,
  (SELECT rt.state FROM runtime_tasks rt WHERE rt.task_id=w.task_id),
  EXISTS(SELECT 1 FROM pending_deletions d WHERE d.task_id=w.task_id),
  EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=w.task_id AND r.actor='runtime'
    AND r.type='ASSIGNMENT_WORKTREE_RETIRED'
    AND json_extract(r.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
    AND json_extract(r.payload_json,'$.reason')='cancelled_without_effect'),
  EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=w.task_id AND r.actor='runtime'
    AND r.type='ASSIGNMENT_WORKTREE_RETIRED'
    AND json_extract(r.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
    AND json_extract(r.payload_json,'$.reason')='owner_retained_checkout'),
  EXISTS(SELECT 1 FROM attempt_process_registry q WHERE q.task_id=w.task_id AND q.terminated_at IS NULL)
    OR EXISTS(SELECT 1 FROM trusted_channels c WHERE c.task_id=w.task_id AND c.revoked_at IS NULL),
  EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=w.task_id AND r.actor='runtime' AND r.type='ASSIGNMENT_WORKTREE_REMOVING'
    AND json_extract(r.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')),
  (SELECT r.payload_json FROM runtime_events r WHERE r.task_id=w.task_id AND r.actor='runtime'
    AND r.type='ASSIGNMENT_WORKTREE_DISCARD_DECIDED'
    AND json_extract(r.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
    ORDER BY r.id DESC LIMIT 1)
 FROM assignment_worktrees w
 WHERE w.witness_json IS NOT NULL
  AND NOT EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=w.task_id AND r.actor='runtime'
    AND r.type='ASSIGNMENT_WORKTREE_REMOVED'
    AND json_extract(r.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id'))";

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        task: row.get(0)?,
        revision: row.get(1)?,
        assignment: row.get(2)?,
        state: row.get(3)?,
        plan_raw: row.get(4)?,
        witness_raw: row.get(5)?,
        task_state: row.get(6)?,
        deleting: row.get(7)?,
        retired_unchanged: row.get(8)?,
        owner_kept: row.get(9)?,
        engine_live: row.get(10)?,
        removing: row.get(11)?,
        paused: row.get::<_, Option<String>>(6)?.as_deref() == Some("PAUSED"),
        discard: row
            .get::<_, Option<String>>(12)?
            .and_then(|raw| serde_json::from_str(&raw).ok()),
    })
}

fn one_row(
    db: &Connection,
    task: &str,
    revision: i64,
    assignment: &str,
) -> CoreResult<Option<Row>> {
    Ok(db
        .query_row(
            &format!("{SELECT} AND w.task_id=?1 AND w.revision=?2 AND w.assignment_ref=?3"),
            (task, revision, assignment),
            map_row,
        )
        .optional()?)
}

fn terminal(row: &Row) -> bool {
    row.deleting
        || row
            .task_state
            .as_deref()
            .is_none_or(|state| matches!(state, "FAILED" | "CANCELLED" | "COMPLETED"))
}

/// Proof that the copy's whole transferred content is what was integrated.
fn integrated_proof(
    db: &Connection,
    logical: &Path,
    row: &Row,
    plan: &Worktree,
    witness: &Witness,
) -> CoreResult<()> {
    plan.verify(logical, witness)?;
    if plan.head_commit()? != plan.base_sha {
        return refuse("assignment_worktree_unintegrated_commits");
    }
    let event: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
             AND type='ASSIGNMENT_WORKTREE_INTEGRATING'
             AND json_extract(payload_json,'$.checkout_id')=? ORDER BY id DESC LIMIT 1",
            (&row.task, &plan.id),
            |r| r.get(0),
        )
        .optional()?;
    let event: Value =
        serde_json::from_str(&event.ok_or(CoreError::Refused("assignment_worktree_unproven"))?)?;
    let recorded = event["patch_digest"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_worktree_unproven"))?;
    if !checkout::integration::clean_target_index(&plan.path)? {
        return refuse("assignment_worktree_unintegrated_changes");
    }
    let observed = if plan.ordinary_baseline.is_some() {
        let paths = event["effect_paths"]
            .as_array()
            .ok_or(CoreError::Refused("assignment_worktree_unproven"))?;
        let mut delta = ordinary::Baseline::new();
        for path in paths {
            let path = path
                .as_str()
                .ok_or(CoreError::Refused("assignment_worktree_unproven"))?;
            delta.insert(path.to_owned(), ordinary::version(&plan.path, path)?);
        }
        crate::digest(&serde_json::to_vec(&delta)?)
    } else {
        Transfer::observe(&plan.path, &plan.base_sha)?.digest()
    };
    if observed != recorded {
        return refuse("assignment_worktree_unintegrated_changes");
    }
    Ok(())
}

/// Proof that the copy holds nothing the owner could still want.
fn unchanged_proof(
    db: &Connection,
    logical: &Path,
    row: &Row,
    plan: &Worktree,
    witness: &Witness,
) -> CoreResult<()> {
    plan.verify(logical, witness)?;
    if plan.head_commit()? != plan.base_sha {
        return refuse("assignment_worktree_unintegrated_commits");
    }
    if let Some(baseline) = plan.ordinary_baseline.as_ref() {
        let scope: String = db
            .query_row(
                "SELECT n.scope_json FROM runtime_nodes n WHERE n.task_id=? AND n.revision=? AND n.assignment_ref=?",
                (&row.task, row.revision, &row.assignment),
                |r| r.get(0),
            )
            .optional()?
            .ok_or(CoreError::Refused("assignment_worktree_unproven"))?;
        let scope = crate::scheduler::policy::effective_scope_tx(
            db,
            &row.task,
            Some(&row.assignment),
            &scope,
        )?;
        if !super::baseline_delta(db, &row.task, plan, &scope, baseline)?.is_empty() {
            return refuse("assignment_worktree_unintegrated_changes");
        }
        // Only reproducible ignored output may remain; anything else is work.
        retained_ignored::observe_reproducible_only(
            db,
            &row.task,
            &row.assignment,
            plan,
            &scope,
            baseline,
        )?;
        Ok(())
    } else {
        // Ignored output (build directories, dependencies) is reproducible and
        // goes with the copy; tracked or untracked content never does.
        if Transfer::observe(&plan.path, &plan.base_sha)?.count() != 0
            || !plan.visible_changes()?.is_empty()
        {
            return refuse("assignment_worktree_unintegrated_changes");
        }
        Ok(())
    }
}

fn evaluate(db: &Connection, logical: &Path, row: &Row) -> CoreResult<Option<Candidate>> {
    let plan: Worktree = serde_json::from_str(&row.plan_raw)?;
    let witness: Witness = serde_json::from_str(
        row.witness_raw
            .as_deref()
            .ok_or(CoreError::Refused("assignment_worktree_unproven"))?,
    )?;
    let subject = Subject::Recorded {
        task: row.task.clone(),
        revision: row.revision,
        assignment: row.assignment.clone(),
        witness: witness.clone(),
    };
    let discard = row.discard.as_ref().map(|decided| Discard {
        digest: decided["file_list_digest"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        save_patch: decided["save_patch"] == true,
        patch_dir: None,
    });
    let candidate = |why: &'static str, missing: bool, resume: bool| Candidate {
        subject: subject.clone(),
        path: plan.path.clone(),
        plan: Some(plan.clone()),
        why,
        missing,
        resume,
        discard: discard
            .clone()
            .filter(|_| why == "owner_discard" || why == "resumed"),
    };
    // A paused task's copy is needed to resume. Only proven integration (or the
    // owner's explicit discard) removes it.
    if row.paused && row.state != "integrated" && row.discard.is_none() {
        return refuse("paused_task");
    }
    if row.removing {
        // The removal was authorized by a proof that already passed; finish it.
        return Ok(Some(candidate("resumed", false, true)));
    }
    let missing = plan
        .path
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    match row.state.as_str() {
        "integrated" => {
            if missing {
                return Ok(Some(candidate("integrated", true, false)));
            }
            // Two versions of an ignored file kept apart by the owner's choice
            // stay in the copy, which therefore stays.
            let apart: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
                   AND e.type='ASSIGNMENT_WORKTREE_IGNORED_RETAINED'
                   AND json_extract(e.payload_json,'$.checkout_id')=?2
                   AND json_type(e.payload_json,'$.keep_both') IN ('object','array')
                   AND (SELECT count(*) FROM json_each(e.payload_json,'$.keep_both'))>0)",
                (&row.task, &plan.id),
                |r| r.get(0),
            )?;
            if apart {
                return refuse("assignment_worktree_ignored_output_retained");
            }
            integrated_proof(db, logical, row, &plan, &witness)?;
            Ok(Some(candidate("integrated", false, false)))
        }
        "bound" if row.discard.is_some() => {
            // The owner decided to lose this copy's changes. Nothing else may.
            if row.engine_live {
                return Ok(None);
            }
            if missing {
                return Ok(Some(candidate("directory_missing", true, false)));
            }
            plan.verify(logical, &witness)?;
            let wanted = row.discard.as_ref().map(|d| d["file_list_digest"].as_str());
            if wanted != Some(Some(plan.loss()?.digest().as_str())) {
                return refuse("assignment_worktree_discard_changed");
            }
            Ok(Some(candidate("owner_discard", false, false)))
        }
        "bound" => {
            if row.owner_kept || row.engine_live {
                return Ok(None);
            }
            // The owner removed the folder by hand while the task goes on. When the runtime holds
            // no accepted result for this assignment's node, nothing is pending integration from
            // it: close the binding itself instead of leaving the task blocked on a missing copy.
            if missing && !terminal(row) && !row.paused {
                let accepted: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=?1 AND n.revision=?2
                       AND (n.assignment_ref=?3 OR n.node_id=(SELECT node_id FROM assignment_worktrees
                         WHERE task_id=?1 AND revision=?2 AND assignment_ref=?3))
                       AND n.status='completed' AND n.result_json IS NOT NULL)
                     OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
                       AND e.type='ASSIGNMENT_WORKTREE_INTEGRATING'
                       AND json_extract(e.payload_json,'$.checkout_id')=?4)",
                    (&row.task, row.revision, &row.assignment, &plan.id),
                    |r| r.get(0),
                )?;
                if !accepted {
                    return Ok(Some(candidate(
                        "bound_worktree_removed_outside_cortex_no_unique_work",
                        true,
                        false,
                    )));
                }
            }
            if !(terminal(row) || row.retired_unchanged) {
                return Ok(None);
            }
            if missing {
                return Ok(Some(candidate("directory_missing", true, false)));
            }
            unchanged_proof(db, logical, row, &plan, &witness)?;
            Ok(Some(candidate(
                if terminal(row) {
                    "task_over_unchanged"
                } else {
                    "cancelled_without_effect"
                },
                false,
                false,
            )))
        }
        _ => Ok(None),
    }
}

fn kept(row: &Row, path: &Path, reason: &str) -> Value {
    json!({"task":row.task,"assignment_ref":row.assignment,"path":path,"reason":reason,
        "state":row.state})
}

/// Scan one bounded batch of recorded copies. Returns the copies that passed their
/// proof, the copies kept (with the reason) and the cursor for the next batch.
pub fn candidates(
    db: &Connection,
    logical: &Path,
    after: Option<&Cursor>,
) -> CoreResult<(Vec<Candidate>, Vec<Value>, Option<Cursor>)> {
    if !installed(db)? {
        return Ok((Vec::new(), Vec::new(), None));
    }
    let start = after.cloned().unwrap_or_default();
    let mut statement = db.prepare(&format!(
        "{SELECT} AND (w.task_id,w.revision,w.assignment_ref)>(?1,?2,?3)
         ORDER BY w.task_id,w.revision,w.assignment_ref LIMIT ?4"
    ))?;
    let rows = statement
        .query_map((&start.0, start.1, &start.2, BATCH_ROWS), map_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let full = rows.len() as i64 == BATCH_ROWS;
    let next = rows
        .last()
        .filter(|_| full)
        .map(|row| Cursor(row.task.clone(), row.revision, row.assignment.clone()));
    let mut found = Vec::new();
    let mut retained = Vec::new();
    for row in &rows {
        match evaluate(db, logical, row) {
            Ok(Some(candidate)) => found.push(candidate),
            Ok(None) => {}
            Err(error) => {
                let path = serde_json::from_str::<Value>(&row.plan_raw)
                    .ok()
                    .and_then(|plan| plan["path"].as_str().map(PathBuf::from))
                    .unwrap_or_default();
                // Only a copy that was a removal candidate is worth reporting.
                if row.state == "integrated" || terminal(row) || row.retired_unchanged || row.paused
                {
                    retained.push(kept(row, &path, error.code()));
                }
            }
        }
    }
    Ok((found, retained, next))
}

/// A paused task's store still names this path (even after its row was settled).
fn paused_reference(db: &Connection, path: &Path, branch: Option<&str>) -> CoreResult<bool> {
    for table in ["assignment_worktrees", "review_worktrees"] {
        let present: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
            [table],
            |r| r.get(0),
        )?;
        if present
            && db.query_row(
                &format!(
                "SELECT EXISTS(SELECT 1 FROM {table} w JOIN runtime_tasks t ON t.task_id=w.task_id
                 WHERE t.state='PAUSED' AND (json_extract(w.plan_json,'$.path')=?1
                   OR json_extract(w.plan_json,'$.branch')=?2))"
            ),
                (path.to_str().unwrap_or_default(), branch.unwrap_or("\u{0}")),
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Registered `cw/assignment-*` and `cw/review-*` copies, or copies below the
/// configured worktree root, that no store row names. Removing one still requires
/// the unrecorded proof in [`execute`]; this only lists them.
pub fn unrecorded(
    db: &Connection,
    logical: &Path,
    worktree_root: Option<&Path>,
    retained: &mut Vec<Value>,
) -> CoreResult<Vec<Candidate>> {
    let named = |db: &Connection, table: &str, path: &Path| -> CoreResult<bool> {
        let present: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
            [table],
            |r| r.get(0),
        )?;
        if !present {
            return Ok(false);
        }
        Ok(db.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {table} WHERE json_extract(plan_json,'$.path')=?)"
            ),
            [path.to_str().unwrap_or_default()],
            |r| r.get(0),
        )?)
    };
    let mut found = Vec::new();
    for (path, branch, locked) in checkout::linked_checkouts(logical)? {
        if found.len() >= ORPHAN_LIMIT {
            break;
        }
        let leaf = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let generated = branch
            .as_deref()
            .is_some_and(|b| b.starts_with("cw/assignment-") || b.starts_with("cw/review-"))
            || (worktree_root.is_some_and(|root| path.starts_with(root))
                && (leaf.starts_with("assignment-") || leaf.starts_with("review-")));
        if !generated
            || locked
            || named(db, "assignment_worktrees", &path)?
            || named(db, "review_worktrees", &path)?
            || named(db, "native_worktree_starts", &path)?
        {
            continue;
        }
        if paused_reference(db, &path, branch.as_deref())? {
            retained
                .push(json!({"path":path,"reason":"paused_task","intended":"unrecorded_clean"}));
            continue;
        }
        found.push(Candidate {
            subject: Subject::Unrecorded { branch },
            plan: None,
            path,
            why: "unrecorded_clean",
            missing: false,
            resume: false,
            discard: None,
        });
    }
    Ok(found)
}

/// Record the removal intent after re-proving the candidate in the same transaction.
pub fn begin(db: &Transaction<'_>, logical: &Path, candidate: &Candidate) -> CoreResult<()> {
    let Subject::Recorded {
        task,
        revision,
        assignment,
        ..
    } = &candidate.subject
    else {
        return Ok(());
    };
    let row = one_row(db, task, *revision, assignment)?
        .ok_or(CoreError::Refused("assignment_worktree_stale"))?;
    let current =
        evaluate(db, logical, &row)?.ok_or(CoreError::Refused("assignment_worktree_stale"))?;
    if current.missing != candidate.missing || current.resume != candidate.resume {
        return refuse("assignment_worktree_stale");
    }
    if candidate.resume || !event_target_exists(db, task)? {
        return Ok(());
    }
    let plan = candidate
        .plan
        .as_ref()
        .expect("recorded candidates have a plan");
    event_tx(
        db,
        task,
        REMOVING,
        json!({"revision":revision,"assignment_ref":assignment,"checkout_id":plan.id,
            "path":plan.path,"branch":plan.branch,"reason":candidate.why}),
    )?;
    Ok(())
}

fn event_target_exists(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=?)",
        [task],
        |r| r.get(0),
    )?)
}

/// Filesystem and Git only: needs no database lane. The caller holds the
/// repository lock that serializes all worktree effects.
pub fn execute(logical: &Path, candidate: &Candidate) -> CoreResult<Outcome> {
    match (&candidate.subject, &candidate.plan) {
        (Subject::Recorded { witness, .. }, Some(plan)) => {
            if candidate.missing {
                let branch_deleted = plan.prune_missing(logical, witness)?;
                return Ok(Outcome {
                    bytes: 0,
                    branch_deleted,
                    pruned: true,
                    patch: None,
                });
            }
            let Some(discard) = candidate.discard.as_ref() else {
                let removed = plan.remove_proven(logical, witness, candidate.resume)?;
                return Ok(Outcome {
                    bytes: removed.bytes,
                    branch_deleted: removed.branch_deleted,
                    pruned: false,
                    patch: None,
                });
            };
            // The patch is written (and the copy re-checked against what the owner
            // saw) before anything is deleted; a failure leaves the copy intact.
            let mut patch = None;
            if plan.path.symlink_metadata().is_ok() {
                if plan.loss()?.digest() != discard.digest {
                    return refuse("assignment_worktree_discard_changed");
                }
                if discard.save_patch {
                    let dir = discard
                        .patch_dir
                        .as_deref()
                        .ok_or(CoreError::Refused("assignment_worktree_patch_unavailable"))?;
                    if let Some(parent) = dir.parent() {
                        crate::store::locks::private_directory(parent, true)?;
                    }
                    crate::store::locks::private_directory(dir, true)?;
                    let name = format!(
                        "discarded-worktree-{}.patch",
                        &crate::digest(plan.id.as_bytes())[..16]
                    );
                    patch = Some(plan.save_patch(dir, &name)?);
                }
            }
            let removed = plan.remove_discarded(logical, witness, candidate.resume)?;
            Ok(Outcome {
                bytes: removed.bytes,
                branch_deleted: removed.branch_deleted,
                pruned: false,
                patch,
            })
        }
        (Subject::Unrecorded { branch }, _) => {
            let removed =
                checkout::remove_unrecorded_clean(logical, &candidate.path, branch.as_deref())?;
            Ok(Outcome {
                bytes: removed.bytes,
                branch_deleted: removed.branch_deleted,
                pruned: false,
                patch: None,
            })
        }
        _ => refuse("assignment_worktree_unproven"),
    }
}

/// Record the removal with the bytes it reclaimed.
pub fn finish(db: &Transaction<'_>, candidate: &Candidate, outcome: &Outcome) -> CoreResult<()> {
    let (
        Subject::Recorded {
            task,
            revision,
            assignment,
            ..
        },
        Some(plan),
    ) = (&candidate.subject, &candidate.plan)
    else {
        return Ok(());
    };
    if !event_target_exists(db, task)? {
        return Ok(());
    }
    event_tx(
        db,
        task,
        REMOVED,
        json!({"revision":revision,"assignment_ref":assignment,"checkout_id":plan.id,
            "path":plan.path,"branch":plan.branch,"reason":candidate.why,
            "reclaimed_bytes":outcome.bytes,"branch_deleted":outcome.branch_deleted,
            "directory_missing":outcome.pruned,
            "patch_path":outcome.patch.as_ref().map(|(path, _)| path),
            "patch_sha256":outcome.patch.as_ref().map(|(_, digest)| digest)}),
    )?;
    db.execute(
        "DELETE FROM assignment_worktree_baseline_files WHERE task_id=? AND checkout_id=?",
        (task, &plan.id),
    )?;
    Ok(())
}

fn account(report: &mut CleanupReport, outcome: &Outcome) {
    if outcome.pruned {
        report.pruned += 1;
    } else {
        report.removed += 1;
    }
    report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(outcome.bytes);
}

fn failed(retained: &mut Vec<Value>, candidate: &Candidate, error: &CoreError) {
    retained.push(json!({"path":candidate.path,"reason":error.code(),"intended":candidate.why}));
}

/// Scan one bounded pass and record the removal intent of every copy that passes
/// its proof. Short database steps only; nothing is deleted here.
pub fn plan(
    store: &Store,
    worktree_root: Option<&Path>,
) -> CoreResult<(Vec<Candidate>, Vec<Value>)> {
    let logical = store.key().checkout_root().to_owned();
    let mut retained = Vec::new();
    let mut cursor: Option<Cursor> = None;
    let mut scanned = 0;
    let mut work = Vec::new();
    loop {
        let (found, kept, next) = store.read(|db| candidates(db, &logical, cursor.as_ref()))?;
        scanned += BATCH_ROWS as usize;
        work.extend(found);
        retained.extend(kept);
        cursor = next;
        if cursor.is_none() || scanned >= PASS_ROWS || work.len() >= PASS_REMOVALS {
            break;
        }
    }
    // Registered-but-unrecorded copies are only discoverable in a Git checkout. A
    // project folder that is not one (or whose listing fails) has none to find; that
    // never hides the recorded candidates above, it is only reported as kept.
    if logical.join(".git").exists() {
        match store.read(|db| unrecorded(db, &logical, worktree_root, &mut retained)) {
            Ok(found) => work.extend(found),
            Err(error) => retained.push(json!({
                "path":logical,"reason":error.code(),"intended":"unrecorded_scan"
            })),
        }
    }
    for candidate in &mut work {
        if let (Subject::Recorded { task, .. }, Some(discard)) =
            (&candidate.subject, candidate.discard.as_mut())
        {
            discard.patch_dir = Some(store.key().directory().join(task).join("attachments"));
        }
    }
    let mut begun = Vec::new();
    for candidate in work.into_iter().take(PASS_REMOVALS) {
        match store.write(|db| begin(db, &logical, &candidate)) {
            Ok(()) => begun.push(candidate),
            Err(error) => failed(&mut retained, &candidate, &error),
        }
    }
    Ok((begun, retained))
}

/// Delete the planned copies (filesystem and Git only; hold the repository lock).
pub fn run(logical: &Path, planned: Vec<Candidate>) -> Vec<(Candidate, CoreResult<Outcome>)> {
    planned
        .into_iter()
        .map(|candidate| {
            let outcome = execute(logical, &candidate);
            (candidate, outcome)
        })
        .collect()
}

/// Record the outcomes of [`run`] and total them.
pub fn settle(
    store: &Store,
    results: Vec<(Candidate, CoreResult<Outcome>)>,
    mut retained: Vec<Value>,
) -> CleanupReport {
    let mut report = CleanupReport::default();
    for (candidate, outcome) in results {
        match outcome {
            Ok(outcome) => match store.write(|db| finish(db, &candidate, &outcome)) {
                Ok(()) => account(&mut report, &outcome),
                Err(error) => failed(&mut retained, &candidate, &error),
            },
            Err(error) => failed(&mut retained, &candidate, &error),
        }
    }
    report.retained = retained;
    report
}

/// One bounded pass for callers that own a store (and hold the repository lock):
/// recorded copies first, then registered copies no row names. Never removes a
/// copy that holds unintegrated changes.
pub fn reconcile(store: &Store, worktree_root: Option<&Path>) -> CoreResult<CleanupReport> {
    let logical = store.key().checkout_root().to_owned();
    let (planned, retained) = plan(store, worktree_root)?;
    Ok(settle(store, run(&logical, planned), retained))
}

/// Remove integrated copies of one task right after a transfer. Best effort: a
/// copy that cannot be proven stays for the next pass.
pub fn remove_integrated(store: &Store, task: &str) -> CoreResult<CleanupReport> {
    let logical = store.key().checkout_root().to_owned();
    let mut report = CleanupReport::default();
    let rows: Vec<Row> = store.read(|db| {
        if !installed(db)? {
            return Ok(Vec::new());
        }
        let mut statement = db.prepare(&format!(
            "{SELECT} AND w.task_id=?1 AND w.state='integrated' ORDER BY w.integrated_event"
        ))?;
        let rows = statement
            .query_map([task], map_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    })?;
    for row in rows {
        let candidate = store.read(|db| evaluate(db, &logical, &row));
        let candidate = match candidate {
            Ok(Some(candidate)) => candidate,
            Ok(None) => continue,
            Err(error) => {
                let path = serde_json::from_str::<Value>(&row.plan_raw)
                    .ok()
                    .and_then(|plan| plan["path"].as_str().map(PathBuf::from))
                    .unwrap_or_default();
                report.retained.push(kept(&row, &path, error.code()));
                continue;
            }
        };
        let result = store
            .write(|db| begin(db, &logical, &candidate))
            .and_then(|()| execute(&logical, &candidate));
        match result {
            Ok(outcome) => {
                store.write(|db| finish(db, &candidate, &outcome))?;
                account(&mut report, &outcome);
            }
            Err(error) => failed(&mut report.retained, &candidate, &error),
        }
    }
    Ok(report)
}
