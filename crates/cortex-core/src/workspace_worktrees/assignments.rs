//! Checkout custody for execution assignments. Pending effects survive restart.
use super::{checkout, ExecutionCheckout, Witness, Worktree};
use crate::{
    error::refuse, lifecycle::event_tx, ownership, scheduler::policy, CoreError, CoreResult, Store,
};
use checkout::integration::Fingerprint as FileFingerprint;
use checkout::{ordinary, OrdinaryBaseline};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

#[path = "assignments/busy_transfer.rs"]
pub(crate) mod busy_transfer;
#[path = "assignments/cleanup.rs"]
pub mod cleanup;
#[path = "assignments/disposition.rs"]
pub(crate) mod disposition;
pub use disposition::consultation;
#[path = "assignments/interrupted.rs"]
mod interrupted;
#[path = "assignments/missing.rs"]
pub(crate) mod missing;
#[path = "assignments/planning_wait.rs"]
mod planning_wait;
pub(crate) use planning_wait::pending_on as planning_wait_pending;
pub use planning_wait::recheck_tx as planning_wait_tx;
#[path = "assignments/recovery.rs"]
pub(crate) mod recovery;
#[path = "assignments/retained_ignored.rs"]
mod retained_ignored;
#[path = "assignments/review.rs"]
pub(crate) mod review;
#[path = "assignments/seeded.rs"]
pub(crate) mod seeded;
#[path = "assignments/sprint.rs"]
pub(crate) mod sprint;
pub use review::{
    cleanup_review, defer_review, defer_snapshot, provision_review, retired_review_batch,
    review_bound, review_selected, review_source_digest, SnapshotDeferral,
};

pub fn needs_execution_recovery(db: &Connection, task: &str, revision: i64) -> CoreResult<bool> {
    recovery::needs_execution_recovery(db, task, revision)
}

pub fn has_compatible_bound_recovery(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(installed(db)? && recovery::has_compatible_bound(db, task)?)
}

pub fn sprint_unsettled_peer_effect(
    db: &Connection,
    task: &str,
    settled_drafts: &std::collections::HashSet<String>,
) -> CoreResult<Option<String>> {
    sprint::unsettled_peer_effect(db, task, settled_drafts)
}

const ORDINARY_BASELINE_BYTES: &str = "ordinary-worktree-baseline";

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
CREATE TABLE IF NOT EXISTS assignment_worktree_baseline_files (
 task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
 checkout_id TEXT NOT NULL,
 path TEXT NOT NULL,
 fingerprint_json TEXT NOT NULL,
 retained_text TEXT,
 verified INTEGER NOT NULL DEFAULT 0 CHECK(verified IN (0,1)),
 PRIMARY KEY(task_id,checkout_id,path)
) WITHOUT ROWID;
"#;

const BASELINE_JOURNAL_VERSION: u32 = 1;

fn baseline_lookup(
    db: &Connection,
    task: &str,
    checkout_id: &str,
    path: &str,
) -> CoreResult<Option<Option<FileFingerprint>>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT fingerprint_json FROM assignment_worktree_baseline_files
         WHERE task_id=? AND checkout_id=? AND path=?",
            (task, checkout_id, path),
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

fn visit_journal(
    db: &Connection,
    task: &str,
    checkout_id: &str,
    emit: &mut dyn FnMut(&str, Option<FileFingerprint>) -> CoreResult<()>,
) -> CoreResult<()> {
    let mut statement = db.prepare(
        "SELECT path,fingerprint_json FROM assignment_worktree_baseline_files
         WHERE task_id=? AND checkout_id=? ORDER BY path",
    )?;
    let mut rows = statement.query((task, checkout_id))?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let raw: String = row.get(1)?;
        emit(&path, serde_json::from_str(&raw)?)?;
    }
    Ok(())
}

type BaselineRow = (String, String, Option<String>);

fn record_baseline_rows(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    revision: i64,
    checkout_id: &str,
    rows: &mut Vec<BaselineRow>,
    verify: bool,
) -> CoreResult<()> {
    if rows.is_empty() {
        return Ok(());
    }
    store.write(|db| {
        if active_execution(db, task, owner, assignment)? != revision {
            return refuse("assignment_worktree_revision_changed");
        }
        require_unlaunched(db, task, assignment)?;
        for (path, fingerprint, contents) in rows.iter() {
            if verify {
                if db.execute(
                    "UPDATE assignment_worktree_baseline_files SET verified=1
                     WHERE task_id=? AND checkout_id=? AND path=? AND fingerprint_json=?",
                    (task, checkout_id, path, fingerprint),
                )? != 1
                {
                    return refuse("assignment_worktree_conflict");
                }
            } else if db.execute(
                "INSERT INTO assignment_worktree_baseline_files
                    (task_id,checkout_id,path,fingerprint_json,retained_text)
                 VALUES (?,?,?,?,?) ON CONFLICT(task_id,checkout_id,path) DO UPDATE SET
                    fingerprint_json=excluded.fingerprint_json
                 WHERE fingerprint_json=excluded.fingerprint_json",
                (task, checkout_id, path, fingerprint, contents),
            )? != 1
            {
                return refuse("assignment_worktree_conflict");
            }
        }
        Ok(())
    })?;
    rows.clear();
    Ok(())
}

fn hydrate_journal(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    revision: i64,
    target: &Path,
    plan: &Worktree,
    scope: &[String],
) -> CoreResult<()> {
    let mut buffer = Vec::new();
    let mut buffered_bytes = 0usize;
    ordinary::scan_baseline(
        target,
        &plan.base_sha,
        scope,
        Some(&plan.path),
        |path, state, contents| {
            buffered_bytes += contents.as_ref().map_or(0, String::len);
            buffer.push((path.to_owned(), serde_json::to_string(&state)?, contents));
            if buffer.len() >= 128 || buffered_bytes >= 1024 * 1024 {
                record_baseline_rows(
                    store,
                    task,
                    owner,
                    assignment,
                    revision,
                    &plan.id,
                    &mut buffer,
                    false,
                )?;
                buffered_bytes = 0;
            }
            Ok(())
        },
    )?;
    record_baseline_rows(
        store,
        task,
        owner,
        assignment,
        revision,
        &plan.id,
        &mut buffer,
        false,
    )?;
    ordinary::visit_baseline(target, &plan.base_sha, scope, |path, state| {
        buffer.push((path.to_owned(), serde_json::to_string(&state)?, None));
        if buffer.len() >= 128 {
            record_baseline_rows(
                store,
                task,
                owner,
                assignment,
                revision,
                &plan.id,
                &mut buffer,
                true,
            )?;
        }
        Ok(())
    })?;
    record_baseline_rows(
        store,
        task,
        owner,
        assignment,
        revision,
        &plan.id,
        &mut buffer,
        true,
    )?;
    ordinary::require_target(target, &plan.base_sha, plan.ordinary_target_ref.as_deref())
}

fn baseline_delta(
    db: &Connection,
    task: &str,
    source: &Worktree,
    scope: &[String],
    baseline: &OrdinaryBaseline,
) -> CoreResult<ordinary::Baseline> {
    match baseline {
        OrdinaryBaseline::Legacy(map) => {
            ordinary::delta(&source.path, &source.base_sha, scope, map)
        }
        OrdinaryBaseline::Journal {
            manifest_version: BASELINE_JOURNAL_VERSION,
        } => ordinary::delta_with_lookup(
            &source.path,
            &source.base_sha,
            scope,
            |emit| visit_journal(db, task, &source.id, emit),
            |path| baseline_lookup(db, task, &source.id, path),
        ),
        OrdinaryBaseline::Journal { .. } => refuse("assignment_worktree_unobserved"),
    }
}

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
        &format!(
            "SELECT EXISTS(SELECT 1 FROM assignment_worktrees w
            WHERE w.task_id=? AND w.state!='integrated' AND {})",
            recovery::NOT_RETIRED
        ),
        [task],
        |r| r.get(0),
    )?)
}

fn unsettled_copies(db: &Connection, task: &str) -> CoreResult<Vec<(String, i64, String)>> {
    let mut query = db.prepare(&format!(
        "SELECT w.assignment_ref,w.revision,w.state FROM assignment_worktrees w
         WHERE w.task_id=? AND w.state!='integrated' AND {} ORDER BY w.rowid",
        recovery::NOT_RETIRED,
    ))?;
    let rows = query.query_map([task], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Hold a new plan or sprint revision review before publishing it. The owner
/// decision binds to the old plan and checkout while the two remain current.
pub(crate) fn hold_submission_tx(
    db: &Transaction<'_>,
    task: &str,
) -> CoreResult<Option<serde_json::Value>> {
    // A copy whose folder is gone and that holds nothing is closed here, before the plan is
    // judged: the owner is never asked to repair a record the runtime can settle itself.
    missing::close_missing_tx(db, task)?;
    // A copy removed with accepted, unintegrated work, or one whose Git registration is gone,
    // is closed too. Lost accepted work is returned once so the coordinator plans it again.
    let lost = missing::settle_unreachable_tx(db, task)?;
    if !lost.is_empty() {
        let (state, revision) = crate::lifecycle::domain::task_tx(db, task)?;
        return Ok(Some(
            json!({"recorded":false,"state":state,"revision":revision,
            "reason":"assignment_work_lost","lost_work":lost,
            "message":"Nothing was recorded. The listed nodes' accepted results were in assignment copies that were removed before the runtime integrated them, so that work is not in the project. The runtime closed those copies itself (a branch it left is kept). Plan that work again in this plan and submit it with a fresh request_key. Do not inspect or repair the copies and do not ask the owner about them."}),
        ));
    }
    if !unsettled(db, task)? {
        return Ok(None);
    }
    let rows = unsettled_copies(db, task)?;
    let reason: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.reason') FROM runtime_events
         WHERE task_id=? AND actor='runtime' AND type='NATIVE_DRIVER_STOPPED'
           AND json_extract(payload_json,'$.reason') IN
             ('assignment_worktree_unsupported_patch','native_continuation_unavailable')
         ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    let reason = match reason.as_deref() {
        Some("assignment_worktree_unsupported_patch") => "assignment_worktree_unsupported_patch",
        Some("native_continuation_unavailable") => "native_continuation_unavailable",
        _ => "assignment_worktree_unintegrated",
    };
    let mut question = None;
    let mut unreachable = false;
    for (assignment, _, state) in &rows {
        if state != "bound" || disposition::required_on(db, task, Some(assignment))? {
            continue;
        }
        // An accepted result waiting only for a busy destination keeps its transfer
        // required by the runtime: no owner question, and the plan is judged.
        if busy_transfer::keep_tx(db, task, assignment)?
            || busy_transfer::kept_on(db, task, Some(assignment))?
        {
            continue;
        }
        // A copy the runtime cannot observe right now (for example a folder on a volume
        // that is not mounted) keeps its record; the plan is held, never refused for it.
        let asked = match disposition::ask_tx(db, task, assignment, reason) {
            Ok(asked) => asked,
            Err(CoreError::Refused(code)) if code.starts_with("worktree_") => {
                unreachable = true;
                false
            }
            Err(error) => return Err(error),
        };
        if asked {
            question = db
                .query_row(
                    "SELECT id FROM pending_questions WHERE task_id=? AND assignment_ref=?
                 AND dedup_key LIKE 'assignment-checkout-disposition:%' AND status='open'
                 ORDER BY rowid DESC LIMIT 1",
                    (task, assignment),
                    |row| row.get::<_, String>(0),
                )
                .optional()?;
            // A copy the runtime settled itself holds no question: settle the next one.
            if question.is_some() {
                break;
            }
        }
    }
    // Disposition may have retired copies in this transaction. Use one fresh
    // list for admission and the held reply. Busy transfers wait on execution.
    let mut blockers = Vec::new();
    for row in unsettled_copies(db, task)? {
        if !busy_transfer::kept_on(db, task, Some(&row.0))? {
            blockers.push(row);
        }
    }
    if question.is_none() && !unreachable && blockers.is_empty() {
        return Ok(None);
    }
    if question.is_none() {
        let (phase, revision) = crate::lifecycle::domain::task_tx(db, task)?;
        if let Some((assignment, source_revision, _)) = blockers
            .iter()
            .find(|(_, _, state)| state == "provisioning")
            .filter(|_| {
                matches!(
                    phase,
                    crate::TaskState::Planning | crate::TaskState::Reconciling
                )
            })
        {
            let existing: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
                 AND type='ASSIGNMENT_WORKTREE_PROVISIONING_UNCERTAIN'
                 AND json_extract(payload_json,'$.assignment_ref')=?2
                 AND json_extract(payload_json,'$.revision')=?3)",
                (task, assignment, source_revision),
                |row| row.get(0),
            )?;
            if !existing {
                event_tx(
                    db,
                    task,
                    "ASSIGNMENT_WORKTREE_PROVISIONING_UNCERTAIN",
                    json!({
                        "assignment_ref":assignment,"revision":source_revision,
                        "current_revision":revision,"reason":"assignment_worktree_outcome_unknown",
                    }),
                )?;
            }
        }
    }
    let (state, revision) = crate::lifecycle::domain::task_tx(db, task)?;
    // The copies are runtime-owned: the message says what the runtime does with them and
    // what the coordinator does meanwhile, never that a model or the owner repairs them.
    let message = if question.is_some() {
        "Nothing was recorded. The runtime asked the owner (question_id) what to do with work left in an assignment copy; it holds this plan until that answer. Do not inspect or repair the copies and do not ask the owner about them again. End the turn; planning resumes after the answer."
    } else if unreachable {
        "Nothing was recorded. An assignment copy cannot be observed right now (for example its folder is on a volume that is not mounted). End the turn. The runtime keeps its record and rechecks it without another model turn; planning resumes when the copy is settled. Do not inspect or repair it and do not ask the owner about it. When planning resumes, submit the plan with a fresh request_key."
    } else {
        "Nothing was recorded. End the turn. The runtime settles the listed assignment copies itself through its scoped checkout decision or cleanup pass and resumes planning afterward, without more model turns while it waits. Do not inspect or repair the copies and do not ask the owner about them. When planning resumes, submit the plan with a fresh request_key."
    };
    let held = json!({"recorded":false,"state":state,"revision":revision,
        "reason":reason,"question_id":question,"blocked_worktrees":blockers.into_iter().map(|(assignment, revision, state)|
            json!({"assignment_ref":assignment,"revision":revision,"checkout_state":state}))
            .collect::<Vec<_>>(),
        "message":message});
    planning_wait::record_tx(db, task, &held)?;
    Ok(Some(held))
}

pub(crate) fn ordinary_unsettled(db: &Connection, task: &str) -> CoreResult<bool> {
    if !installed(db)? {
        return Ok(false);
    }
    Ok(db.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM assignment_worktrees w
         WHERE w.task_id=? AND w.state!='integrated'
           AND json_type(w.plan_json,'$.ordinary_baseline')='object' AND {})",
            recovery::NOT_RETIRED
        ),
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
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=w.task_id
               AND e.actor='runtime' AND e.type='ASSIGNMENT_WORKTREE_INTEGRATION_UNCERTAIN'
               AND json_extract(e.payload_json,'$.intent_event')=(
                   SELECT max(i.id) FROM runtime_events i WHERE i.task_id=w.task_id
                   AND i.type='ASSIGNMENT_WORKTREE_INTEGRATING'
                   AND json_extract(i.payload_json,'$.assignment_ref')=w.assignment_ref))
         ORDER BY w.rowid LIMIT 1",
            [root],
            |r| r.get(0),
        )
        .optional()?)
}

/// Report the retained scope of a path-bound integration. Unknown or legacy
/// effects preserve the destination-wide fence.
pub(crate) fn integration_overlaps(
    db: &Connection,
    root: &str,
    overlaps: impl Fn(&Path) -> bool,
) -> CoreResult<Option<String>> {
    integration_overlaps_except(db, root, None, overlaps)
}

pub(crate) fn integration_overlaps_except(
    db: &Connection,
    root: &str,
    except: Option<&str>,
    overlaps: impl Fn(&Path) -> bool,
) -> CoreResult<Option<String>> {
    if !installed(db)? {
        return Ok(None);
    }
    let mut query = db.prepare(
        "SELECT w.task_id, (SELECT json_extract(e.payload_json,'$.effect_paths')
         FROM runtime_events e WHERE e.task_id=w.task_id
           AND e.actor='runtime' AND e.type='ASSIGNMENT_WORKTREE_INTEGRATING'
           AND json_extract(e.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
           AND json_extract(e.payload_json,'$.assignment_ref')=w.assignment_ref
           AND json_extract(e.payload_json,'$.revision')=w.revision
           AND json_extract(e.payload_json,'$.target_root_sha256')=?2
         ORDER BY e.id DESC LIMIT 1)
         FROM assignment_worktrees w JOIN tasks t ON t.id=w.task_id
         WHERE w.state='integrating' AND w.task_id IS NOT ?3
           AND coalesce((SELECT workspace_root FROM task_workspaces WHERE task_id=t.id),t.project_root)=?1
         ORDER BY w.rowid"
    )?;
    let mut rows = query.query((root, crate::digest(root.as_bytes()), except))?;
    while let Some(row) = rows.next()? {
        let paths: Option<String> = row.get(1)?;
        let paths = paths
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok());
        if paths.is_none_or(|paths| {
            paths.iter().any(|path| {
                crate::store::owner_file_leases::RelativePath::new(path).is_err()
                    || overlaps(&Path::new(root).join(path))
            })
        }) {
            return Ok(Some(row.get(0)?));
        }
    }
    Ok(None)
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
    use_task_checkout: bool,
) -> CoreResult<std::path::PathBuf> {
    let logical = store.key().checkout_root();
    require_target(db, task, logical)?;
    if !use_task_checkout {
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
    let (revision, prior, sprint, target, ordinary_scope, dirty_batch) = store.read(|db| {
        require_target(db, task, logical)?;
        let revision = active_execution(db, task, owner, assignment)?;
        let dirty_batch = selected_dirty_batch(db, task, assignment)?;
        if dirty_batch.is_some() && sprint::dirty_batch_id(db, task)? != dirty_batch {
            return refuse("worktree_binding_invalid");
        }
        let sprint = if dirty_batch.is_none() {
            sprint::cohort(db, task)?
        } else {
            None
        };
        let target = destination(
            store,
            db,
            task,
            owner,
            sprint.is_some() || dirty_batch.is_some(),
        )?;
        Ok((
            revision,
            resolve_on(store.key(), db, task, owner, assignment)?,
            sprint,
            target,
            ordinary_scope(db, task, assignment, revision)?,
            dirty_batch,
        ))
    })?;
    if let Some(result) = prior {
        return Ok(result);
    }
    let id = format!("{task}:{revision}:{assignment}");
    let digest = crate::digest(logical.as_os_str().as_encoded_bytes());
    let mut plan = if let Some(sprint) = &sprint {
        sprint.require_target(&target, &sprint.head)?;
        checkout::plan_at(
            logical,
            directory,
            &digest,
            &id,
            "assignment",
            Some(&sprint.head),
        )?
    } else if dirty_batch.is_some() {
        let head = checkout::rework_base(&target, None, true)?;
        checkout::plan_at(logical, directory, &digest, &id, "assignment", Some(&head))?
    } else {
        checkout::plan(logical, directory, &digest, &id, "assignment")?
    };
    if let Some(scope) = &ordinary_scope {
        plan.ordinary_batch_id = dirty_batch;
        plan.ordinary_declared_scope = Some(scope.clone());
        plan.ordinary_target_root = Some(crate::digest(target.as_os_str().as_encoded_bytes()));
        plan.ordinary_target_ref = Some(checkout::ordinary::documented_ref(&target)?);
        plan.ordinary_baseline = Some(OrdinaryBaseline::Journal {
            manifest_version: BASELINE_JOURNAL_VERSION,
        });
        checkout::ordinary::require_target(
            &target,
            &plan.base_sha,
            plan.ordinary_target_ref.as_deref(),
        )?;
    }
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
    if let Some(scope) = &ordinary_scope {
        hydrate_journal(
            store, task, owner, assignment, revision, &target, &plan, scope,
        )?;
    }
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
        if ordinary_scope.is_some()
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM assignment_worktree_baseline_files
             WHERE task_id=? AND checkout_id=? AND verified=0)",
                (task, &plan.id),
                |row| row.get::<_, bool>(0),
            )?
        {
            return refuse("assignment_worktree_conflict");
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
    if review::reserved(db, task, assignment)? {
        return review::resolve_on(key, db, task, owner, assignment).map(Some);
    }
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
    if review::reserved(db, task, assignment)? {
        return review::require_launch(db, task, owner, assignment, checkout);
    }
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
    if review::reserved(db, task, assignment)? {
        return review::root_on(db, task, assignment);
    }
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
    let ordinary = db
        .query_row(
            "SELECT assignment_ref FROM assignment_worktrees
         WHERE task_id=? AND json_extract(plan_json,'$.id')=?",
            (task, checkout["id"].as_str()),
            |r| r.get(0),
        )
        .optional()?;
    if ordinary.is_some() {
        return Ok(ordinary);
    }
    // Private review worktrees are retained in their own authority table.
    // Carrying only the checkout id is intentional, so recover the exact
    // assignment before the launch-time binding recheck instead of falling
    // back to the task's shared checkout.
    review::assignment_for_receipt(db, task, checkout)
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
    Ok(Some(worktree))
}

fn legacy_checkpoint_observation(
    db: &Connection,
    task: &str,
    worktree: &Worktree,
) -> CoreResult<serde_json::Value> {
    if !checkout::integration::clean_target_index(&worktree.path)? {
        return refuse("assignment_worktree_conflict");
    }
    let patch_digest = if let Some(baseline) = &worktree.ordinary_baseline {
        let changes = baseline_delta(
            db,
            task,
            worktree,
            worktree
                .ordinary_declared_scope
                .as_deref()
                .unwrap_or(&[".".into()]),
            baseline,
        )?;
        crate::digest(&serde_json::to_vec(&changes)?)
    } else {
        checkout::integration::Transfer::observe(&worktree.path, &worktree.base_sha)?.digest()
    };
    Ok(json!({"checkout_id":worktree.id,"base":worktree.base_sha,"patch_digest":patch_digest}))
}

fn checkpoint_observation(worktree: &Worktree) -> CoreResult<serde_json::Value> {
    checkpoint_observation_for(worktree, None)
}

fn checkpoint_observation_for(
    worktree: &Worktree,
    watch: Option<&str>,
) -> CoreResult<serde_json::Value> {
    let (input_digest, status) = ordinary::checkpoint_input_digest(
        &worktree.path,
        &worktree.base_sha,
        worktree
            .ordinary_declared_scope
            .as_deref()
            .unwrap_or_default(),
        watch,
    )?;
    if let Some(path) = watch {
        return Ok(
            json!({"version":3,"checkout_id":worktree.id,"base":worktree.base_sha,
            "input_digest":input_digest,"status_path":path,"status_file":status}),
        );
    }
    Ok(
        json!({"version":2,"checkout_id":worktree.id,"base":worktree.base_sha,"input_digest":input_digest}),
    )
}

fn checkpoint_matches(
    db: &Connection,
    task: &str,
    worktree: &Worktree,
    expected: &serde_json::Value,
) -> CoreResult<bool> {
    match expected.get("version") {
        None if expected.get("patch_digest").is_some() => {
            Ok(legacy_checkpoint_observation(db, task, worktree)? == *expected)
        }
        Some(version) if version == 2 => Ok(checkpoint_observation(worktree)? == *expected),
        Some(version) if version == 3 => {
            let Some(path) = expected["status_path"].as_str() else {
                return Ok(false);
            };
            Ok(checkpoint_observation_for(worktree, Some(path))? == *expected)
        }
        _ => Ok(false),
    }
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
        if !checkpoint_matches(db, task, &worktree, &serde_json::from_str(&checkpoint)?)? {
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
    watch: Option<(&str, &str)>,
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
    if let Some((root, path)) = watch {
        if worktree.path != Path::new(root) {
            return refuse("assignment_worktree_stale");
        }
        return checkpoint_observation_for(&worktree, Some(path));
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
    if predecessor == successor || !checkpoint_matches(db, task, &worktree, checkpoint)? {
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
    Ok(parked_bound_assignment(db, task, revision, node)?.is_some()
        || retry_bound_assignment(db, task, revision, node)?.is_some())
}

pub(crate) fn retained_dirty_batch(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<String>> {
    let predecessor = parked_bound_assignment(db, task, revision, node)?;
    let Some(previous) = predecessor
        .or(retry_bound_assignment(db, task, revision, node)?.map(|(assignment, _)| assignment))
    else {
        return Ok(None);
    };
    let batch: Option<String> = db.query_row(
        "SELECT json_extract(plan_json,'$.ordinary_batch_id') FROM assignment_worktrees
         WHERE task_id=? AND revision=? AND node_id=? AND assignment_ref=? AND state='bound'",
        (task, revision, node, previous),
        |row| row.get(0),
    )?;
    if batch.is_some() && batch != sprint::dirty_batch_id(db, task)? {
        return refuse("assignment_worktree_conflict");
    }
    Ok(batch)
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
    let Some(predecessor) = crate::lifecycle::waits::dependency::parked_predecessor(
        db, task, revision, node,
    )?
    .or(crate::lifecycle::waits::external_job_watch::parked_predecessor(db, task, revision, node)?) else {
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

fn retry_bound_assignment(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<(String, i64)>> {
    if !crate::store::open_commands::available(db, task)? {
        return Ok(None);
    }
    Ok(db.query_row(
        "SELECT w.assignment_ref,w.owner_epoch
         FROM assignment_worktrees w
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
           AND n.node_id=w.node_id AND n.status='pending' AND n.assignment_ref IS NULL
         JOIN runtime_events retry ON retry.id=(
           SELECT max(e.id) FROM runtime_events e WHERE e.task_id=w.task_id
             AND e.actor='runtime' AND e.type='ASSIGNMENT_RETRIED'
             AND json_extract(e.payload_json,'$.revision')=w.revision
             AND json_extract(e.payload_json,'$.node')=w.node_id)
         JOIN delegation_provisioning p ON p.task_id=w.task_id
           AND p.idempotency_key=w.assignment_ref AND p.owner_epoch=w.owner_epoch
         JOIN trusted_channels c ON c.task_id=w.task_id AND c.channel_id=p.channel_id
           AND c.assignment_id=w.assignment_ref AND c.attempt_id=p.attempt_id
           AND c.owner_epoch=w.owner_epoch AND c.role='worker' AND c.revoked_at IS NOT NULL
         JOIN capacity_reservations cap ON cap.task_id=w.task_id AND cap.attempt_id=p.attempt_id
           AND cap.assignment_ref=w.assignment_ref AND cap.kind='worker'
         WHERE w.task_id=?1 AND w.revision=?2 AND w.node_id=?3 AND w.state='bound'
           AND json_extract(retry.payload_json,'$.previous_assignment')=w.assignment_ref
           AND (json_extract(retry.payload_json,'$.failure_class') IN ('runtime_restart','owner_paused','worker_lost')
                OR json_extract(retry.payload_json,'$.obstacle_retry')=1
                -- A role handoff may narrow scope. Reuse an ordinary copy only
                -- when the handoff and successor retain its entire original scope.
                OR (json_extract(retry.payload_json,'$.failure_class')='other_role_work'
                    AND json_type(retry.payload_json,'$.handoff')='true'
                    AND json_type(retry.payload_json,'$.scope')='array'
                    AND json_extract(retry.payload_json,'$.scope')=n.scope_json
                    AND json_extract(w.plan_json,'$.ordinary_declared_scope')=n.scope_json))
           AND EXISTS(SELECT 1 FROM runtime_events bound JOIN runtime_events created
             ON created.task_id=w.task_id AND created.id<bound.id AND created.actor='runtime'
               AND created.type='ASSIGNMENT_CREATED'
               AND json_extract(created.payload_json,'$.assignment_ref')=w.assignment_ref
               AND json_extract(created.payload_json,'$.revision')=w.revision
               AND json_extract(created.payload_json,'$.node')=w.node_id
             WHERE bound.task_id=w.task_id AND bound.id<retry.id AND bound.actor='runtime'
               AND bound.type IN ('ASSIGNMENT_WORKTREE_BOUND','ASSIGNMENT_WORKTREE_REBOUND')
               AND json_extract(bound.payload_json,'$.assignment_ref')=w.assignment_ref
               AND json_extract(bound.payload_json,'$.revision')=w.revision
               AND json_extract(bound.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id'))
           AND p.status='terminated' AND cap.state='released' AND cap.release_observation='process_exited'
           AND NOT EXISTS(SELECT 1 FROM attempt_process_registry q
             WHERE q.task_id=w.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)
           AND NOT EXISTS(SELECT 1 FROM trusted_channels live
             WHERE live.task_id=w.task_id AND live.assignment_id=w.assignment_ref AND live.revoked_at IS NULL)
           AND NOT EXISTS(SELECT 1 FROM runtime_open_commands opened
             JOIN runtime_events started ON started.id=opened.start_id
             WHERE opened.task_id=w.task_id AND json_extract(started.payload_json,'$.channel_id')=p.channel_id)",
        (task, revision, node),
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?)
}

/// Every running execution worker's bound checkout: `(task, revision, node,
/// assignment, path)`. Observation input for stop-time checkpoints; it neither
/// verifies nor changes the checkout.
pub fn running_worker_checkouts(
    db: &Connection,
) -> CoreResult<Vec<(String, i64, String, String, std::path::PathBuf)>> {
    if !installed(db)? {
        return Ok(Vec::new());
    }
    let rows = db
        .prepare(
            "SELECT n.task_id,n.revision,n.node_id,n.assignment_ref,w.plan_json
             FROM runtime_nodes n JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
             JOIN assignment_worktrees w ON w.task_id=n.task_id AND w.revision=n.revision
               AND w.assignment_ref=n.assignment_ref AND w.state='bound'
             WHERE n.status='running' AND n.stage='execution' AND n.result_json IS NULL
               AND n.assignment_ref IS NOT NULL",
        )?
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get::<_, String>(4)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (task, revision, node, assignment, plan) in rows {
        if let Ok(worktree) = serde_json::from_str::<Worktree>(&plan) {
            out.push((task, revision, node, assignment, worktree.path));
        }
    }
    Ok(out)
}

pub(crate) enum RetryCheckout {
    Absent,
    Blocked,
    Ready(String, i64, serde_json::Value),
}

pub(crate) fn retry_checkout_checkpoint(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<RetryCheckout> {
    if parked_bound_assignment(db, task, revision, node)?.is_some() {
        return Ok(RetryCheckout::Absent);
    }
    let Some((assignment, epoch)) = retry_bound_assignment(db, task, revision, node)? else {
        return Ok(RetryCheckout::Absent);
    };
    let checkpoint =
        checkpoint_checkout(db, task, revision, node, &assignment, epoch).and_then(|checkout| {
            let checkout = checkout.ok_or(CoreError::Refused("assignment_worktree_stale"))?;
            let observed = checkpoint_observation(&checkout)?;
            Ok((checkout.path.clone(), observed))
        });
    let reason = match checkpoint {
        Ok((path, checkpoint)) => {
            // The worker's own changes stay in this copy for the replacement; record what
            // they are so its brief names them (once per assignment, observation only).
            crate::worker_checkpoint::record_changes_tx(
                db,
                task,
                revision,
                node,
                &assignment,
                &path,
                "worker_replaced",
            )?;
            return Ok(RetryCheckout::Ready(assignment, epoch, checkpoint));
        }
        Err(CoreError::Refused(reason)) => reason,
        Err(CoreError::Io(_)) => "worktree_unavailable",
        Err(error) => return Err(error),
    };
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
          AND type='ASSIGNMENT_WORKTREE_CHECKPOINT_BLOCKED'
          AND json_extract(payload_json,'$.assignment_ref')=?
          AND json_extract(payload_json,'$.reason')=?)",
        (task, &assignment, reason),
        |row| row.get(0),
    )?;
    if !recorded {
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_CHECKPOINT_BLOCKED",
            json!({
                "revision":revision,"node":node,"assignment_ref":assignment,"reason":reason,
            }),
        )?;
    }
    Ok(RetryCheckout::Blocked)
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
            wait["revision"] == revision
                && wait["node_id"] == node
                && ((wait["kind"] == "dependency"
                    && wait["status"] == "parked"
                    && wait["decision"] == "linked")
                    || (wait["kind"] == "external_job"
                        && wait["watch"] == true
                        && wait["status"] == "woken"))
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
            if !checkpoint_matches(db, task, &worktree, &wait["checkout_checkpoint"])? {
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
    let root = destination(
        store,
        db,
        task,
        &owner,
        sprint.is_some() || sprint::dirty_batch_id(db, task)?.is_some(),
    )?;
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
    let predecessor = parked_bound_assignment(db, task, revision, node)?
        .or(retry_bound_assignment(db, task, revision, node)?.map(|(assignment, _)| assignment));
    let mut query = db.prepare(&format!(
        "SELECT w.revision,w.assignment_ref FROM assignment_worktrees w
         WHERE w.task_id=?1 AND w.state!='integrated' AND
           {} AND
           (w.revision!=?2 OR (w.node_id=?3 AND (w.assignment_ref IS NOT ?4 OR w.state!='bound')) OR w.node_id IN
              (SELECT dep.value FROM runtime_nodes next, json_each(next.dependencies_json) dep
               WHERE next.task_id=?1 AND next.revision=?2 AND next.node_id=?3))",
        recovery::NOT_RETIRED,
    ))?;
    let mut rows = query.query((task, revision, node, predecessor))?;
    let conflict = if node.starts_with("_shared_conflict_") {
        active_conflict(db, task)?
    } else {
        None
    };
    let resolver_source = match conflict.as_ref() {
        Some(c)
            if crate::lifecycle::shared_conflict::designated_node(
                db,
                task,
                c["conflict_id"]
                    .as_str()
                    .ok_or(CoreError::Refused("invalid_shared_conflict"))?,
            )?
            .as_deref()
                == Some(node) =>
        {
            c["assignment_ref"].as_str()
        }
        _ => None,
    };
    while let Some(row) = rows.next()? {
        let prior: i64 = row.get(0)?;
        let assignment: String = row.get(1)?;
        if resolver_source == Some(assignment.as_str()) {
            continue;
        }
        if prior == revision {
            return Ok(true);
        }
        let disposition_wait = disposition::pending_on(db, task, Some(&assignment))?
            || disposition::required_on(db, task, Some(&assignment))?
            || busy_transfer::kept_on(db, task, Some(&assignment))?;
        if (disposition_wait || recovery::waiting_compatible(db, task, &assignment)?)
            && disposition::scopes_disjoint(
                db,
                task,
                revision,
                node,
                &assignment,
                disposition_wait,
            )?
        {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

fn completed_scope(
    db: &Connection,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    expected_state: &str,
    preserved_conflict: bool,
) -> CoreResult<(i64, Worktree, Witness, Vec<String>)> {
    completed_scope_for(
        db,
        task,
        owner,
        assignment,
        expected_state,
        preserved_conflict,
        false,
    )
}

fn completed_scope_for(
    db: &Connection,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    expected_state: &str,
    preserved_conflict: bool,
    observing_intent: bool,
) -> CoreResult<(i64, Worktree, Witness, Vec<String>)> {
    let recover = recovery::compatible_completed(db, task, assignment)?;
    let required = disposition::required_on(db, task, Some(assignment))?;
    let planning_settlement =
        required && consultation::planning_settlement(db, task)?.as_deref() == Some(assignment);
    // A transfer the runtime kept behind a busy destination lands in a later plan too.
    let kept = busy_transfer::kept_on(db, task, Some(assignment))?;
    let (revision, scope, plan, witness): (i64, String, String, String) = db.query_row(
        &format!("SELECT n.revision,n.scope_json,w.plan_json,w.witness_json
         FROM assignment_worktrees w
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
           AND n.node_id=w.node_id AND {match_node}
         JOIN runtime_tasks t
           ON t.task_id=w.task_id AND (t.revision=n.revision OR ((?7 OR ?8 OR ?9 OR ?11) AND n.revision<t.revision))
         JOIN task_owners o ON o.task_id=w.task_id
         WHERE n.task_id=?1 AND w.assignment_ref=?2 AND o.owner_ref=?3 AND o.epoch=?4
           AND (w.owner_epoch=o.epoch OR ((?6 OR ?7 OR ?8 OR ?9 OR ?11) AND w.owner_epoch<o.epoch)
             OR (w.owner_epoch<o.epoch AND w.revision=t.revision AND EXISTS(
               SELECT 1 FROM runtime_events deferred WHERE deferred.task_id=w.task_id
               AND deferred.actor='runtime' AND deferred.type='ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED'
               AND json_extract(deferred.payload_json,'$.reason')='verified_before_image'
               AND json_extract(deferred.payload_json,'$.revision')=w.revision
               AND json_extract(deferred.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id')
               AND json_extract(deferred.payload_json,'$.assignment_ref')=w.assignment_ref
               AND json_extract(deferred.payload_json,'$.retry_owner_epoch')=o.epoch
               AND json_extract(deferred.payload_json,'$.retry_plan_event')=(
                 SELECT coalesce(max(p.id),0) FROM runtime_events p WHERE p.task_id=w.task_id
                 AND p.actor='runtime' AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                 AND json_extract(p.payload_json,'$.revision')=t.revision))))
           AND w.state=?5 AND (t.state='EXECUTING'
             OR ((?8 OR ?9) AND t.state IN ('PLANNING','RECONCILING'))
             OR (?10 AND t.state='WAITING_USER'))
           AND n.stage='execution' AND ((n.status='completed' AND n.result_json IS NOT NULL)
             OR (?8 AND (n.status='failed' OR (n.status='cancelled' AND n.result_json IS NULL))))
           AND (NOT ?8 OR json_type(w.plan_json,'$.ordinary_baseline')='object')
           AND {not_retired}
           AND NOT EXISTS(SELECT 1 FROM pending_deletions WHERE task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=t.task_id)
           AND EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations c
               ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
              WHERE p.task_id=n.task_id AND p.idempotency_key=w.assignment_ref
                AND p.owner_epoch=w.owner_epoch AND c.assignment_ref=w.assignment_ref
                AND p.status='terminated' AND c.state='released' AND c.release_observation='process_exited')
           AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
              LEFT JOIN capacity_reservations c ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
              WHERE p.task_id=n.task_id AND p.idempotency_key=w.assignment_ref
                AND (p.status!='terminated' OR c.state IS NOT 'released'
                  OR c.assignment_ref IS NOT w.assignment_ref
                  OR EXISTS(SELECT 1 FROM attempt_process_registry q
                      WHERE q.task_id=p.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)
                  OR EXISTS(SELECT 1 FROM trusted_channels ch
                      WHERE ch.task_id=p.task_id AND ch.attempt_id=p.attempt_id AND ch.revoked_at IS NULL)
                  OR EXISTS(SELECT 1 FROM runtime_events started
                      WHERE started.task_id=p.task_id AND started.actor='runtime' AND started.type='NATIVE_COMMAND_STARTED'
                        AND json_extract(started.payload_json,'$.channel_id')=p.channel_id
                        AND NOT EXISTS(SELECT 1 FROM runtime_events done WHERE done.task_id=started.task_id
                          AND done.actor='runtime' AND done.id>started.id
                          AND done.type IN ('NATIVE_COMMAND_FINISHED','NATIVE_COMMAND_RECOVERED')
                          AND coalesce(json_extract(done.payload_json,'$.receipt.tool_call_ref'),
                            json_extract(done.payload_json,'$.ref'))=json_extract(started.payload_json,'$.ref')))))",
         match_node = recovery::MATCH_NODE, not_retired = recovery::NOT_RETIRED),
        (task, assignment, &owner.owner, owner.epoch, expected_state, preserved_conflict, recover, required, observing_intent, planning_settlement, kept),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional()?.ok_or(CoreError::Refused("assignment_worktree_not_settled"))?;
    let source = serde_json::from_str(&plan)?;
    if required {
        disposition::required_source(db, task, assignment, &source)?;
    }
    Ok((
        revision,
        source,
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
         JOIN runtime_tasks t ON t.task_id=w.task_id
           AND (t.revision=w.revision OR (w.revision<t.revision
             AND json_extract(e.payload_json,'$.resolver_revision')=t.revision
             AND json_extract(e.payload_json,'$.resolver_plan_event')=(
               SELECT coalesce(max(p.id),0) FROM runtime_events p WHERE p.task_id=t.task_id
                 AND p.actor='runtime' AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                 AND json_extract(p.payload_json,'$.revision')=t.revision)))
         JOIN task_owners o ON o.task_id=w.task_id AND o.epoch>=w.owner_epoch
         WHERE e.task_id=? AND e.actor='runtime' AND e.type='ASSIGNMENT_WORKTREE_CONFLICT'
           AND NOT EXISTS(SELECT 1 FROM runtime_events retired WHERE retired.task_id=w.task_id
             AND retired.actor='runtime' AND retired.type='ASSIGNMENT_WORKTREE_RETIRED'
             AND json_extract(retired.payload_json,'$.assignment_ref')=w.assignment_ref)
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
    let (plan, witness): (String, String) = db.query_row(
        "SELECT plan_json,witness_json FROM assignment_worktrees
         WHERE task_id=? AND assignment_ref=? AND state='bound'",
        (task, assignment),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let source: Worktree = serde_json::from_str(&plan)?;
    let witness: Witness = serde_json::from_str(&witness)?;
    require_dirty_batch(db, task, &source)?;
    let target = destination(
        store,
        db,
        task,
        &owner,
        sprint.is_some() || source.ordinary_batch_id.is_some(),
    )?;
    let target = target.as_path();
    if conflict["source_checkout_id"] != source.id
        || conflict["base"] != source.base_sha
        || conflict["target_root_sha256"] != crate::digest(target.as_os_str().as_encoded_bytes())
    {
        return refuse("assignment_worktree_conflict_changed");
    }
    if source.ordinary_batch_id.is_none() {
        if let Some(sprint) = &sprint {
            sprint.require_target(target, &source.base_sha)?;
        }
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
    let text = if let Some(baseline) = source.ordinary_baseline.as_ref() {
        checkout::ordinary::require_target(
            target,
            conflict["target_head"].as_str().unwrap_or(&source.base_sha),
            source.ordinary_target_ref.as_deref(),
        )?;
        if side == "base" {
            ordinary_baseline_text(db, task, &source, baseline, path, hash)?
        } else {
            checkout::integration::conflict_version(root, path, None, hash)?
        }
    } else {
        checkout::integration::conflict_version(root, path, base, hash)?
    };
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
        &mut None,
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
    integrate_inner(store, task, owner, assignment, None, &mut None)
}

fn integrate_inner(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    resolution: Option<(&serde_json::Value, &serde_json::Value)>,
    held_out: &mut Option<HeldPaths>,
) -> CoreResult<()> {
    use checkout::integration::{clean_target_index, Transfer};
    let logical = store.key().checkout_root();
    let ((revision, source, witness, scope), sprint, target) = store.read(|db| {
        // A replacement owner can reconcile a witnessed text conflict.
        let completed =
            completed_scope(db, task, owner, assignment, "bound", resolution.is_some())?;
        require_dirty_batch(db, task, &completed.1)?;
        let dirty = completed.1.ordinary_batch_id.is_some();
        let sprint = if dirty {
            None
        } else {
            sprint::cohort(db, task)?
        };
        let target = destination(store, db, task, owner, sprint.is_some() || dirty)?;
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
    if let Some(baseline) = &source.ordinary_baseline {
        return integrate_ordinary(
            store, task, owner, assignment, revision, &source, &witness, target, &scope, baseline,
            resolution, held_out,
        );
    }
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
                    let evidence = json!({
                        "revision":revision,"assignment_ref":assignment,
                        "source_checkout_id":source.id,"source_owner_epoch":owner.epoch,
                        "target_root_sha256":crate::digest(target.as_os_str().as_encoded_bytes()),
                        "base":source.base_sha,"source_digest":patch.digest(),"actual_target_digest":before.digest(),
                        "expected_target_digest":expected,"paths":conflicts_paths,
                        "sprint_cohort":sprint.as_ref().map(|cohort| &cohort.id),
                        "source_paths":paths,"files":conflicts,
                    });
                    record_conflict(db, task, evidence)?;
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
            "effect_paths":paths,"target_root_sha256":crate::digest(root.as_bytes()),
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
            if destination(store, db, task, owner, true)? != target {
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

fn ordinary_baseline_text(
    db: &Connection,
    task: &str,
    source: &Worktree,
    baseline: &OrdinaryBaseline,
    path: &str,
    hash: &str,
) -> CoreResult<String> {
    if let OrdinaryBaseline::Journal { manifest_version } = baseline {
        if *manifest_version != BASELINE_JOURNAL_VERSION {
            return refuse("assignment_worktree_unobserved");
        }
        let text: Option<Option<String>> = db
            .query_row(
                "SELECT retained_text FROM assignment_worktree_baseline_files
             WHERE task_id=? AND checkout_id=? AND path=? AND verified=1",
                (task, &source.id, path),
                |row| row.get(0),
            )
            .optional()?;
        if let Some(text) = text {
            return text
                .filter(|text| !text.contains('\0') && crate::digest(text.as_bytes()) == hash)
                .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"));
        }
        return checkout::integration::conflict_version(
            &source.path,
            path,
            Some(&source.base_sha),
            hash,
        );
    }
    let OrdinaryBaseline::Legacy(map) = baseline else {
        unreachable!()
    };
    if !map.contains_key(path) {
        return checkout::integration::conflict_version(
            &source.path,
            path,
            Some(&source.base_sha),
            hash,
        );
    }
    let (raw, digest): (String, String) = db
        .query_row(
            "SELECT result_json,digest FROM runtime_requests WHERE task_id=?1
         AND actor=?3 AND operation=?3 AND request_key=?2",
            (task, &source.id, ORDINARY_BASELINE_BYTES),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    if crate::digest(raw.as_bytes()) != digest {
        return refuse("assignment_worktree_conflict_changed");
    }
    let mut files: BTreeMap<String, String> = serde_json::from_str(&raw)?;
    let text = files
        .remove(path)
        .filter(|text| !text.contains('\0') && crate::digest(text.as_bytes()) == hash)
        .ok_or(CoreError::Refused("assignment_worktree_conflict_changed"))?;
    Ok(text)
}

fn ordinary_original(
    db: &Connection,
    task: &str,
    target: &Path,
    source: &Worktree,
    baseline: &OrdinaryBaseline,
    path: &str,
) -> CoreResult<Option<FileFingerprint>> {
    match baseline {
        OrdinaryBaseline::Legacy(map) => ordinary::original(target, &source.base_sha, map, path),
        OrdinaryBaseline::Journal {
            manifest_version: BASELINE_JOURNAL_VERSION,
        } => {
            if let Some(file) = baseline_lookup(db, task, &source.id, path)? {
                return Ok(file);
            }
            ordinary::original(target, &source.base_sha, &ordinary::Baseline::new(), path)
        }
        OrdinaryBaseline::Journal { .. } => refuse("assignment_worktree_unobserved"),
    }
}
fn ordinary_intervening_writer(
    db: &Connection,
    task: &str,
    checkout: &str,
    root: &str,
    path: &str,
    hash: &str,
    earlier: Option<&str>,
) -> CoreResult<bool> {
    let witnessed: Option<String> = db.query_row(
        "WITH bound AS (
           SELECT min(id) AS id FROM runtime_events
           WHERE task_id=?1 AND type IN ('ASSIGNMENT_WORKTREE_PROVISIONING','ASSIGNMENT_WORKTREE_BOUND')
             AND actor='runtime' AND json_extract(payload_json,'$.checkout_id')=?2
         )
         SELECT sha FROM (
           SELECT e.id, (SELECT value FROM json_each(e.payload_json,'$.path_hashes') WHERE key=?4) AS sha
           FROM runtime_events e, bound
           WHERE e.id>bound.id AND e.actor='runtime'
             AND e.type IN ('ASSIGNMENT_WORKTREE_INTEGRATED','ASSIGNMENT_WORKTREE_PARTIALLY_INTEGRATED')
             AND json_extract(e.payload_json,'$.ordinary_target')=?5
             AND (?6 IS NULL OR e.task_id=?1 OR e.task_id IN (SELECT value FROM json_each(?6)))
             AND EXISTS (SELECT 1 FROM json_each(e.payload_json,'$.paths') WHERE value=?4)
           UNION ALL
           SELECT e.id,json_extract(e.payload_json,'$.sha256')
           FROM runtime_events e JOIN tasks t ON t.id=e.task_id
           JOIN trusted_channels c ON c.task_id=e.task_id
             AND c.channel_id=json_extract(e.payload_json,'$.channel_id'), bound
           WHERE e.id>bound.id AND e.actor='runtime' AND e.type='NATIVE_PROJECT_WRITTEN'
             AND c.role='worker'
             AND (?6 IS NULL OR e.task_id=?1 OR e.task_id IN (SELECT value FROM json_each(?6)))
             AND json_extract(e.payload_json,'$.path')=?4
             AND ((t.project_root=?3 AND json_type(e.payload_json,'$.checkout') IS NULL
                   AND NOT EXISTS (SELECT 1 FROM task_workspaces tw WHERE tw.task_id=e.task_id))
                  OR (?6 IS NOT NULL AND json_extract(e.payload_json,'$.checkout.root')=?3
                      AND EXISTS (SELECT 1 FROM task_workspaces tw WHERE tw.task_id=e.task_id AND tw.workspace_root=?3)))
             AND NOT EXISTS (SELECT 1 FROM assignment_worktrees w
                WHERE w.task_id=e.task_id AND w.assignment_ref=c.assignment_id)
         ) ORDER BY id DESC LIMIT 1",
        (task, checkout, root, path, crate::digest(root.as_bytes()), earlier),
        |row| row.get(0),
    ).optional()?.flatten();
    Ok(witnessed.as_deref() == Some(hash))
}

fn record_conflict(db: &Connection, task: &str, mut evidence: serde_json::Value) -> CoreResult<()> {
    let fingerprint = crate::digest(&serde_json::to_vec(&json!([task, &evidence]))?);
    let id = format!(
        "conflict:{}-{}-{}-{}-{}",
        &fingerprint[..8],
        &fingerprint[8..12],
        &fingerprint[12..16],
        &fingerprint[16..20],
        &fingerprint[20..32]
    );
    evidence["conflict_digest"] = json!(fingerprint);
    evidence["conflict_id"] = json!(id);
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
         AND type='ASSIGNMENT_WORKTREE_CONFLICT'
         AND json_extract(payload_json,'$.conflict_digest')=?)",
        (task, &fingerprint),
        |row| row.get(0),
    )?;
    if !recorded {
        event_tx(db, task, "ASSIGNMENT_WORKTREE_CONFLICT", evidence)?;
    }
    Ok(())
}

fn record_ignored_custody(
    db: &Connection,
    task: &str,
    assignment: &str,
    revision: i64,
    checkout: &str,
    custody: &retained_ignored::Custody,
) -> CoreResult<()> {
    let evidence = json!({
        "revision":revision,"assignment_ref":assignment,"checkout_id":checkout,
        "retained_path":custody.path,"directories":custody.directories,"entries":custody.entries,
        "directories_truncated":custody.directories_truncated,
        "inventory_sha256":custody.inventory_sha256,"keep_both":custody.keep_both,
    });
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type='ASSIGNMENT_WORKTREE_IGNORED_RETAINED' AND payload_json=json(?))",
        (task, evidence.to_string()),
        |row| row.get(0),
    )?;
    if !recorded {
        event_tx(db, task, "ASSIGNMENT_WORKTREE_IGNORED_RETAINED", evidence)?;
    }
    Ok(())
}

fn record_ignored_blocker(
    db: &Connection,
    task: &str,
    assignment: &str,
    path: &retained_ignored::Unclassified,
) -> CoreResult<()> {
    let evidence = json!({
        "assignment_ref":assignment,"path":path.path,"reason":path.reason,
        "custody_policy":retained_ignored::POLICY_VERSION,"keep_both":path.keep_both,
    });
    let recorded: bool = db.query_row(
        "SELECT coalesce((SELECT payload_json=json(?3) FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_BLOCKED'
           AND json_extract(payload_json,'$.assignment_ref')=?2 ORDER BY id DESC LIMIT 1),0)",
        (task, assignment, evidence.to_string()),
        |row| row.get(0),
    )?;
    if !recorded {
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_BLOCKED",
            evidence,
        )?;
    }
    Ok(())
}

/// Changed files of a completed copy that wait for another holder, each with that
/// holder (a task, or `owner` for an owner file lease).
pub(super) type HeldPaths = BTreeMap<String, String>;

/// The recorded form of a wait on held files: one entry per holder with its files.
fn waiting_on(held: &HeldPaths) -> serde_json::Value {
    let mut by_holder = BTreeMap::<&str, Vec<&str>>::new();
    for (path, holder) in held {
        by_holder.entry(holder).or_default().push(path);
    }
    json!(by_holder
        .into_iter()
        .map(|(holder, paths)| json!({"holder_task":holder,"paths":paths}))
        .collect::<Vec<_>>())
}

/// Record the files of a copy that reached the destination while its other files
/// still wait for their holders. Other transfers read the recorded hashes as
/// runtime-witnessed writes, as they do for a complete transfer.
#[allow(clippy::too_many_arguments)]
fn record_partial(
    db: &Connection,
    task: &str,
    assignment: &str,
    revision: i64,
    checkout: &str,
    after: &ordinary::Baseline,
    present: &std::collections::BTreeSet<String>,
    context: &serde_json::Value,
) -> CoreResult<i64> {
    let paths = after.keys().collect::<Vec<_>>();
    let hashes = after
        .iter()
        .filter_map(|(path, value)| value.as_ref().map(|value| (path, &value.1)))
        .collect::<BTreeMap<_, _>>();
    let removed = after
        .iter()
        .filter(|(_, fingerprint)| fingerprint.is_none())
        .map(|(path, _)| path)
        .collect::<Vec<_>>();
    let mut evidence = json!({
        "revision":revision,"assignment_ref":assignment,"checkout_id":checkout,
        "paths":paths,"path_hashes":hashes,"target_fingerprints":after,
        "removed_paths":removed,"already_present":present,
    });
    if let (Some(evidence), Some(context)) = (evidence.as_object_mut(), context.as_object()) {
        for (key, value) in context {
            evidence.insert(key.clone(), value.clone());
        }
    }
    event_tx(db, task, PARTIALLY_INTEGRATED, evidence)
}

/// A copy's free files transferred while its held files wait.
pub(crate) const PARTIALLY_INTEGRATED: &str = "ASSIGNMENT_WORKTREE_PARTIALLY_INTEGRATED";

#[allow(clippy::too_many_arguments)]
fn integrate_ordinary(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    revision: i64,
    source: &Worktree,
    witness: &Witness,
    target: &Path,
    scope: &[String],
    baseline: &OrdinaryBaseline,
    resolution: Option<(&serde_json::Value, &serde_json::Value)>,
    held_out: &mut Option<HeldPaths>,
) -> CoreResult<()> {
    let root = target
        .to_str()
        .ok_or(CoreError::Refused("invalid_project"))?;
    let root_digest = crate::digest(root.as_bytes());
    if source
        .ordinary_target_root
        .as_ref()
        .is_some_and(|expected| expected != &root_digest)
        || (source.ordinary_batch_id.is_some() && source.ordinary_target_root.is_none())
    {
        return refuse("worktree_binding_invalid");
    }
    let started = std::time::Instant::now();
    let mut unclassified = None;
    let observation = store.read(|db| {
        let required = disposition::required_on(db, task, Some(assignment))?;
        if required && checkout::rework_base(&source.path, None, true)? != source.base_sha {
            return refuse("assignment_worktree_disposition_stale");
        }
        let delta = baseline_delta(db, task, source, scope, baseline)?;
        let custody = if required {
            retained_ignored::observe(
                db,
                task,
                assignment,
                source,
                target,
                scope,
                baseline,
                &delta,
                &mut unclassified,
            )?
        } else {
            // Ignored files the task declared as its outputs (built packages and similar)
            // are carried by the runtime itself even without the owner's custody choice.
            // An observation the runtime cannot complete leaves them as before.
            retained_ignored::observe_declared(
                db, task, assignment, source, target, scope, baseline, &delta,
            )
            .ok()
            .flatten()
            .filter(|custody| !custody.copies.is_empty() || !custody.keep_both.is_empty())
        };
        Ok((delta, custody))
    });
    if let Some(path) = unclassified.as_ref() {
        store.write(|db| {
            ownership::check_tx(db, task, owner)?;
            record_ignored_blocker(db, task, assignment, path)
        })?;
    }
    let (delta, custody) = observation?;
    let paths = delta.keys().cloned().collect::<Vec<_>>();
    let source_digest = crate::digest(&serde_json::to_vec(&delta)?);
    let prepared = store.write(|db| {
        let (current, _, _, _) = completed_scope(db, task, owner, assignment, "bound", resolution.is_some())?;
        if current != revision || integration_holder(db, root)?.is_some() {
            return refuse("assignment_worktree_target_busy");
        }
        // Each changed file is admitted on its own. A file another holder may still
        // write (an earlier sprint member, a writer's held scope, a review or
        // verification reservation, another integration, an owner file lease) waits
        // for that holder; the others transfer now.
        let (earlier, mut held) = match source.ordinary_batch_id.as_deref() {
            Some(batch) => {
                let (released, held) = sprint::ordinary_integration_holders(db, task, batch, &paths)?;
                (Some(released), held)
            }
            None => (None, BTreeMap::new()),
        };
        for (path, holder) in policy::ordinary_integration_holders(db, task, root, &paths)? {
            held.entry(path).or_insert(holder);
        }
        // A held file whose destination already holds the copy's version needs no write.
        let mut waiting = BTreeMap::new();
        for (path, holder) in &held {
            if ordinary::version(target, path)? != delta[path] {
                waiting.insert(path.clone(), holder.clone());
            }
        }
        let partial = !waiting.is_empty();
        if partial {
            *held_out = Some(waiting.clone());
            if resolution.is_some() {
                return refuse("assignment_worktree_target_busy");
            }
        }
        let work = paths.iter().filter(|path| !held.contains_key(*path)).cloned().collect::<Vec<_>>();
        require_not_denied(db, task, &paths)?;
        let head = ordinary::integration_head(target, &source.base_sha,
            source.ordinary_target_ref.as_deref())?;
        let earlier = earlier.map(|peers| serde_json::to_string(&peers)).transpose()?;
        let mut before = ordinary::Baseline::new();
        let mut original = ordinary::Baseline::new();
        let resolver_plan = disposition::resolver_plan(db, task, assignment)?;
        // Paths whose destination already holds exactly the copy's version (an
        // earlier copy of the same output, or the same edit made elsewhere) need
        // no transfer and are no conflict. They stay in the recorded before/after
        // evidence, unchanged, so recovery and readback still cover them.
        let mut present = std::collections::BTreeSet::new();
        for path in &paths {
            let current = ordinary::version(target, path)?;
            if current == delta[path] {
                let expected = ordinary_original(db, task, target, source, baseline, path)?;
                present.insert(path.clone());
                before.insert(path.clone(), current);
                original.insert(path.clone(), expected);
                continue;
            }
            if waiting.contains_key(path) {
                continue;
            }
            let expected = ordinary_original(db, task, target, source, baseline, path)?;
            if partial && current != expected {
                // A file that needs a three-way merge or raises a conflict transfers
                // with the rest of the copy once nothing it waits for is held.
                continue;
            }
            if current != expected {
                // A runtime-recorded write or a commit on the destination branch
                // explains the change; the three-way merge below combines it.
                let intervening = if let Some(version @ (_, hash)) = current.as_ref() {
                    ordinary_intervening_writer(db, task, &source.id, root, path, hash, earlier.as_deref())?
                        || ordinary::committed_since(target, &source.base_sha, &head, path, version)?
                } else {
                    false
                };
                let recoverable_text = resolver_plan.is_some() && !intervening
                    && !crate::access::credential_file(path)
                    && match (&expected, &current, &delta[path]) {
                        (Some((bm, base)), Some((tm, ours)), Some((sm, theirs))) if bm == tm && tm == sm => {
                            ordinary_baseline_text(db, task, source, baseline, path, base)
                                .is_ok_and(|s| s.len() <= crate::lifecycle::shared_conflict::FILE_BYTES)
                                && [(target, ours), (source.path.as_path(), theirs)].into_iter().all(|(root, hash)| {
                                    checkout::integration::conflict_version(root, path, None, hash)
                                        .is_ok_and(|s| s.len() <= crate::lifecycle::shared_conflict::FILE_BYTES)
                                })
                        }
                        _ => false,
                    };
                if delta[path].is_none() || (!intervening && !recoverable_text) {
                    let event = if delta[path].is_none() {
                        "ASSIGNMENT_WORKTREE_REMOVAL_CONFLICT"
                    } else if disposition::required_on(db, task, Some(assignment))? {
                        "ASSIGNMENT_WORKTREE_TRANSFER_CONFLICT"
                    } else {
                        return refuse("assignment_worktree_conflict");
                    };
                    let evidence = json!({
                        "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,
                        "target_root_sha256":root_digest,"target_head":head,"source_digest":source_digest,
                        "path":path,"original":expected,"actual_target":current,"proposed":delta[path],
                    });
                    let previous: Option<String> = db.query_row(
                        "SELECT payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
                         AND type=? AND json_extract(payload_json,'$.assignment_ref')=?
                         ORDER BY id DESC LIMIT 1", (task, event, assignment), |row| row.get(0),
                    ).optional()?;
                    if previous.as_deref().map(serde_json::from_str::<serde_json::Value>).transpose()?.as_ref() != Some(&evidence) {
                        event_tx(db, task, event, evidence)?;
                    }
                    return Ok(None);
                }
            }
            before.insert(path.clone(), current);
            original.insert(path.clone(), expected);
        }
        let effect_paths = before.keys().cloned().collect::<Vec<_>>();
        let work = work.into_iter().filter(|path| before.contains_key(path)).collect::<Vec<_>>();
        if partial && effect_paths.iter().all(|path| present.contains(path)) {
            // Nothing free is left to transfer before the held files are released.
            return refuse("assignment_worktree_target_busy");
        }
        let custody = custody.as_ref().filter(|_| !partial);
        let index = ordinary::index_digest(target, &effect_paths)?;
        let target_digest = crate::digest(&serde_json::to_vec(&json!([&before, &index]))?);
        if let Some((conflict, resolved)) = resolution {
            if active_conflict(db, task)?.as_ref() != Some(conflict)
                || crate::lifecycle::shared_conflict::settled_resolution(db, task, conflict)?.as_ref()
                    != Some(resolved)
                || conflict["source_digest"] != source_digest
                || conflict["actual_target_digest"] != target_digest
                || conflict["source_checkout_id"] != source.id
                || conflict["target_root_sha256"] != root_digest
                || conflict["base"] != source.base_sha
                || conflict.get("target_head").is_some_and(|recorded| recorded != &head)
            {
                return refuse("assignment_worktree_conflict_changed");
            }
        }
        let transferred = delta.iter()
            .filter(|(path, _)| !present.contains(*path) && before.contains_key(*path))
            .map(|(path, version)| (path.clone(), version.clone())).collect::<ordinary::Baseline>();
        let merge = ordinary::effect(target, &source.path, &before, &transferred, &original,
            |path, base| ordinary_baseline_text(db, task, source, baseline, path, &base.1),
            resolution.and_then(|(_, resolved)| resolved.as_object()))?;
        let (effect, after, merged) = match merge {
            Ok((effect, mut after, merged)) => {
                for path in &present {
                    after.insert(path.clone(), before[path].clone());
                }
                (effect, after, merged)
            }
            Err(files) => {
                if resolution.is_some() {
                    return refuse("assignment_worktree_conflict_changed");
                }
                let conflict_paths = files.iter().map(|file| &file.path).collect::<Vec<_>>();
                let source_owner_epoch: i64 = db.query_row(
                    "SELECT owner_epoch FROM assignment_worktrees
                     WHERE task_id=? AND revision=? AND assignment_ref=?",
                    (task, revision, assignment), |row| row.get(0),
                )?;
                let mut packet = json!({
                    "revision":revision,"assignment_ref":assignment,
                    "source_checkout_id":source.id,"source_owner_epoch":source_owner_epoch,
                    "target_root_sha256":root_digest,"base":source.base_sha,"target_head":head,
                    "sprint_dirty_batch":source.ordinary_batch_id,
                    "source_digest":source_digest,"actual_target_digest":target_digest,
                    "paths":conflict_paths,"source_paths":paths,"files":files,
                });
                if let Some((revision, plan_event)) = resolver_plan {
                    packet["resolver_revision"] = json!(revision);
                    packet["resolver_plan_event"] = json!(plan_event);
                }
                record_conflict(db, task, packet)?;
                return Ok(None);
            }
        };
        effect.check(target)?;
        if let Some(custody) = custody {
            if !custody.recheck(&source.path, target)? {
                return refuse("assignment_worktree_target_busy");
            }
        }
        if let Some(custody) = custody {
            record_ignored_custody(db, task, assignment, revision, &source.id, custody)?;
        }

        db.execute("UPDATE assignment_worktrees SET state='integrating'
            WHERE task_id=? AND revision=? AND assignment_ref=?", (task, revision, assignment))?;
        let source_owner: i64 = db.query_row("SELECT owner_epoch FROM assignment_worktrees
            WHERE task_id=? AND revision=? AND assignment_ref=?",
            (task, revision, assignment), |row| row.get(0))?;
        event_tx(db, task, "ASSIGNMENT_WORKTREE_INTEGRATING", json!({
            "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,"base":source.base_sha,
            "patch_digest":source_digest,"effect_digest":effect.digest(),"target_before":target_digest,"target_index":index,
            "target_head":head,"sprint_dirty_batch":source.ordinary_batch_id,
            "effect_paths":effect_paths,"target_root_sha256":root_digest,
            "recovery":{"source_owner_epoch":source_owner,"preparing_owner_epoch":owner.epoch,
                "target_ref":source.ordinary_target_ref,"before":before,"after":after,"three_way":merged},
            "ignored_keep_both":custody.map(|custody| &custody.keep_both),
            "ignored_copies":custody.map(|custody| &custody.copies),
            "ignored_copies_root":custody.map(|_| crate::digest(target.as_os_str().as_encoded_bytes())),
            "removed_paths":delta.iter().filter(|(path, fingerprint)| fingerprint.is_none() && before.contains_key(*path))
                .map(|(path, _)| path).collect::<Vec<_>>(),
            "already_present":present,
            "conflict_id":resolution.map(|(conflict, _)| &conflict["conflict_id"]),
            "partial":partial.then(|| waiting_on(&waiting)),
        }))?;
        Ok(Some((before, index, effect, after, merged, head, present, effect_paths, work, partial)))
    })?;
    let Some((before, index, effect, after, merged, head, present, effect_paths, work, partial)) =
        prepared
    else {
        return refuse("assignment_worktree_conflict");
    };
    let custody = custody.as_ref().filter(|_| !partial);
    let applied = store.write(|db| {
        completed_scope(db, task, owner, assignment, "integrating", resolution.is_some())?;
        let admission = policy::require_ordinary_assignment_integration(db, task, root, &work).and_then(|()| {
            if let Some(batch) = source.ordinary_batch_id.as_deref() {
                sprint::require_ordinary_integration(db, task, batch, &work)?;
            }
            Ok(())
        });
        if let Err(error) = admission {
            if error.code() != "assignment_worktree_target_busy" {
                return Err(error);
            }
            // No filesystem effect has run. Release the intent so the holder
            // can settle and the next pass can prepare against fresh evidence.
            db.execute("UPDATE assignment_worktrees SET state='bound'
                WHERE task_id=? AND revision=? AND assignment_ref=? AND state='integrating'",
                (task, revision, assignment))?;
            event_tx(db, task, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED", json!({
                "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,"reason":error.code(),
            }))?;
            return Ok(false);
        }
        require_not_denied(db, task, &paths)?;
        if let Some((conflict, resolved)) = resolution {
            if crate::lifecycle::shared_conflict::settled_resolution(db, task, conflict)?.as_ref()
                != Some(resolved)
            {
                return refuse("assignment_worktree_conflict_changed");
            }
        }
        require_dirty_batch(db, task, source)?;
        if source.ordinary_batch_id.is_some() && destination(store, db, task, owner, true)? != target {
            return refuse("assignment_worktree_outcome_unknown");
        }
        source.verify(store.key().checkout_root(), witness)?;
        ordinary::require_target(target, &head, source.ordinary_target_ref.as_deref())?;
        if baseline_delta(db, task, source, scope, baseline)? != delta
            || ordinary::index_digest(target, &effect_paths)? != index
            || before.iter().any(|(path, expected)| ordinary::version(target, path).ok().as_ref() != Some(expected))
        {
            return refuse("assignment_worktree_outcome_unknown");
        }
        if let Some(custody) = custody.as_ref() {
            if !custody.recheck(&source.path, target)? {
                return refuse("assignment_worktree_outcome_unknown");
            }
        }
        effect.apply_to(target)?;
        ordinary::require_target(target, &head, source.ordinary_target_ref.as_deref())?;
        if ordinary::index_digest(target, &effect_paths)? != index {
            return refuse("assignment_worktree_outcome_unknown");
        }
        if let Some(custody) = custody.as_ref() {
            if !custody.recheck(&source.path, target)? {
                return refuse("assignment_worktree_outcome_unknown");
            }
        }
        if let Some(custody) = custody.as_ref() {
            if !custody.copy_outputs(&source.path, target)? {
                return refuse("assignment_worktree_outcome_unknown");
            }
            let root = crate::digest(target.as_os_str().as_encoded_bytes());
            for (path, copy) in &custody.copies {
                event_tx(db, task, "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED", json!({
                    "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,
                    "target_root_sha256":root,"path":path,"fingerprint":copy.source,
                    "replaced":copy.replaces,"reason":"declared_output",
                }))?;
            }
        }
        let mut observed_after = ordinary::Baseline::new();
        for (path, expected) in after {
            let actual = ordinary::version(target, &path)?;
            let matches = match (&actual, &expected) {
                (Some((actual_mode, actual_hash)), Some((expected_mode, expected_hash))) => {
                    // Git transports an executable flag, not group/other permission bits.
                    actual_mode & 0o100 == expected_mode & 0o100 && actual_hash == expected_hash
                }
                (None, None) => true,
                _ => false,
            };
            if !matches {
                return refuse("assignment_worktree_outcome_unknown");
            }
            observed_after.insert(path, actual);
        }
        let after = observed_after;
        let removed = after.iter().filter(|(_, fingerprint)| fingerprint.is_none())
            .map(|(path, _)| path).collect::<Vec<_>>();
        let changed = after.iter().filter_map(|(path, value)| value.as_ref().map(|value| (path, &value.1)))
            .collect::<BTreeMap<_, _>>();
        let target_after = crate::digest(&serde_json::to_vec(&after)?);
        if partial {
            // The free files are in the destination; the copy stays bound and the held
            // files transfer on a later pass, which finds these already present.
            record_partial(db, task, assignment, revision, &source.id, &after, &present,
                &json!({"base":source.base_sha,"ordinary_target":root_digest,
                    "sprint_dirty_batch":source.ordinary_batch_id,"target_head":head,
                    "elapsed_ms":started.elapsed().as_millis().max(1) as u64}))?;
            let updated = db.execute("UPDATE assignment_worktrees SET state='bound'
                 WHERE task_id=? AND revision=? AND assignment_ref=? AND state='integrating'",
                (task, revision, assignment))?;
            if updated != 1 {
                return refuse("assignment_worktree_outcome_unknown");
            }
            return Ok(false);
        }
        let event = event_tx(db, task, "ASSIGNMENT_WORKTREE_INTEGRATED", json!({
            "revision":revision,"assignment_ref":assignment,"checkout_id":source.id,"base":source.base_sha,
            "target_after":target_after,"paths":paths,"path_hashes":changed,"target_fingerprints":after,
            "removed_paths":removed,"already_present":present,
            "ordinary_target":root_digest,"sprint_dirty_batch":source.ordinary_batch_id,
            "target_head":head,"three_way":merged,"elapsed_ms":started.elapsed().as_millis().max(1) as u64,
            "conflict_id":resolution.map(|(conflict, _)| &conflict["conflict_id"])
        }))?;
        let updated = db.execute("UPDATE assignment_worktrees SET state='integrated',integrated_digest=?,integrated_event=?
             WHERE task_id=? AND revision=? AND assignment_ref=? AND state='integrating'",
            (target_after, event, task, revision, assignment))?;
        if updated != 1 {
            return refuse("assignment_worktree_outcome_unknown");
        }
        disposition::consultation::supersede_after_transfer(db,task,assignment,event)?;
        db.execute(
            "DELETE FROM runtime_requests WHERE task_id=?1 AND request_key=?2
             AND actor=?3 AND operation=?3",
            (task, &source.id, ORDINARY_BASELINE_BYTES),
        )?;
        if matches!(baseline, OrdinaryBaseline::Journal { .. }) {
            db.execute("DELETE FROM assignment_worktree_baseline_files WHERE task_id=? AND checkout_id=?",
                (task, &source.id))?;
        }
        Ok(true)
    })?;
    if applied {
        Ok(())
    } else {
        refuse("assignment_worktree_target_busy")
    }
}

fn integration_candidates(db: &Connection, task: &str) -> CoreResult<Vec<(String, bool)>> {
    if !installed(db)? {
        return Ok(Vec::new());
    }
    let mut sql = db.prepare(&format!(
        "SELECT w.assignment_ref,n.status!='completed' FROM assignment_worktrees w
             JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
               AND n.node_id=w.node_id AND {}
             JOIN runtime_tasks t ON t.task_id=n.task_id
             WHERE w.task_id=? AND w.state='bound' AND {}
               AND (n.status='completed' OR (n.status IN ('cancelled','failed')
                 AND (n.revision<t.revision OR t.state IN ('PLANNING','RECONCILING'))))
             ORDER BY n.status='completed',w.rowid",
        recovery::MATCH_NODE,
        recovery::NOT_RETIRED
    ))?;
    let rows = sql
        .query_map([task], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// A completed copy whose transfer was refused before any effect waits while
/// other workers of the task are still live, instead of stopping the task and
/// cancelling them. The refusal is about this copy only; once the live workers
/// finish, the next pass retries it and an unchanged refusal follows the
/// ordinary failure route with nothing live left to lose.
fn defer_behind_live_writers(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    error: &CoreError,
) -> CoreResult<bool> {
    let code = error.code();
    if !matches!(error, CoreError::Refused(_))
        || !(code.starts_with("assignment_worktree_") || code == "worktree_binding_invalid")
        || code == "assignment_worktree_outcome_unknown"
    {
        return Ok(false);
    }
    store.write(|db| {
        ownership::check_tx(db, task, owner)?;
        let live = live_sibling_workers(db, task, assignment)?;
        if live.is_empty() {
            return Ok(false);
        }
        record_deferral(db, task, assignment, code, &live, &[], None)
    })
}

/// Sibling workers of the task that are actually live: a worker slot still reserved
/// for an assignment whose node is still running in the current revision. A failed,
/// completed, cancelled or replaced node never counts, even while its slot waits for
/// observed process exit.
fn live_sibling_workers(db: &Connection, task: &str, assignment: &str) -> CoreResult<Vec<String>> {
    let mut live = db.prepare(
        "SELECT DISTINCT c.assignment_ref FROM capacity_reservations c
         JOIN runtime_tasks t ON t.task_id=c.task_id
         JOIN runtime_nodes n ON n.task_id=c.task_id AND n.revision=t.revision
           AND n.assignment_ref=c.assignment_ref AND n.status='running'
         WHERE c.task_id=?1 AND c.kind='worker' AND c.state!='released'
           AND c.assignment_ref IS NOT NULL AND c.assignment_ref!=?2
         ORDER BY c.assignment_ref",
    )?;
    let live = live
        .query_map((task, assignment), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(live)
}

/// Record, once per distinct cause, that a completed copy's transfer waits. The wait is
/// durable and names what it waits for, so a pass that only polls is never silent.
fn record_deferral(
    db: &Connection,
    task: &str,
    assignment: &str,
    code: &str,
    live: &[String],
    holders: &[String],
    held: Option<&HeldPaths>,
) -> CoreResult<bool> {
    {
        let Some(revision) = db
            .query_row(
                "SELECT revision FROM assignment_worktrees WHERE task_id=? AND assignment_ref=?
                 AND state='bound' ORDER BY revision DESC LIMIT 1",
                (task, assignment),
                |row| row.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok(false);
        };
        let mut evidence = json!({
            "revision":revision,"assignment_ref":assignment,"reason":code,
            "waiting_for":live,
        });
        if !holders.is_empty() {
            evidence["destination_holders"] = json!(holders);
        }
        if let Some(held) = held.filter(|held| !held.is_empty()) {
            evidence["waiting_on"] = waiting_on(held);
        }
        let previous: Option<String> = db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
                 AND type='ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED'
                 AND json_extract(payload_json,'$.assignment_ref')=?
                 ORDER BY id DESC LIMIT 1",
                (task, assignment),
                |row| row.get(0),
            )
            .optional()?;
        if previous
            .as_deref()
            .map(serde_json::from_str::<serde_json::Value>)
            .transpose()?
            .as_ref()
            != Some(&evidence)
        {
            event_tx(
                db,
                task,
                "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED",
                evidence,
            )?;
        }
        Ok(true)
    }
}

/// A transfer refused because its destination is busy (the repository lock, a
/// sprint peer that goes first, another task's writer or review) waits on the next
/// pass. Record that wait with its live siblings and the other tasks of the sprint
/// batch still ahead of it.
fn record_busy_deferral(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
    held: Option<&HeldPaths>,
) -> CoreResult<()> {
    store.write(|db| {
        ownership::check_tx(db, task, owner)?;
        let live = live_sibling_workers(db, task, assignment)?;
        // A wait on named files names exactly the tasks holding them; otherwise the
        // earlier sprint members still ahead of this copy.
        let holders = match held.filter(|held| !held.is_empty()) {
            Some(held) => held
                .values()
                .filter(|holder| holder.as_str() != "owner")
                .cloned()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect(),
            None => sprint::unreleased_earlier_peers(db, task)?,
        };
        record_deferral(
            db,
            task,
            assignment,
            "assignment_worktree_target_busy",
            &live,
            &holders,
            held,
        )
        .map(|_| ())
    })
}

/// Avoid taking the repository lock when only owner decisions are pending.
pub fn has_integration_candidates(db: &Connection, task: &str) -> CoreResult<bool> {
    if crate::lifecycle::domain::task_tx(db, task)?.0 == crate::TaskState::WaitingUser {
        return Ok(consultation::planning_settlement(db, task)?.is_some());
    }
    if interrupted::candidate(db, task)?.is_some() {
        return Ok(true);
    }
    for (assignment, _) in integration_candidates(db, task)? {
        if !disposition::pending_on(db, task, Some(&assignment))?
            || disposition::outdated_transfer_retry(db, task, &assignment)?.is_some()
            || disposition::consultation::consider_open(db, task, &assignment)?
            || disposition::consultation::authorized(db, task, &assignment)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn required_disposition(db: &Connection, task: &str) -> CoreResult<bool> {
    disposition::required_on(db, task, None)
}

pub fn has_interrupted_integration(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(interrupted::candidate(db, task)?.is_some())
}

pub fn pending_disposition(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(disposition::pending_on(db, task, None)?
        || consultation::waiting(db, task, crate::lifecycle::domain::task_tx(db, task)?.1)?
            .is_some())
}

/// Recheck process-exit evidence and custody for every completed checkout.
pub fn integrate_ready(store: &Store, task: &str, owner: &ownership::OwnerEpoch) -> CoreResult<()> {
    let result = integrate_ready_inner(store, task, owner);
    // A transferred copy has no later consumer: review and verification read the
    // destination. Removal is best effort and is retried by the reconciler.
    if let Err(error) = cleanup::remove_integrated(store, task) {
        eprintln!(
            "cortex: integrated worker checkout cleanup deferred ({})",
            error.code()
        );
    }
    result
}

fn integrate_ready_inner(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
) -> CoreResult<()> {
    let (active, plan_settlement) = store.read(|db| {
        ownership::check_tx(db, task, owner)?;
        let (state, _) = crate::lifecycle::domain::task_tx(db, task)?;
        Ok((
            matches!(
                state,
                crate::TaskState::Executing
                    | crate::TaskState::Planning
                    | crate::TaskState::Reconciling
            ),
            consultation::planning_settlement(db, task)?,
        ))
    })?;
    if let Some(assignment) = plan_settlement {
        let integrating = store.read(|db| interrupted::candidate(db, task))?;
        return match integrating.as_deref() {
            Some(current) if current == assignment => {
                interrupted::reconcile(store, task, owner).map(|_| ())
            }
            Some(_) => Ok(()),
            None => integrate(store, task, owner, &assignment),
        };
    }
    if !active {
        return Ok(());
    }
    if !interrupted::reconcile(store, task, owner)? {
        return Ok(());
    }
    let preparing = store.read(|db| {
        let (state, _) = crate::lifecycle::domain::task_tx(db, task)?;
        Ok(matches!(
            state,
            crate::TaskState::Planning | crate::TaskState::Reconciling
        ))
    })?;
    if let Some(conflict) = store.read(|db| {
        if preparing {
            Ok(None)
        } else {
            active_conflict(db, task)
        }
    })? {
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
    for (assignment, unfinished) in ready {
        if store.read(|db| disposition::pending_on(db, task, Some(&assignment)))?
            && !store.write(|db| {
                ownership::check_tx(db, task, owner)?;
                let retry = disposition::outdated_transfer_retry(db, task, &assignment)?;
                if retry.is_none() && disposition::consultation::authorized(db,task,&assignment)? {
                    return Ok(true);
                }
                if retry.is_none() && disposition::consultation::consider_open(db,task,&assignment)? {
                    disposition::consultation::request_open(db,task,&assignment)?;
                    return Ok(false);
                }
                let Some((question, reason)) = retry else {
                    return Ok(false);
                };
                let (revision, source, witness, scope) = match completed_scope(db, task, owner, &assignment, "bound", false) {
                    Ok(scope) => scope,
                    Err(error) if matches!(error.code(),
                        "assignment_worktree_not_settled" | "assignment_worktree_disposition_stale") =>
                    {
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                };
                if reason == "assignment_worktree_cancelled_changes" {
                    source.verify(store.key().checkout_root(), &witness)?;
                    let baseline = source.ordinary_baseline.as_ref()
                        .ok_or(CoreError::Refused("assignment_worktree_not_settled"))?;
                    let sprint = source.ordinary_batch_id.is_none() && sprint::cohort(db, task)?.is_some();
                    let target = destination(store, db, task, owner, sprint || source.ordinary_batch_id.is_some())?;
                    let mut unclassified = None;
                    let observed = baseline_delta(db, task, &source, &scope, baseline)
                        .and_then(|delta| retained_ignored::observe(
                            db, task, &assignment, &source, &target, &scope, baseline, &delta, &mut unclassified,
                        ));
                    match observed {
                        Ok(_) => {}
                        Err(error) if matches!(error, CoreError::Refused(_)) => {
                            if let Some(path) = unclassified.as_ref() {
                                record_ignored_blocker(db, task, &assignment, path)?;
                            }
                            let offer_keep_both = unclassified.as_ref().is_some_and(|path| path.keep_both.is_some())
                                && !disposition::offers_ignored_keep_both(db, task, &question)?;
                            event_tx(db, task, "ASSIGNMENT_WORKTREE_DISPOSITION_RECHECKED", json!({
                                "assignment_ref":assignment,"question_id":question,"revision":revision,
                                "reason":"owner_reconciliation_still_required","blocker":error.code(),
                                "custody_policy":retained_ignored::POLICY_VERSION,
                            }))?;
                            if offer_keep_both && !disposition::consultation::request(db,task,&assignment,error.code())? {
                                db.execute(
                                    "UPDATE pending_questions SET status='superseded',answered_at=?
                                     WHERE task_id=? AND id=? AND status='open'",
                                    (crate::now(), task, &question),
                                )?;
                                disposition::ask_tx(db, task, &assignment, error.code())?;
                            }
                            return Ok(false);
                        }
                        Err(error) => return Err(error),
                    }
                }
                db.execute(
                    "UPDATE pending_questions SET status='superseded',answered_at=?
                     WHERE task_id=? AND id=? AND status='open'",
                    (crate::now(), task, &question),
                )?;
                event_tx(db, task, "ASSIGNMENT_WORKTREE_DISPOSITION_RECHECKED", json!({
                    "assignment_ref":assignment,"question_id":question,"revision":revision,
                    "reason":reason,"custody_policy":retained_ignored::POLICY_VERSION,
                }))?;
                Ok(true)
            })?
        {
            continue;
        }
        let required = store.read(|db| disposition::required_on(db, task, Some(&assignment)))?;
        if preparing && !required {
            continue;
        }
        let mut held = None;
        let result = if unfinished && !required {
            recovery::retire_cancelled(store, task, owner, &assignment)
        } else {
            integrate_inner(store, task, owner, &assignment, None, &mut held)
        };
        match result {
            Err(error) if error.code() == "assignment_worktree_target_busy" => {
                // Each transfer has its own admission. A busy path leaves
                // its source bound while independent results settle.
                if !unfinished {
                    record_busy_deferral(store, task, owner, &assignment, held.as_ref())?;
                }
                deferred = Some(error);
            }
            Err(error)
                if error.code() == "assignment_worktree_conflict"
                    && !preparing
                    && store.read(|db| active_conflict(db, task))?.is_some() =>
            {
                return Ok(());
            }
            Err(error)
                if !preparing
                    && !unfinished
                    && !required
                    && defer_behind_live_writers(store, task, owner, &assignment, &error)? =>
            {
                // Nothing was applied. The copy stays bound and its dependents
                // wait; live siblings keep working and the next pass retries.
                deferred = Some(CoreError::Refused("assignment_worktree_target_busy"));
            }
            Err(error) => {
                if matches!(error, CoreError::Refused(_)) {
                    store.write(|db| {
                        ownership::check_tx(db, task, owner)?;
                        busy_transfer::record_refusal(db, task, &assignment, error.code())
                    })?;
                }
                if disposition::ask(store, task, owner, &assignment, error.code())? {
                    if preparing {
                        return Ok(());
                    }
                    continue;
                }
                if error.code() == "assignment_worktree_not_settled" {
                    deferred = Some(error);
                } else {
                    return Err(error);
                }
            }
            Ok(()) => {}
        }
    }
    deferred.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    include!("assignments/already_present_tests.rs");
    include!("assignments/android_recovery_tests.rs");
    include!("assignments/busy_transfer_tests.rs");
    include!("assignments/cleanup_tests.rs");
    include!("assignments/external_watch_tests.rs");
    include!("assignments/live_sibling_tests.rs");
    include!("assignments/missing_tests.rs");
    include!("assignments/planning_wait_tests.rs");
    include!("assignments/required_disposition_tests.rs");
    include!("assignments/reproducible_output_tests.rs");
    include!("assignments/seeded_tests.rs");
    use crate::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::PathBuf,
    };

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

    fn select_private_review(store: &Store) {
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='fixture'", [])?;
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('fixture',1,'review','worker-code-reviewer','Review',
                 '[]','[]','review','running','review-1',NULL)",
                [],
            )?;
            event_tx(db, "fixture", "REVIEW_WORKTREE_SELECTED",
                json!({"revision":1,"node":"review","assignment_ref":"review-1"}))?;
            Ok(())
        }).unwrap();
    }

    #[test]
    fn private_review_retries_one_comparison_after_external_drift_and_writer_release() {
        struct Host;
        impl crate::scheduler::SchedulingPolicy for Host {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }

            fn supports_review_worktrees(&self) -> bool {
                true
            }
        }

        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        let root = store.key().checkout_root();
        fs::write(root.join("gamma.txt"), "before").unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='fixture' AND stage='execution'", [])?;
            event_tx(db, "fixture", "RUNTIME_UNCERTAINTY_RECORDED",
                json!({"reason":"turn_outcome_unknown"}))?;
            event_tx(db, "fixture", "REVIEW_REVISION_UNSTABLE",
                json!({"assignment_ref":"prior","drift":"external"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]','[\"gamma.txt\"]','execution','running','peer-a',NULL)", [])?;
            Ok(())
        }).unwrap();
        let first = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap();
        fs::write(root.join("gamma.txt"), "after").unwrap();
        assert_eq!(fs::read(first.path().join("gamma.txt")).unwrap(), b"before");
        let failure = SnapshotDeferral::InventoryMismatch {
            canonical_only: 0,
            private_only: 0,
            changed: 1,
            empty_directory_differences: 0,
            index_changed: false,
        };
        let deferred = store
            .write(|db| {
                defer_snapshot(db, "fixture", &owner, "review-1", failure)?;
                let (id, raw): (i64, String) = db.query_row(
                    "SELECT id,payload_json FROM runtime_events WHERE task_id='fixture'
                 AND type='REVIEW_WORKTREE_DEFERRED'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                let details: serde_json::Value = serde_json::from_str(&raw)?;
                assert_eq!(details["comparison"], json!(failure)["comparison"]);
                assert_eq!(details["canonical_writer_active"], true);
                assert!(!raw.contains("gamma.txt"));
                assert!(!policy::review_snapshot_candidate(db, "fixture")?);
                db.execute(
                    "UPDATE runtime_nodes SET assignment_ref='peer-b' WHERE task_id='peer'",
                    [],
                )?;
                assert!(!policy::review_snapshot_candidate(db, "fixture")?);
                db.execute(
                    "UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'",
                    [],
                )?;
                assert!(policy::review_snapshot_candidate(db, "fixture")?);
                Ok(id)
            })
            .unwrap();
        cleanup_review(&store, "fixture", &owner, "review-1").unwrap();
        let claims =
            crate::scheduler::claim_ready(&store, "fixture", &owner, "host", &Host).unwrap();
        assert_eq!(claims.len(), 1);
        let retry = &claims[0];
        let second = provision_review(&store, "fixture", &owner, retry, &trees).unwrap();
        assert_eq!(fs::read(second.path().join("gamma.txt")).unwrap(), b"after");
        store.write(|db| {
            let raw: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='fixture'
                 AND type='REVIEW_WORKTREE_SELECTED' AND json_extract(payload_json,'$.assignment_ref')=?",
                [retry], |row| row.get(0))?;
            let selected: serde_json::Value = serde_json::from_str(&raw)?;
            assert_eq!(selected["retry_after_deferral"], deferred);
            assert_eq!(selected["input_changed"], "canonical_writer_released");
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            defer_snapshot(db, "fixture", &owner, retry, failure)?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            Ok(())
        }).unwrap();
        cleanup_review(&store, "fixture", &owner, retry).unwrap();
    }

    #[test]
    fn private_review_bound_mismatch_requires_new_external_instability_without_a_writer() {
        let fixture = Fixture::new();
        let (store, _trees, owner) = setup(&fixture);
        select_private_review(&store);
        store
            .write(|db| {
                let drift = json!({"assignment_ref":"prior","drift":"external"});
                event_tx(db, "fixture", "REVIEW_REVISION_UNSTABLE", drift)?;
                let failure = SnapshotDeferral::BoundPathsMismatch {
                    required: 2,
                    canonical_only: 0,
                    private_only: 0,
                    content_changed: 1,
                    mode_only: 0,
                    private_unsupported: 0,
                    canonical_changed_since_inventory: 1,
                };
                defer_snapshot(db, "fixture", &owner, "review-1", failure)?;
                let raw: String = db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE task_id='fixture'
                 AND type='REVIEW_WORKTREE_DEFERRED'",
                    [],
                    |row| row.get(0),
                )?;
                let details: serde_json::Value = serde_json::from_str(&raw)?;
                assert_eq!(details["comparison"], json!(failure)["comparison"]);
                assert_eq!(details["canonical_writer_active"], false);
                assert!(!policy::review_snapshot_candidate(db, "fixture")?);
                event_tx(
                    db,
                    "fixture",
                    "REVIEW_REVISION_UNSTABLE",
                    json!({"assignment_ref":"live"}),
                )?;
                assert!(!policy::review_snapshot_candidate(db, "fixture")?);
                event_tx(
                    db,
                    "fixture",
                    "REVIEW_REVISION_UNSTABLE",
                    json!({"assignment_ref":"live","drift":"external"}),
                )?;
                assert!(policy::review_snapshot_candidate(db, "fixture")?);
                event_tx(db, "fixture", "TASK_REOPENED", json!({}))?;
                assert!(!policy::review_snapshot_candidate(db, "fixture")?);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn private_review_retries_once_on_source_drift_only_while_canonical_writer_remains() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let peer = TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        store.write(|db| {
            event_tx(db, "fixture", "RUNTIME_UNCERTAINTY_RECORDED",
                json!({"reason":"turn_outcome_unknown"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]',?,'execution','running','peer-a',NULL)",
                [json!(["alpha.txt"]).to_string()])?;
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            defer_review(db, "fixture", &owner, "review-1", "review_worktree_source_changed")?;
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            event_tx(db, "peer", "ASSIGNMENT_WORKTREE_SELECTED", json!({
                "assignment_ref":"peer-a","revision":1,"ordinary_isolation":true,
            }))?;
            Ok(())
        }).unwrap();
        let isolated = provision(&store, "peer", &peer, "peer-a", &trees).unwrap();
        assert_ne!(isolated.path(), store.key().checkout_root());
        store.write(|db| {
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'next','worker-backend-dev','Edit','[]',?,'execution','running','peer-b',NULL)",
                [json!(["beta.txt"]).to_string()])?;
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            db.execute("UPDATE runtime_nodes SET status='running',assignment_ref='review-2'
                WHERE task_id='fixture' AND node_id='review'", [])?;
            event_tx(db, "fixture", "REVIEW_WORKTREE_SELECTED", json!({"revision":1,"node":"review","assignment_ref":"review-2"}))?;
            defer_review(db, "fixture", &owner, "review-2", "review_worktree_source_changed")?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            Ok(())
        }).unwrap();
    }

    #[test]
    fn scoped_review_freezes_its_input_before_a_disjoint_writer_starts() {
        use crate::lifecycle::{completion, reconciliation, review as verdict};
        use std::os::unix::fs::MetadataExt;

        struct Host;
        impl crate::scheduler::SchedulingPolicy for Host {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }

            fn supports_review_worktrees(&self) -> bool {
                true
            }
        }

        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        fs::write(root.join("alpha.txt"), "reviewed\n").unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='fixture'", [])?;
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='fixture'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('fixture',1,'review','worker-code-reviewer','Review',
                '[]','[\"alpha.txt\"]','review','pending',NULL,NULL)", [])?;
            event_tx(db, "fixture", "NATIVE_PROJECT_WRITTEN",
                json!({"path":"alpha.txt","sha256":crate::digest(b"reviewed\n")}))?;
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            Ok(())
        }).unwrap();
        let claims =
            crate::scheduler::claim_ready(&store, "fixture", &owner, "host", &Host).unwrap();
        assert_eq!(claims.len(), 1);
        let assignment = &claims[0];
        let copy = provision_review(&store, "fixture", &owner, assignment, &trees).unwrap();
        let digest = store
            .read(|db| review_source_digest(db, "fixture", assignment))
            .unwrap()
            .unwrap();
        let observe = |dir: &Path| {
            let file = dir.join("alpha.txt");
            let mode = file.metadata().unwrap().mode() & 0o777;
            let hash = crate::digest(&fs::read(file).unwrap());
            completion::EvidenceSnapshot {
                task_files: BTreeMap::from([("alpha.txt".into(), format!("file:{mode:o}:{hash}"))]),
                ..Default::default()
            }
        };
        let mut frozen = observe(copy.path());
        frozen.review_checkout_evidence = Some(copy.evidence(owner.epoch).unwrap());
        let report = "The change to alpha.txt is approved.";
        frozen
            .artifacts
            .insert("approval".into(), crate::digest(report.as_bytes()));
        let reviewed = completion::task_files_digest(&["alpha.txt".into()], &frozen).unwrap();
        let hash = crate::digest(&fs::read(copy.path().join("alpha.txt")).unwrap());
        store.write(|db| {
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
                VALUES (?,'fixture','review-attempt','worker-code-reviewer','ready','ready','review-channel',1,'now','now')",
                [assignment])?;
            db.execute("INSERT INTO trusted_channels
                (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                VALUES ('review-channel','fixture','fixture','review-thread','worker',?,'review-attempt',1,'now')",
                [assignment])?;
            for (node, id, model) in [("first", "a1", "fixture-writer"), ("review", assignment.as_str(), "fixture-reviewer")] {
                event_tx(db, "fixture", "NATIVE_ROUTE_SELECTED", json!({
                    "assignment_ref":id,"node":node,"revision":1,"route_engine":"fixture","model":model
                }))?;
            }
            let hashes = BTreeMap::from([("alpha.txt".to_owned(), hash.clone())]);
            let packet = reconciliation::review_packet_tx(db, "fixture", "review", None, None, &hashes)?;
            assert_eq!(packet["review_binding"]["paths"], json!(["alpha.txt"]));
            event_tx(db, "fixture", "REVIEW_PACKET", json!({
                "assignment_ref":assignment,"node":"review","binding":packet["review_binding"],"packet":packet
            }))?;
            completion::start_review_tx(db, "fixture", assignment, &frozen)?;
            db.execute("INSERT INTO runtime_requests VALUES
                ('fixture',?,'review-channel','native_file_read',?,?)",
                (format!("file-read:{}",crate::digest(b"alpha.txt")), &hash,
                json!({"observed":true,"complete":true,"sha256":hash}).to_string()))?;
            Ok(())
        }).unwrap();
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]','[\"beta.txt\"]','execution','running','peer-a',NULL)", [])?;
            Ok(())
        }).unwrap();
        fs::write(root.join("beta.txt"), "peer output\n").unwrap();
        assert_eq!(
            fs::read(copy.path().join("beta.txt")).unwrap(),
            b"base beta\n"
        );
        assert_eq!(
            fs::read(copy.path().join("alpha.txt")).unwrap(),
            b"reviewed\n"
        );
        assert_eq!(
            store
                .read(|db| review_source_digest(db, "fixture", assignment))
                .unwrap(),
            Some(digest)
        );
        let approval =
            json!({"summary":report,"report_ref":"approval","verdict":"APPROVE","checks":[]});
        store.write(|db| {
            assert!(verdict::preflight_result_tx(db, "fixture", assignment, "approve", &frozen)?.is_none());
            db.execute("INSERT INTO reports VALUES ('approval','fixture','report','approval.md','now')", [])?;
            db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
                VALUES ('fixture','worker_result',?,'approval',?,'runtime','now')",
                (assignment, json!({"report_ref":"approval"}).to_string()))?;
            completion::record_result_tx(db, "fixture", assignment, &approval, &frozen)?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE task_id='fixture' AND idempotency_key=?", [assignment])?;
            db.execute("INSERT INTO capacity_reservations VALUES
                ('review-cap','fixture','fixture',?,'review-attempt','worker','released','now','now','no_engine_process')",
                [assignment])?;
            verdict::advance_tx(db, "fixture")?;
            Ok(())
        }).unwrap();
        cleanup_review(&store, "fixture", &owner, assignment).unwrap();
        assert!(!copy.path().exists());
        assert_eq!(fs::read(root.join("beta.txt")).unwrap(), b"peer output\n");
        let key = store.key().clone();
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        let root = store.key().checkout_root();
        assert_eq!(
            store
                .write(|db| completion::record_result_tx(
                    db, "fixture", assignment, &approval, &frozen
                ))
                .unwrap_err()
                .code(),
            "stale_assignment_result"
        );
        store
            .write(|db| {
                let (event, _, binding) = completion::verification_authority(db, "fixture")?;
                assert_eq!(binding, reviewed);
                let raw: String = db.query_row(
                    "SELECT payload_json FROM runtime_events
                WHERE task_id='fixture' AND type='WORKER_COMPLETED' AND id=?",
                    [event.unwrap()],
                    |r| r.get(0),
                )?;
                let approval: serde_json::Value = serde_json::from_str(&raw)?;
                assert_eq!(approval["assignment_ref"], assignment.as_str());
                assert_eq!(approval["result"]["verdict"], "APPROVE");
                assert_eq!(
                    approval["result"]["review_independence"]["status"],
                    "independent"
                );
                assert_eq!(
                    approval["result"]["review_checkout"],
                    json!(frozen.review_checkout_evidence)
                );
                completion::verification_preflight_tx(db, "fixture", &observe(root))
            })
            .unwrap();
        fs::write(root.join("alpha.txt"), "changed after approval\n").unwrap();
        assert_eq!(
            store
                .write(|db| completion::verification_preflight_tx(db, "fixture", &observe(root)))
                .unwrap_err()
                .code(),
            "verification_review_revision_changed"
        );
    }

    /// With no exact lease, a running writer still calls for a frozen copy.
    #[test]
    fn a_review_in_a_checkout_shared_with_a_running_writer_reads_a_private_copy() {
        let fixture = Fixture::new();
        let (store, _trees, _owner) = setup(&fixture);
        select_private_review(&store);
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]',?,'execution','running','peer-a',NULL)",
                [json!(["gamma.txt"]).to_string()])?;
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'", [])?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            Ok(())
        }).unwrap();
    }

    #[test]
    fn a_deferred_private_review_with_exact_files_waits_only_for_overlapping_writers() {
        let fixture = Fixture::new();
        let (store, _trees, owner) = setup(&fixture);
        select_private_review(&store);
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='fixture' AND stage='execution'", [])?;
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_INTEGRATED",
                json!({"assignment_ref":"a1","paths":["alpha.txt"]}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]',?,'execution','running','peer-a',NULL)",
                [json!(["beta.txt"]).to_string()])?;
            defer_review(db, "fixture", &owner, "review-1", "review_snapshot_inventory_mismatch")?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            db.execute("UPDATE runtime_nodes SET scope_json=? WHERE task_id='peer'",
                [json!(["alpha.txt"]).to_string()])?;
            let wait = policy::review_writer_tx(db, "fixture")?.unwrap();
            assert_eq!(wait["holder_assignment"], "peer-a");
            Ok(())
        }).unwrap();
    }

    /// Without complete attribution the live fallback still waits for the writer.
    #[test]
    fn a_deferred_private_review_waits_for_the_canonical_writer_before_live_fallback() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        let root = store.key().checkout_root();
        fs::write(root.join("gamma.txt"), "captured input\n").unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='fixture' AND stage='execution'", [])?;
            event_tx(db, "fixture", "RUNTIME_UNCERTAINTY_RECORDED",
                json!({"reason":"turn_outcome_unknown"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]',?,'execution','running','peer-a',NULL)",
                [json!(["gamma.txt"]).to_string()])?;
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            assert!(!crate::lifecycle::review::external_drift_exhausted(db, "fixture")?);
            Ok(())
        }).unwrap();
        let private = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap();
        fs::write(root.join("gamma.txt"), "independent writer changed input\n").unwrap();
        assert_eq!(
            fs::read_to_string(private.path().join("gamma.txt")).unwrap(),
            "captured input\n"
        );
        store.write(|db| {
            defer_review(db, "fixture", &owner, "review-1", "review_snapshot_inventory_mismatch")?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            let wait = policy::review_writer_tx(db, "fixture")?.unwrap();
            assert_eq!(wait["reason"], "deferred_review_quiet_checkout");
            assert_eq!(wait["holder_assignment"], "peer-a");
            assert_eq!(wait["holder_task"], "peer");
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type='REVIEW_WORKTREE_DEFERRED' AND json_extract(payload_json,'$.reason')='review_snapshot_inventory_mismatch'", [], |r|r.get::<_,i64>(0))?, 1);
            // Existing admission rechecks release the wait when the writer ends;
            // no new plan, review budget reset or owner answer is needed.
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'", [])?;
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            let (state, cycle): (String,i64) = db.query_row("SELECT state,review_cycle FROM runtime_tasks WHERE task_id='fixture'", [], |r|Ok((r.get(0)?,r.get(1)?)))?;
            assert_eq!(state, "REVIEWING");
            assert_eq!(cycle, 0);
            Ok(())
        }).unwrap();
    }

    /// Owner store 2026-12-11: a reviewer without a complete file binding waited
    /// 0.7 h behind another task's writer because its hold was the checkout root.
    /// The hold is the task's declared scopes: a writer elsewhere in the same
    /// checkout no longer delays the review, a writer under them still does, and a
    /// node that declared the whole project keeps the checkout root.
    #[test]
    fn a_review_without_a_file_binding_waits_only_for_writers_under_its_declared_scopes() {
        let fixture = Fixture::new();
        let (store, _trees, _owner) = setup(&fixture);
        select_private_review(&store);
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        let root = store.key().checkout_root().to_str().unwrap().to_owned();
        store.write(|db| {
            event_tx(db, "fixture", "RUNTIME_UNCERTAINTY_RECORDED",
                json!({"reason":"turn_outcome_unknown"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]',?,'execution','running','peer-a',NULL)",
                [json!(["gamma.txt"]).to_string()])?;
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'next','worker-backend-dev','Edit','[]',?,'execution','running','peer-b',NULL)",
                [json!(["beta.txt"]).to_string()])?;
            let wait = policy::review_writer_tx(db, "fixture")?.unwrap();
            assert_eq!(wait["paths"], json!([format!("{root}/beta.txt")]));
            assert_eq!(wait["holder_node"], "next");
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='peer' AND node_id='next'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('fixture',1,'whole','worker-backend-dev','Work',
                '[]','[\".\"]','execution','completed',NULL,NULL)", [])?;
            let wait = policy::review_writer_tx(db, "fixture")?.unwrap();
            assert_eq!(wait["paths"], json!([root]));
            assert_eq!(wait["holder_node"], "edit");
            Ok(())
        }).unwrap();
    }

    /// Issue 93: after another actor's changes exhausted a review's rebind budget,
    /// the next review reads a stable private snapshot even with no writer running,
    /// and while another task's writer runs in the checkout a review that cannot
    /// take a snapshot waits for a quiet checkout instead of binding it live.
    #[test]
    fn exhausted_external_drift_admits_the_next_review_on_a_snapshot_or_a_quiet_checkout() {
        let fixture = Fixture::new();
        let (store, _trees, owner) = setup(&fixture);
        select_private_review(&store);
        TaskMachine::new(&store)
            .create("peer", "Independent writer", "owner")
            .unwrap();
        store.write(|db| {
            event_tx(db, "fixture", "RUNTIME_UNCERTAINTY_RECORDED",
                json!({"reason":"turn_outcome_unknown"}))?;
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='fixture' AND stage='execution'", [])?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            assert!(!crate::lifecycle::review::external_drift_exhausted(db, "fixture")?);
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            event_tx(db, "fixture", "REVIEW_REVISION_UNSTABLE", json!({
                "assignment_ref":"review-0","observed_digest":"d","bound_digest":"b","drift":"external"}))?;
            assert!(crate::lifecycle::review::external_drift_exhausted(db, "fixture")?);
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            db.execute("INSERT INTO runtime_nodes VALUES
                ('peer',1,'edit','worker-backend-dev','Edit','[]',?,'execution','running','peer-a',NULL)",
                [json!(["gamma.txt"]).to_string()])?;
            let wait = policy::review_writer_tx(db, "fixture")?.unwrap();
            assert_eq!(wait["reason"], "external_drift_quiet_checkout");
            assert_eq!(wait["holder_assignment"], "peer-a");
            assert!(policy::review_snapshot_candidate(db, "fixture")?);
            // The snapshot could not be taken: the review waits for the writer.
            defer_review(db, "fixture", &owner, "review-1", "review_revision_unavailable")?;
            assert!(!policy::review_snapshot_candidate(db, "fixture")?);
            assert!(policy::review_writer_tx(db, "fixture")?.is_some());
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'", [])?;
            assert!(policy::review_writer_tx(db, "fixture")?.is_none());
            // A reopened task starts with a fresh budget.
            event_tx(db, "fixture", "TASK_REOPENED", json!({}))?;
            assert!(!crate::lifecycle::review::external_drift_exhausted(db, "fixture")?);
            Ok(())
        }).unwrap();
    }

    /// A worker in its own isolated checkout never writes the canonical files an
    /// owner file lease protects, so it is not held behind that lease; a canonical
    /// claim of the same node still is. Integration checks the lease again.
    #[test]
    fn an_isolated_worker_does_not_wait_on_an_owner_lease_of_the_canonical_checkout() {
        use crate::scheduler::SchedulingPolicy;
        use crate::store::owner_file_leases as leases;
        let fixture = Fixture::new();
        let (store, _trees, _owner) = setup(&fixture);
        TaskMachine::new(&store)
            .create("solo", "Owner-leased writer", "owner")
            .unwrap();
        let epoch = leases::EditorEpoch::new();
        let editor = leases::Editor {
            epoch: &epoch,
            session: "window",
        };
        let checkout = leases::Checkout::identify(store.key().checkout_root()).unwrap();
        let file = leases::RelativePath::new("owner.txt").unwrap();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='solo'",
                    [],
                )?;
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('solo',1,'edit','worker-backend-dev','Edit',
                '[]','[\"owner.txt\"]','execution','pending',NULL,NULL)",
                    [],
                )?;
                leases::activate_editor_tx(db, &epoch)?;
                leases::acquire_tx(db, editor, &checkout, &file)?;
                let native = policy::NativePolicy::default();
                assert!(!native.may_claim(db, "solo", "edit")?);
                assert!(native.may_claim_with_checkout(db, "solo", "edit", None)?);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn private_review_keeps_the_canonical_snapshot_across_restart() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let key = store.key().clone();
        let root = key.checkout_root();
        fs::write(root.join("alpha.txt"), "staged input\n").unwrap();
        git(root, &["add", "alpha.txt"]);
        git(root, &["rm", "beta.txt"]);
        let index = fs::read(root.join(".git/index")).unwrap();
        fs::write(root.join("alpha.txt"), "review input\n").unwrap();
        fs::write(root.join("added.txt"), "untracked input\n").unwrap();
        fs::set_permissions(root.join("added.txt"), fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(
            root.join(".gitignore"),
            "/.cortex-dev/\n/.design-evidence/\n",
        )
        .unwrap();
        fs::create_dir(root.join(".design-evidence")).unwrap();
        fs::write(root.join(".design-evidence/view.txt"), "ignored evidence\n").unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json='[\"alpha.txt\",\".design-evidence\"]' WHERE node_id='first'", [])?;
            Ok(())
        }).unwrap();
        assert!(
            super::super::resolve_for_assignment(&store, "fixture", &owner, Some("review-1"))
                .is_err()
        );
        let checkout = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap();
        let path = checkout.path().to_owned();
        assert_ne!(path, root);
        let receipt_binding = checkout.evidence(owner.epoch).unwrap()["checkout"].clone();
        assert_eq!(
            store
                .read(|db| assignment_for_receipt(db, "fixture", &receipt_binding))
                .unwrap()
                .as_deref(),
            Some("review-1")
        );
        assert_eq!(fs::read(path.join("alpha.txt")).unwrap(), b"review input\n");
        assert_eq!(
            fs::read(path.join("added.txt")).unwrap(),
            b"untracked input\n"
        );
        assert_eq!(
            fs::metadata(path.join("added.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            fs::read(path.join(".design-evidence/view.txt")).unwrap(),
            b"ignored evidence\n"
        );
        assert!(!path.join("beta.txt").exists());
        assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
        assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"review input\n");
        let digest = store
            .read(|db| review_source_digest(db, "fixture", "review-1"))
            .unwrap()
            .unwrap();
        assert_eq!(digest.len(), 64);
        fs::write(root.join("alpha.txt"), "changed after snapshot\n").unwrap();
        drop(store);

        let store = Store::open(key, OpenMode::Initialize).unwrap();
        let checkout =
            super::super::resolve_for_assignment(&store, "fixture", &owner, Some("review-1"))
                .unwrap();
        assert_eq!(checkout.path(), path);
        assert_eq!(fs::read(path.join("alpha.txt")).unwrap(), b"review input\n");
        assert_eq!(
            store
                .read(|db| review_source_digest(db, "fixture", "review-1"))
                .unwrap(),
            Some(digest)
        );
        let moved = path.with_extension("moved");
        fs::rename(&path, &moved).unwrap();
        assert!(
            super::super::resolve_for_assignment(&store, "fixture", &owner, Some("review-1"))
                .is_err()
        );
        fs::rename(moved, &path).unwrap();
        assert_eq!(
            cleanup_review(&store, "fixture", &owner, "review-1")
                .unwrap_err()
                .code(),
            "review_worktree_cleanup_active"
        );
        store
            .write(|db| defer_review(db, "fixture", &owner, "review-1", "fixture"))
            .unwrap();
        let key = store.key().clone();
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        let retired = retired_review_batch(&store, None).unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(
            (retired[0].0.as_str(), retired[0].2.as_str()),
            ("fixture", "review-1")
        );
        cleanup_review(&store, "fixture", &owner, "review-1").unwrap();
        cleanup_review(&store, "fixture", &owner, "review-1").unwrap();
        assert!(retired_review_batch(&store, None).unwrap().is_empty());
        assert!(!path.exists());
        assert!(
            super::super::resolve_for_assignment(&store, "fixture", &owner, Some("review-1"))
                .is_err()
        );
    }

    #[test]
    fn private_review_preserves_empty_directory_inventory_and_refuses_new_entries() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let root = store.key().checkout_root().to_owned();
        fs::create_dir_all(root.join("removed")).unwrap();
        fs::write(root.join("removed/file.txt"), "tracked before deletion\n").unwrap();
        git(&root, &["add", "removed/file.txt"]);
        git(
            &root,
            &["commit", "-qm", "Input with a removable directory"],
        );
        fs::remove_dir_all(root.join("removed")).unwrap();
        fs::create_dir_all(root.join("visible-empty/nested")).unwrap();
        fs::create_dir_all(root.join("visible empty/пустой каталог")).unwrap();
        let ignore = fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
        fs::write(
            root.join(".gitignore"),
            format!("{ignore}\n/ignored-empty/\n"),
        )
        .unwrap();
        fs::create_dir_all(root.join("ignored-empty/cache")).unwrap();

        let checkout = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap();
        let path = checkout.path().to_owned();
        assert!(
            path.join("visible-empty/nested").is_dir(),
            "review input must preserve visible empty directories"
        );
        assert!(path.join("visible empty/пустой каталог").is_dir());
        assert!(!path.join("ignored-empty").exists());
        assert!(
            !path.join("removed").exists(),
            "deleted tracked input must not leave a new empty directory"
        );
        fs::create_dir(path.join("unexpected-empty")).unwrap();
        store
            .write(|db| defer_review(db, "fixture", &owner, "review-1", "fixture"))
            .unwrap();
        assert!(
            cleanup_review(&store, "fixture", &owner, "review-1").is_err(),
            "unrecorded directory changes stay in custody"
        );
        fs::remove_dir(path.join("unexpected-empty")).unwrap();
        cleanup_review(&store, "fixture", &owner, "review-1").unwrap();
        assert!(!path.exists());
        assert!(root.join("visible-empty/nested").is_dir());
        assert!(!root.join("removed").exists());
    }

    #[test]
    fn review_directory_inventory_is_relative_and_does_not_follow_foreign_links() {
        let fixture = Fixture::new();
        let (store, _trees, _owner) = setup(&fixture);
        let root = store.key().checkout_root();
        let outside = fixture.0.join("foreign-target");
        fs::create_dir_all(outside.join("not-project-content")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("foreign-link")).unwrap();
        fs::create_dir_all(root.join("visible folder/пусто")).unwrap();
        fs::create_dir_all(root.join("source/.tmp/empty")).unwrap();
        fs::create_dir_all(root.join(".tmp/private")).unwrap();
        fs::create_dir_all(root.join("ignored-cache/private")).unwrap();
        let ignore = fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
        fs::write(
            root.join(".gitignore"),
            format!("{ignore}\n/ignored-cache/\n"),
        )
        .unwrap();
        fs::create_dir(root.join("nested-repository")).unwrap();
        git(&root.join("nested-repository"), &["init", "-q"]);
        assert_eq!(
            ordinary::review_empty_directories(root).unwrap(),
            vec![
                "source/.tmp/empty".to_owned(),
                "visible folder/пусто".to_owned(),
            ]
        );
    }

    #[test]
    fn private_review_snapshot_survives_a_canonical_change_outside_the_reviewed_scope() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let root = store.key().checkout_root().to_owned();
        review::set_after_capture({
            let root = root.clone();
            move || {
                // An independent writer works while the snapshot is being verified.
                fs::write(root.join("gamma.txt"), "peer output\n").unwrap();
                git(&root, &["add", "gamma.txt"]);
                fs::write(root.join(".gitignore"), "/.cortex-dev/\n/peer-cache/\n").unwrap();
            }
        });
        let checkout = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap();
        assert_ne!(checkout.path(), root);
        assert_eq!(
            fs::read(checkout.path().join("alpha.txt")).unwrap(),
            b"base alpha\n"
        );
        assert!(!checkout.path().join("gamma.txt").exists());
        assert!(store
            .read(|db| review_bound(db, "fixture", "review-1"))
            .unwrap());
    }

    #[test]
    fn private_review_pins_only_exact_readable_ignored_write_receipts() {
        use crate::channels::{self, Principal};
        for scenario in [
            "exact",
            "changed",
            "race",
            "stale",
            "unreadable",
            "credential",
            "unconfirmed",
        ] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            let root = store.key().checkout_root();
            let path = if scenario == "credential" {
                "evidence/.env"
            } else {
                "evidence/output.txt"
            };
            fs::write(root.join(".gitignore"), "/.cortex-dev/\n/evidence/\n").unwrap();
            fs::create_dir(root.join("evidence")).unwrap();
            fs::write(root.join("evidence/unrelated"), "other worker").unwrap();
            fs::write(root.join(path), "retained").unwrap();
            store.write(|db|{
                let channel = channels::issue_tx(db,"fixture",&owner,Principal::Worker{assignment:"a1"})?;
                let hash = crate::digest(b"retained");
                let receipt=json!({"revision":1,"complete":scenario!="unconfirmed","reply":{"isError":false,
                    "structuredContent":{"path":path,"sha256":hash}}});
                db.execute("INSERT INTO runtime_requests VALUES ('fixture','write',?,'project_write','bound',?)",
                    (&channel.channel_id,receipt.to_string()))?;
                event_tx(db,"fixture","NATIVE_PROJECT_WRITTEN",json!({"channel_id":channel.channel_id,
                    "revision":1,"request_key":"write","operation":"project_write","path":path,"sha256":hash}))?;
                if scenario=="stale" {
                    event_tx(db,"fixture","NATIVE_PROJECT_CHANGED",json!({"path":path,"operation":"deleted"}))?;
                }
                event_tx(db,"fixture","RUNTIME_UNCERTAINTY_RECORDED",json!({"reason":"turn_outcome_unknown"}))?;
                channels::revoke_tx(db,&channel.channel_id)?;
                db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",[&channel.channel_id])?;
                Ok(())
            }).unwrap();
            select_private_review(&store);
            if scenario != "unreadable" {
                store.write(|db|{
                    db.execute("UPDATE runtime_nodes SET scope_json='[\"**\"]' WHERE assignment_ref='review-1'",[])?;
                    Ok(())
                }).unwrap();
            }
            if scenario == "changed" {
                fs::write(root.join(path), "other bytes").unwrap();
            }
            if scenario == "race" {
                let file = root.join(path);
                review::set_after_capture(move || fs::write(file, "other bytes").unwrap());
            }
            let result = provision_review(&store, "fixture", &owner, "review-1", &trees);
            if scenario == "exact" {
                let checkout = result.unwrap();
                assert_ne!(root, checkout.path());
                fs::write(root.join("beta.txt"), "independent edit").unwrap();
                assert_eq!(fs::read(checkout.path().join(path)).unwrap(), b"retained");
                assert_eq!(
                    fs::read(checkout.path().join("beta.txt")).unwrap(),
                    b"base beta\n"
                );
                assert!(!checkout.path().join("evidence/unrelated").exists());
                let source = checkout.evidence(owner.epoch).unwrap();
                let verify = || {
                    store
                        .read(|db| review::require_exact_inputs(db, "fixture", "review-1", &source))
                };
                verify().unwrap();
                fs::write(checkout.path().join(path), "replaced").unwrap();
                assert_eq!(
                    verify().unwrap_err().code(),
                    "review_worktree_ignored_input_changed"
                );
                fs::write(checkout.path().join(path), "retained").unwrap();
                verify().unwrap();
                assert!(store
                    .read(|db| review_bound(db, "fixture", "review-1"))
                    .unwrap());
                assert!(store
                    .read(|db| crate::lifecycle::reconciliation::review_lease_files(db, "fixture"))
                    .unwrap()
                    .is_none());
                store.write(|db|{
                    db.execute("UPDATE runtime_nodes SET status='completed' WHERE assignment_ref='review-1'",[])?;
                    Ok(())
                }).unwrap();
                cleanup_review(&store, "fixture", &owner, "review-1").unwrap();
                assert!(!checkout.path().exists());
                assert!(root.join(path).exists());
            } else {
                let reason = if matches!(scenario, "changed" | "race") {
                    "review_worktree_ignored_input_changed"
                } else {
                    "review_worktree_ignored_input_outside_scope"
                };
                assert_eq!(result.unwrap_err().code(), reason, "{scenario}");
                assert!(!store
                    .read(|db| review_bound(db, "fixture", "review-1"))
                    .unwrap());
                if scenario != "race" {
                    assert!(fs::read_dir(&trees).unwrap().next().is_none());
                }
            }
        }
    }

    #[test]
    fn private_review_snapshot_defers_before_copying_ignored_historical_inputs() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        fs::write(
            root.join(".gitignore"),
            "/.cortex-dev/\n/.workspace-build/\n",
        )
        .unwrap();
        fs::create_dir(root.join(".workspace-build")).unwrap();
        let path = ".workspace-build/old.txt";
        fs::write(root.join(path), "earlier output").unwrap();
        store
            .write(|db| {
                event_tx(
                    db,
                    "fixture",
                    "NATIVE_PROJECT_WRITTEN",
                    json!({"path":path}),
                )?;
                event_tx(
                    db,
                    "fixture",
                    "RUNTIME_UNCERTAINTY_RECORDED",
                    json!({"reason":"turn_outcome_unknown"}),
                )?;
                Ok(())
            })
            .unwrap();
        select_private_review(&store);
        let error = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap_err();
        assert_eq!(error.code(), "review_worktree_ignored_input_outside_scope");
        assert!(fs::read_dir(&trees).unwrap().next().is_none());
        store
            .write(|db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM review_worktrees", [], |row| {
                        row.get::<_, i64>(0)
                    })?,
                    0
                );
                defer_review(db, "fixture", &owner, "review-1", error.code())
            })
            .unwrap();
    }

    #[test]
    fn private_review_snapshot_allows_missing_tracked_and_scoped_ignored_inputs() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        fs::write(root.join(".gitignore"), "/.cortex-dev/\n*.log\n/next.txt\n").unwrap();
        fs::write(root.join("tracked.log"), "tracked").unwrap();
        git(root, &["add", "-f", "tracked.log"]);
        fs::write(root.join("next.txt"), "scoped").unwrap();
        store
            .write(|db| {
                for path in ["missing.log", "tracked.log", "next.txt"] {
                    event_tx(
                        db,
                        "fixture",
                        "NATIVE_PROJECT_WRITTEN",
                        json!({"path":path}),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        select_private_review(&store);
        let checkout = provision_review(&store, "fixture", &owner, "review-1", &trees).unwrap();
        assert!(!checkout.path().join("missing.log").exists());
        assert_eq!(
            fs::read(checkout.path().join("tracked.log")).unwrap(),
            b"tracked"
        );
        assert_eq!(
            fs::read(checkout.path().join("next.txt")).unwrap(),
            b"scoped"
        );
    }

    #[test]
    fn private_review_snapshot_pins_recorded_files_within_declared_scopes() {
        for changed in ["beta.txt", "alpha.txt"] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            let root = store.key().checkout_root().to_owned();
            fs::write(root.join("alpha.txt"), "reviewed work\n").unwrap();
            store
                .write(|db| {
                    event_tx(
                        db,
                        "fixture",
                        "ASSIGNMENT_WORKTREE_INTEGRATED",
                        json!({"assignment_ref":"a1","paths":["alpha.txt"]}),
                    )?;
                    Ok(())
                })
                .unwrap();
            select_private_review(&store);
            review::set_after_capture(move || {
                fs::write(root.join(changed), "concurrent edit\n").unwrap()
            });
            let result = provision_review(&store, "fixture", &owner, "review-1", &trees);
            if changed == "alpha.txt" {
                assert_eq!(result.unwrap_err().code(), "review_worktree_source_changed");
            } else {
                let private = result.unwrap();
                assert_eq!(
                    fs::read(private.path().join("beta.txt")).unwrap(),
                    b"base beta\n"
                );
            }
        }
    }

    #[test]
    fn private_review_snapshot_refuses_a_canonical_change_inside_the_reviewed_scope() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let root = store.key().checkout_root().to_owned();
        review::set_after_capture({
            let root = root.clone();
            move || fs::write(root.join("alpha.txt"), "peer rewrote the reviewed file\n").unwrap()
        });
        assert_eq!(
            provision_review(&store, "fixture", &owner, "review-1", &trees)
                .unwrap_err()
                .code(),
            "review_worktree_source_changed"
        );
        assert!(!store
            .read(|db| review_bound(db, "fixture", "review-1"))
            .unwrap());
    }

    #[test]
    fn private_review_can_defer_an_unsupported_index_before_provisioning() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let root = store.key().checkout_root();
        git(root, &["update-index", "--assume-unchanged", "alpha.txt"]);
        assert_eq!(
            provision_review(&store, "fixture", &owner, "review-1", &trees)
                .unwrap_err()
                .code(),
            "assignment_worktree_unsupported_patch"
        );
        assert_eq!(fs::read_dir(trees).unwrap().count(), 0);
        store
            .write(|db| {
                defer_review(
                    db,
                    "fixture",
                    &owner,
                    "review-1",
                    "assignment_worktree_unsupported_patch",
                )
            })
            .unwrap();
        assert!(!store
            .read(|db| review_selected(db, "fixture", "review-1"))
            .unwrap());
    }

    #[test]
    fn private_review_never_dispatches_a_witnessed_partial_copy() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        select_private_review(&store);
        let root = store.key().checkout_root();
        std::os::unix::fs::symlink("alpha.txt", root.join("untracked-link")).unwrap();
        assert!(provision_review(&store, "fixture", &owner, "review-1", &trees).is_err());
        assert!(!store
            .read(|db| review_bound(db, "fixture", "review-1"))
            .unwrap());
        assert!(
            super::super::resolve_for_assignment(&store, "fixture", &owner, Some("review-1"))
                .is_err()
        );
        store
            .write(|db| defer_review(db, "fixture", &owner, "review-1", "unsupported_input"))
            .unwrap();
        assert!(store
            .read(|db| db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='fixture'
              AND type='REVIEW_WORKTREE_RETAINED'
              AND json_extract(payload_json,'$.assignment_ref')='review-1')",
                    [],
                    |row| row.get::<_, bool>(0),
                )
                .map_err(Into::into))
            .unwrap());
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

    #[test]
    fn planning_checkout_conflict_keeps_both_versions_without_an_owner_question() {
        use crate::lifecycle::domain;

        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let target = store.key().checkout_root().join("alpha.txt");
        let baseline = "dirty first line\nunchanged 1\nunchanged 2\nunchanged 3\nlast line\n";
        fs::write(&target, baseline).unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json='[\"alpha.txt\"]' WHERE assignment_ref='a2'", [])?;
            for assignment in ["a1", "a2"] {
                event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED", json!({
                    "assignment_ref":assignment,"revision":1,"ordinary_isolation":true
                }))?;
            }
            Ok(())
        }).unwrap();
        let checkout = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        let prior = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
        let source = checkout.path().join("alpha.txt");
        let worker_version = baseline.replace("dirty first line", "worker change");
        let prior_version = baseline.replace("dirty first line", "previous worker change");
        fs::write(&source, &worker_version).unwrap();
        fs::write(prior.path().join("alpha.txt"), &prior_version).unwrap();
        settle(&store, "a1");
        settle(&store, "a2");
        integrate(&store, "fixture", &owner, "a2").unwrap();
        assert_eq!(
            integrate(&store, "fixture", &owner, "a1")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict",
        );
        assert!(store
            .read(|db| active_conflict(db, "fixture"))
            .unwrap()
            .is_some());

        let held = store
            .write(|db| {
                // a1's result stays accepted, and its transfer conflicts with a2's.
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='fixture'",
                    [],
                )?;
                event_tx(
                    db,
                    "fixture",
                    "NATIVE_DRIVER_STOPPED",
                    json!({"reason":"assignment_worktree_unsupported_patch"}),
                )?;
                hold_submission_tx(db, "fixture")
            })
            .unwrap();
        // The runtime keeps the conflicting copy separately and untouched and the plan
        // is judged at once: no owner question, no retry loop.
        assert!(held.is_none(), "{held:?}");
        store
            .read(|db| {
                assert_eq!(
                    domain::task_tx(db, "fixture")?.0,
                    crate::TaskState::Planning
                );
                assert!(!unsettled(db, "fixture")?);
                assert!(!pending_disposition(db, "fixture")?);
                assert!(!required_disposition(db, "fixture")?);
                let questions: i64 = db.query_row(
                    "SELECT count(*) FROM pending_questions WHERE task_id='fixture'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(questions, 0);
                let decided: String = db.query_row(
                    "SELECT json_extract(payload_json,'$.decision') FROM runtime_events
                     WHERE task_id='fixture' AND type='CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME'
                       AND json_extract(payload_json,'$.assignment_ref')='a1'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(decided, "preserve_separate");
                Ok(())
            })
            .unwrap();
        // Both versions survive: the worker's in its copy, the earlier one in the project.
        assert_eq!(fs::read_to_string(&source).unwrap(), worker_version);
        assert_eq!(fs::read_to_string(&target).unwrap(), prior_version);
        cleanup::reconcile(&store, Some(&trees)).unwrap();
        assert_eq!(fs::read_to_string(&source).unwrap(), worker_version);
    }

    #[test]
    fn unsettled_checkout_is_kept_by_the_runtime_before_repair_plan_and_sprint_revision_review() {
        use crate::lifecycle::{plan, sprint_impact};
        for (reason, sprint) in [
            ("assignment_worktree_unsupported_patch", false),
            ("native_continuation_unavailable", false),
            ("native_continuation_unavailable", true),
        ] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            let checkout = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
            fs::write(checkout.path().join("alpha.txt"), "preserve this work\n").unwrap();
            settle(&store, "a1");
            let proposal = json!({"tasks":[{"id":"repair","role":"backend-dev","objective":"Repair",
                "dependencies":[],"scope":["alpha.txt"],"model":"auto","delivers":["work"],"competencies":["backend"]}],
                "verification":[["git","diff","--check"]],"outcomes":[{"id":"work","statement":"The work is done"}]});
            let submit = |db: &Transaction<'_>, key: &str| {
                if sprint {
                    sprint_impact::submit_tx(
                        db,
                        "fixture",
                        "coordinator",
                        key,
                        &json!({"reason":"replan"}),
                        Some(sprint_impact::Checked {
                            revision_id: "sprint-revision".into(),
                            sprint_id: "sprint".into(),
                            base_graph_revision: "graph".into(),
                            changes: json!([]),
                            affected: vec![],
                            cancel: vec![],
                            context: json!([]),
                            review_projection: json!({}),
                            started_affected: vec![],
                            review_complexity: "normal".into(),
                        }),
                    )
                } else {
                    plan::accept_tx(db, "fixture", "coordinator", key, &proposal)
                }
            };
            let receipt = store
                .write(|db| {
                    // The copy holds an accepted result the runtime could not transfer.
                    db.execute(
                        "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='fixture'",
                        [],
                    )?;
                    db.execute(
                        "UPDATE runtime_nodes SET status='cancelled',result_json=NULL
                    WHERE task_id='fixture' AND assignment_ref IS NOT 'a1'",
                        [],
                    )?;
                    event_tx(
                        db,
                        "fixture",
                        "NATIVE_DRIVER_STOPPED",
                        json!({"reason":reason}),
                    )?;
                    submit(db, "proposal")
                })
                .unwrap();
            // The runtime kept the copy separately itself and judged the plan at once:
            // no refusal, no owner question.
            assert!(
                receipt["state"] == "PLAN_READY" || receipt["review"] == "scheduled",
                "{receipt}"
            );
            store.read(|db| {
                assert!(!unsettled(db, "fixture")?);
                let questions: i64 = db.query_row(
                    "SELECT count(*) FROM pending_questions WHERE task_id='fixture'", [], |row| row.get(0))?;
                assert_eq!(questions, 0);
                let decided: (String, String) = db.query_row(
                    "SELECT json_extract(payload_json,'$.decision'),json_extract(payload_json,'$.blocker')
                     FROM runtime_events WHERE task_id='fixture'
                       AND type='CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME'", [],
                    |row| Ok((row.get(0)?, row.get(1)?)))?;
                assert_eq!(decided, ("preserve_separate".to_owned(), reason.to_owned()));
                let summary = busy_transfer::planning_summary(db, "fixture")?;
                assert!(summary.iter().any(|entry| entry["assignment_ref"] == "a1"
                    && entry["status"] == "kept_separately"), "{summary:?}");
                Ok(())
            }).unwrap();
            assert_eq!(
                fs::read_to_string(checkout.path().join("alpha.txt")).unwrap(),
                "preserve this work\n"
            );
        }
    }

    #[test]
    fn checkout_recovery_integrates_compatible_old_result_and_retires_cancelled_checkout() {
        exercise_cancelled_checkout_recovery(false);
    }

    #[test]
    fn checkout_recovery_retires_cancelled_checkout_after_retry_cleared_link() {
        exercise_cancelled_checkout_recovery(true);
    }

    fn exercise_cancelled_checkout_recovery(detached: bool) {
        let fixture = Fixture::new();
        let (store, trees, old_owner) = setup(&fixture);
        let root = store.key().checkout_root();
        fs::write(root.join(".gitignore"), "private-output\n").unwrap();
        git(root, &["add", ".gitignore"]);
        git(root, &["commit", "-qm", "Ignore a local output"]);
        store
            .write(|db| {
                if detached {
                    event_tx(
                        db,
                        "fixture",
                        "ASSIGNMENT_CREATED",
                        json!({
                            "assignment_ref":"a2","node":"second","revision":1
                        }),
                    )?;
                }
                for assignment in ["a1", "a2"] {
                    event_tx(
                        db,
                        "fixture",
                        "ASSIGNMENT_WORKTREE_SELECTED",
                        json!({
                            "assignment_ref":assignment,"revision":1,"ordinary_isolation":true
                        }),
                    )?;
                }
                event_tx(
                    db,
                    "fixture",
                    "PLAN_ACCEPTED",
                    json!({"revision":1,"plan":{
                        "tasks":[{"id":"first","delivers":["out"]}],
                        "outcomes":[{"id":"out","statement":"Keep the completed alpha change"}],
                    }}),
                )?;
                Ok(())
            })
            .unwrap();
        let completed = provision(&store, "fixture", &old_owner, "a1", &trees).unwrap();
        let cancelled = provision(&store, "fixture", &old_owner, "a2", &trees).unwrap();
        fs::write(
            completed.path().join("alpha.txt"),
            "finished on revision one\n",
        )
        .unwrap();
        settle(&store, "a1");
        settle(&store, "a2");
        let owner = store.write(|db| {
            let result = json!({"report_ref":"retained_report"});
            db.execute("UPDATE runtime_nodes SET result_json=? WHERE assignment_ref='a1'", [result.to_string()])?;
            db.execute("UPDATE runtime_nodes SET status='cancelled',result_json=NULL WHERE assignment_ref='a2'", [])?;
            if detached {
                db.execute("UPDATE runtime_nodes SET assignment_ref=NULL WHERE assignment_ref='a2'", [])?;
                event_tx(db, "fixture", "ASSIGNMENT_RETRIED", json!({
                    "previous_assignment":"a2","node":"second","revision":1,"failure_class":"runtime_restart"
                }))?;
            }
            event_tx(db, "fixture", "WORKER_COMPLETED", json!({"assignment_ref":"a1","result":result}))?;
            event_tx(db, "fixture", "AUTOMATIC_CONTINUATION", json!({
                "revision":1,"strategy":"repair","reason":"assignment_worktree_unsupported_patch"
            }))?;
            db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'", [])?;
            db.execute("INSERT INTO runtime_nodes
                (task_id,revision,node_id,role,objective,scope_json,dependencies_json,stage,status)
                SELECT task_id,2,'land_completed',role,objective,scope_json,dependencies_json,stage,'pending'
                FROM runtime_nodes WHERE assignment_ref='a1'", [])?;
            event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2,"plan":{
                "tasks":[{"id":"land_completed","delivers":["out","more"]}],
                "outcomes":[{"id":"out","statement":"Keep the completed alpha change"}],
            }}))?;
            ownership::acquire_tx(db, "fixture", "next-owner", Some(old_owner.epoch))
        }).unwrap();
        store.write(|db| {
            assert!(needs_execution_recovery(db, "fixture", 2)?);
            if detached {
                db.execute_batch("SAVEPOINT detached_mismatch;")?;
                db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.node','unrelated')
                    WHERE task_id='fixture' AND type='ASSIGNMENT_RETRIED'", [])?;
                assert!(!needs_execution_recovery(db, "fixture", 2)?);
                assert!(!integration_candidates(db, "fixture")?.iter().any(|(assignment, _)| assignment == "a2"));
                db.execute_batch("ROLLBACK TO detached_mismatch; RELEASE detached_mismatch;")?;
            }
            Ok(())
        }).unwrap();
        assert!(store
            .read(|db| recovery::compatible_completed(db, "fixture", "a1"))
            .unwrap());
        store.write(|db| {
            for (status, dependency, scope) in [
                ("running", "[]", "[\"alpha.txt\"]"),
                ("completed", "[]", "[\"alpha.txt\"]"),
                ("pending", "[\"new_input\"]", "[\"alpha.txt\"]"),
                ("pending", "[]", "[\"alpha.txt\",\"beta.txt\"]"),
            ] {
                db.execute_batch("SAVEPOINT incompatible_checkout;")?;
                db.execute("UPDATE runtime_nodes SET status=?,dependencies_json=?,scope_json=?
                    WHERE task_id='fixture' AND revision=2 AND node_id='land_completed'",
                    (status, dependency, scope))?;
                assert!(!recovery::compatible_completed(db, "fixture", "a1")?,
                    "accepted old result with status={status}, dependencies={dependency}, scope={scope}");
                db.execute_batch("ROLLBACK TO incompatible_checkout; RELEASE incompatible_checkout;")?;
            }
            db.execute_batch("SAVEPOINT changed_goal;")?;
            event_tx(db, "fixture", "TASK_GOAL_CHANGED", json!({"revision":2}))?;
            assert!(!recovery::compatible_completed(db, "fixture", "a1")?);
            db.execute_batch("ROLLBACK TO changed_goal; RELEASE changed_goal;")?;
            Ok(())
        }).unwrap();
        let ignored = cancelled.path().join("private-output");
        fs::write(&ignored, "unsettled ignored output\n").unwrap();
        assert_eq!(
            recovery::retire_cancelled(&store, "fixture", &owner, "a2")
                .unwrap_err()
                .code(),
            "assignment_worktree_cancelled_changes",
        );
        assert!(ignored.exists());
        fs::remove_file(ignored).unwrap();
        TaskMachine::new(&store)
            .create("hold", "Other canonical writer", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='hold'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('hold',1,'hold-alpha','worker-backend-dev',
                'Hold alpha','[]','[\"alpha.txt\"]','execution','running','hold-alpha',NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('fixture',2,'independent','worker-backend-dev',
                'Check beta','[]','[\"beta.txt\"]','execution','pending',NULL,NULL)", [])?;
            Ok(())
        }).unwrap();
        assert_eq!(
            integrate_ready(&store, "fixture", &owner)
                .unwrap_err()
                .code(),
            "assignment_worktree_target_busy"
        );
        store
            .read(|db| {
                assert!(pending_dependencies(db, "fixture", 2, "land_completed")?);
                assert!(!pending_dependencies(db, "fixture", 2, "independent")?);
                Ok(())
            })
            .unwrap();
        let claims = crate::scheduler::claim_ready(
            &store,
            "fixture",
            &owner,
            "host",
            &policy::NativePolicy::default(),
        )
        .unwrap();
        assert_eq!(claims.len(), 1);
        store
            .write(|db| {
                let node: String = db.query_row(
                    "SELECT node_id FROM runtime_nodes WHERE assignment_ref=?",
                    [&claims[0]],
                    |row| row.get(0),
                )?;
                assert_eq!(node, "independent");
                db.execute(
                    "UPDATE runtime_nodes SET status='completed' WHERE assignment_ref='hold-alpha'",
                    [],
                )?;
                db.execute(
                    "UPDATE runtime_tasks SET state='RECOVERING' WHERE task_id='hold'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        integrate_ready(&store, "fixture", &owner).unwrap();
        integrate_ready(&store, "fixture", &owner).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "finished on revision one\n"
        );
        assert!(cancelled.path().is_dir());
        assert!(store.read(|db| require_integrated(db, "fixture")).is_ok());
        for kind in [
            "ASSIGNMENT_WORKTREE_INTEGRATED",
            "ASSIGNMENT_WORKTREE_RETIRED",
        ] {
            assert_eq!(
                store
                    .read(|db| Ok(db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type=?
                  AND json_extract(payload_json,'$.revision')=1",
                        [kind],
                        |row| row.get::<_, i64>(0),
                    )?))
                    .unwrap(),
                1
            );
        }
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

    #[test]
    fn sprint_review_resumes_retained_wait_with_one_slot_without_reclaiming() {
        use crate::ports::ProcessObservation;
        use crate::scheduler::{
            claim_ready_tx, reserve_tx, settle_tx, worker_capacity_available, Reservation,
            ReservationKind, SchedulingPolicy,
        };

        struct WorkspaceHost;
        impl SchedulingPolicy for WorkspaceHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }

            fn supports_review_worktrees(&self) -> bool {
                true
            }
        }

        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let (peer_owner, _) = sprint_pair(&store);
        let key = store.key().clone();
        let root = key.checkout_root();
        fs::write(root.join("alpha.txt"), "published sprint result\n").unwrap();
        let reservation = |db: &Transaction<'_>, task, assignment, attempt| {
            reserve_tx(
                db,
                &Reservation {
                    task,
                    connection: "engine",
                    assignment: Some(assignment),
                    attempt,
                    kind: ReservationKind::Worker,
                    connection_limit: 1,
                },
            )
        };
        let (waiting, previous, peer) = store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET status='completed',result_json='{}'
                        WHERE task_id='fixture' AND node_id='first'",
                    [],
                )?;
                db.execute(
                    "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='fixture'",
                    [],
                )?;
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('fixture',1,'review','worker-code-reviewer',
                 'Review completed work','[]','[]','review','pending',NULL,NULL)",
                    [],
                )?;
                event_tx(
                    db,
                    "fixture",
                    "NATIVE_PROJECT_WRITTEN",
                    json!({"path":"alpha.txt"}),
                )?;
                let previous = reservation(db, "fixture", "a1", "previous-attempt")?.unwrap();
                let peer = reservation(db, "peer", "peer-a", "peer-attempt")?.unwrap();
                let blocker = crate::scheduler::policy::review_writer_tx(db, "fixture")?.unwrap();
                assert_eq!(blocker["holder_task"], "peer");
                assert_eq!(blocker["holder_assignment"], "peer-a");
                let waiting = event_tx(db, "fixture", "NATIVE_WRITE_CONFLICT_WAITING", blocker)?;
                Ok((waiting, previous, peer))
            })
            .unwrap();
        drop(store);

        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let assignment = store
            .write(|db| {
                crate::ownership::check_tx(db, "fixture", &owner)?;
                crate::ownership::check_tx(db, "peer", &peer_owner)?;
                let blocker = crate::scheduler::policy::review_writer_tx(db, "fixture")?.unwrap();
                assert_eq!(blocker["holder_assignment"], "peer-a");
                assert_eq!(
                    db.query_row(
                        "SELECT id FROM runtime_events WHERE task_id='fixture'
                AND type='NATIVE_WRITE_CONFLICT_WAITING'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )?,
                    waiting
                );
                assert!(!worker_capacity_available(db, "fixture", "engine", 1)?);
                settle_tx(db, &previous, ProcessObservation::Unknown)?;
                assert!(!worker_capacity_available(db, "fixture", "engine", 1)?);
                assert!(settle_tx(
                    db,
                    &previous,
                    ProcessObservation::ConfirmedExited
                )?);
                assert!(worker_capacity_available(db, "fixture", "engine", 1)?);
                assert!(!worker_capacity_available(db, "peer", "engine", 1)?);
                let claims = claim_ready_tx(db, "fixture", &owner, "host", &WorkspaceHost)?;
                let [assignment] = claims.as_slice() else {
                    panic!("expected exactly one private review claim: {claims:?}");
                };
                assert!(review_selected(db, "fixture", assignment)?);
                Ok(assignment.clone())
            })
            .unwrap();
        let checkout = provision_review(&store, "fixture", &owner, &assignment, &trees).unwrap();
        assert_ne!(checkout.path(), root);
        let path = checkout.path().to_owned();
        let digest = store
            .write(|db| {
                assert!(reservation(db, "fixture", &assignment, "review-attempt")?.is_some());
                assert!(reservation(db, "fixture", &assignment, "duplicate")?.is_none());
                Ok(review_source_digest(db, "fixture", &assignment)?.unwrap())
            })
            .unwrap();
        drop(store);

        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let checkout =
            super::super::resolve_for_assignment(&store, "fixture", &owner, Some(&assignment))
                .unwrap();
        assert_eq!(checkout.path(), path);
        fs::write(root.join("alpha.txt"), "canonical peer edit\n").unwrap();
        assert_eq!(
            fs::read(path.join("alpha.txt")).unwrap(),
            b"published sprint result\n"
        );
        store
            .write(|db| {
                assert_eq!(
                    review_source_digest(db, "fixture", &assignment)?,
                    Some(digest)
                );
                assert!(claim_ready_tx(db, "fixture", &owner, "host", &WorkspaceHost)?.is_empty());
                let active = db
                    .prepare(
                        "SELECT task_id,assignment_ref,state FROM capacity_reservations
                WHERE state!='released' ORDER BY task_id",
                    )?
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(
                    active,
                    [
                        ("fixture".into(), assignment.clone(), "reserved".into()),
                        ("peer".into(), "peer-a".into(), "reserved".into()),
                    ]
                );
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
                AND type='ASSIGNMENT_CREATED'",
                        [],
                        |row| row.get::<_, i64>(0)
                    )?,
                    1
                );
                assert!(settle_tx(db, &peer, ProcessObservation::ConfirmedExited)?);
                Ok(())
            })
            .unwrap();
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
    fn sprint_queue_projection_names_the_peer_and_clears_on_a_new_claim() {
        let fixture = Fixture::new();
        let (store, _, _) = setup(&fixture);
        sprint_pair(&store);
        let root = store.key().checkout_root().to_str().unwrap();
        store.write(|db| {
            db.execute("INSERT INTO acp_host_sessions VALUES ('session-two',?,'peer','{}','{}','[]','now',NULL)", [root])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,scope_json='[\"**\"]' WHERE task_id='peer'", [])?;
            let mut conflict = crate::scheduler::policy::write_conflict(db, "peer")?.unwrap();
            assert_eq!(conflict["sprint_settlement"], true);
            // Earlier drivers stored the entire requesting scope with this notice.
            conflict["paths"] = json!(["a.rs", "b.rs"]);
            event_tx(db, "peer", "NATIVE_WRITE_CONFLICT_WAITING", conflict)?;
            let read = || crate::projections::task_detail(db, "project", root, "draft-two").map(|v| v.unwrap());
            let card = read()?;
            assert!(card.warnings.iter().any(|w| w == "waiting_for_sprint_turn"), "{card:?}");
            let wait = card.files_wait.unwrap();
            assert_eq!(wait.holder_task_id, "draft-one");
            assert!(wait.paths.is_empty());
            assert!(card.orchestration_waits.iter().any(|w| w.reason == "sprint_settlement"));
            event_tx(db, "peer", "ASSIGNMENT_CREATED", json!({"node":"independent"}))?;
            let card = read()?;
            assert!(card.files_wait.is_none());
            assert!(card.orchestration_waits.iter().all(|w| w.reason != "sprint_settlement"));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn sprint_dirty_worker_claims_in_parallel_and_integrates_in_batch_order() {
        struct TestHost;
        impl crate::scheduler::SchedulingPolicy for TestHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }

            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }

        for clean_cohort in [false, true] {
            let fixture = Fixture::new();
            let (store, _, first) = setup(&fixture);
            let (second, mut event) = sprint_pair(&store);
            let batch = event["batch_id"].as_str().unwrap().to_owned();
            if !clean_cohort {
                event["cohort"] = serde_json::Value::Null;
            }
            store
                .write(|db| {
                    for task in ["fixture", "peer"] {
                        event_tx(db, task, "SPRINT_PARALLEL_ADMITTED", event.clone())?;
                    }
                    db.execute(
                        "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,
                    scope_json='[\"new-file.txt\"]' WHERE task_id='peer'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();
            let worker =
                crate::scheduler::claim_ready(&store, "peer", &second, "test", &TestHost).unwrap();
            assert_eq!(worker.len(), 1);
            store.write(|db| {
                assert!(sprint::has_dirty_selection(db, "peer", &worker[0], &batch)?);
                assert_eq!(
                    sprint::require_ordinary_integration(db, "peer", &batch, &["alpha.txt".into()]).unwrap_err().code(),
                    "assignment_worktree_target_busy"
                );
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('fixture',1,'next','worker-backend-dev','Edit',
                     '[]','[\"new-file.txt\"]','execution','pending',NULL,NULL)",
                    [],
                )?;
                Ok(())
            }).unwrap();
            let preceding =
                crate::scheduler::claim_ready(&store, "fixture", &first, "test", &TestHost)
                    .unwrap();
            assert_eq!(preceding.len(), 1);
            assert!(!store
                .read(|db| selected(db, "fixture", &preceding[0]))
                .unwrap());
            store
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='fixture'",
                        [],
                    )?;
                    event_tx(
                        db,
                        "fixture",
                        "SPRINT_PARALLEL_WRITER_RELEASED",
                        json!({"batch_id":batch,"draft_id":"draft-one"}),
                    )?;
                    assert_eq!(
                        sprint::require_ordinary_integration(
                            db,
                            "peer",
                            &batch,
                            &["new-file.txt".into()]
                        )?,
                        ["fixture"]
                    );
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn dirty_sprint_promotes_android_paths_while_earlier_phone_writer_remains_live() {
        let fixture = Fixture::new();
        let (store, trees, android_owner) = setup(&fixture);
        let (phone_owner, mut batch) = sprint_pair(&store);
        let root = store.key().checkout_root();
        let old = "apps/cortex-workspace-slint-android/package/OldService.kt";
        let new = "apps/cortex-workspace-slint-android/package/NewService.kt";
        fs::create_dir_all(root.join(old).parent().unwrap()).unwrap();
        fs::write(root.join(old), "earlier service\n").unwrap();
        git(root, &["add", "--", old]);
        git(root, &["commit", "-qm", "Android base"]);
        batch["cohort"] = serde_json::Value::Null;
        batch["members"] = json!(["draft-two", "draft-one"]);
        store.write(|db| {
            for task in ["peer", "fixture"] {
                event_tx(db, task, "SPRINT_PARALLEL_ADMITTED", batch.clone())?;
            }
            db.execute("UPDATE runtime_nodes SET node_id='phone',scope_json=? WHERE assignment_ref='peer-a'",
                [json!([
                    "crates/workspace-slint-ui/ui/screens", "crates/workspace-slint-ui/ui/shell",
                    "crates/workspace-slint-ui/src", "crates/workspace-slint-ui/tests",
                    "crates/workspace-client-core", "apps/cortex-workspace-slint-desktop"
                ]).to_string()])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'settings','worker-backend-dev','Settings',
                ?,?,'execution','running','settings-a',NULL)",
                (json!(["phone"]).to_string(), json!(["crates/workspace-slint-ui/ui/screens/settings"]).to_string()))?;
            db.execute("UPDATE runtime_nodes SET scope_json=? WHERE assignment_ref='a1'",
                [json!(["apps/cortex-workspace-slint-android/package"]).to_string()])?;
            for (task, assignment) in [("fixture","a1"),("peer","settings-a")] {
                event_tx(db, task, "ASSIGNMENT_WORKTREE_SELECTED", json!({
                    "assignment_ref":assignment,"revision":1,"ordinary_isolation":true,"sprint_dirty_batch":"batch",
                }))?;
            }
            Ok(())
        }).unwrap();
        let settings = provision(&store, "peer", &phone_owner, "settings-a", &trees).unwrap();
        let android = provision(&store, "fixture", &android_owner, "a1", &trees).unwrap();
        fs::rename(android.path().join(old), android.path().join(new)).unwrap();
        settle(&store, "a1");
        // The earlier member's running command holds back only the paths its work can
        // affect; its overlapping unstarted node holds the new file, so the removal
        // (a file nobody holds) transfers now and the new file waits for that node.
        store.write(|db| {
            event_tx(db, "peer", "NATIVE_COMMAND_STARTED", json!({"ref":"opaque-command"}))?;
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'needs_android','worker-backend-dev','Overlapping work',
                ?,?,'execution','pending',NULL,NULL)", (json!(["phone"]).to_string(), json!([new]).to_string()))?;
            Ok(())
        }).unwrap();
        assert_eq!(
            integrate(&store, "fixture", &android_owner, "a1")
                .unwrap_err()
                .code(),
            "assignment_worktree_target_busy"
        );
        assert!(!root.join(old).exists());
        assert!(!root.join(new).exists());
        store
            .read(|db| {
                let partial: String = db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE task_id='fixture' AND type=?",
                    [PARTIALLY_INTEGRATED],
                    |row| row.get(0),
                )?;
                let partial: serde_json::Value = serde_json::from_str(&partial)?;
                assert_eq!(partial["removed_paths"], json!([old]));
                Ok(())
            })
            .unwrap();
        store
            .write(|db| {
                db.execute(
                    "DELETE FROM runtime_nodes WHERE task_id='peer' AND node_id='needs_android'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        // A commit to other files advances the branch tip during the overlap.
        // It does not touch the transferred paths, so the copy still integrates.
        fs::write(
            root.join("unrelated-head"),
            "changed branch tip during overlap\n",
        )
        .unwrap();
        git(root, &["add", "--", "unrelated-head"]);
        git(root, &["commit", "-qm", "Unwitnessed head advance"]);
        integrate(&store, "fixture", &android_owner, "a1").unwrap();
        assert!(root.join("unrelated-head").exists());
        assert!(!root.join(old).exists());
        assert_eq!(fs::read(root.join(new)).unwrap(), b"earlier service\n");
        assert!(settings.path().is_dir());
        store
            .read(|db| {
                assert_eq!(
                    db.query_row(
                        "SELECT status FROM runtime_nodes WHERE assignment_ref='peer-a'",
                        [],
                        |row| row.get::<_, String>(0)
                    )?,
                    "running"
                );
                assert!(!db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events
                WHERE task_id='peer' AND type='SPRINT_PARALLEL_WRITER_RELEASED')",
                    [],
                    |row| row.get::<_, bool>(0)
                )?);
                Ok(())
            })
            .unwrap();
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
    fn dirty_sprint_member_uses_recorded_shared_checkout_and_merges_after_canonical_finish() {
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
        let (second, mut event) = sprint_pair(&store);
        let root = store.key().checkout_root();
        let shared = checkout::plan(root, &trees, "project", "dirty-shared", "Sprint").unwrap();
        let witness = shared.provision(root).unwrap();
        let evidence = ".design-evidence/s18/emulator";
        let screenshot = format!("{evidence}/screenshot.png");
        let extra_screenshot = format!("{evidence}/confirmation.png");
        fs::write(
            shared.path.join(".gitignore"),
            "/.cortex-dev/\n/.design-evidence/\n",
        )
        .unwrap();
        git(&shared.path, &["add", "--", ".gitignore"]);
        git(
            &shared.path,
            &["commit", "-qm", "Ignore generated evidence"],
        );
        fs::create_dir_all(shared.path.join(evidence)).unwrap();
        fs::write(shared.path.join(&screenshot), b"\x89PNG\x00owner").unwrap();
        let plan = serde_json::to_string(&shared).unwrap();
        let witness = serde_json::to_string(&witness).unwrap();
        event["cohort"] = serde_json::Value::Null;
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
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,scope_json=?
                WHERE task_id='peer' AND node_id='write'", [json!(["alpha.txt", evidence]).to_string()])?;
            Ok(())
        }).unwrap();
        let initial = "first\nunchanged\nowner dirty line\nunchanged\nlast\n";
        let earlier = "FIRST\nunchanged\nowner dirty line\nunchanged\nlast\n";
        let incoming = "first\nunchanged\nowner dirty line\nunchanged\nLAST\n";
        fs::write(shared.path.join("alpha.txt"), initial).unwrap();
        fs::write(shared.path.join("beta.txt"), "staged owner text\n").unwrap();
        git(&shared.path, &["add", "--", "beta.txt"]);
        let staged = checkout::ordinary::index_digest(&shared.path, &["beta.txt".into()]).unwrap();
        let claims =
            crate::scheduler::claim_ready(&store, "peer", &second, "native", &TestHost).unwrap();
        let [assignment] = claims.as_slice() else {
            panic!("second sprint member must start early: {claims:?}")
        };
        assert!(eligible_target(&store, "peer", &second, assignment).unwrap());
        let b = provision(&store, "peer", &second, assignment, &trees).unwrap();
        assert_eq!(
            fs::read_to_string(b.path().join("alpha.txt")).unwrap(),
            initial
        );
        assert_eq!(
            fs::read_to_string(b.path().join("beta.txt")).unwrap(),
            "staged owner text\n"
        );
        fs::write(b.path().join("alpha.txt"), incoming).unwrap();
        assert_eq!(
            fs::read(b.path().join(&screenshot)).unwrap(),
            b"\x89PNG\x00owner"
        );
        fs::write(b.path().join(&screenshot), b"\x89PNG\x00new-1").unwrap();
        fs::write(b.path().join(&extra_screenshot), b"\x89PNG\x00new-2").unwrap();

        // Record an exact gateway write by the earlier canonical actor, then
        // advance the witnessed branch as an Automatic finish would.
        let writer = store
            .write(|db| {
                crate::channels::issue_tx(
                    db,
                    "fixture",
                    &first,
                    crate::channels::Principal::Worker { assignment: "a1" },
                )
            })
            .unwrap();
        fs::write(shared.path.join("alpha.txt"), earlier).unwrap();
        store.write(|db| {
            event_tx(db, "fixture", "NATIVE_PROJECT_WRITTEN", json!({
                "channel_id":writer.channel_id,"path":"alpha.txt","sha256":crate::digest(earlier.as_bytes()),
                "checkout":{"id":shared.id,"root":shared.path},"revision":1
            }))?;
            db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id='peer' AND assignment_ref=?",
                [assignment])?;
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                VALUES (?,'peer','dirty-attempt','worker-backend-dev','ready','terminated',1,'now','now')", [assignment])?;
            db.execute("INSERT INTO capacity_reservations VALUES
                ('dirty-attempt','peer','peer',?,'dirty-attempt','worker','released','now','now','process_exited')", [assignment])?;
            Ok(())
        }).unwrap();
        assert_eq!(
            integrate(&store, "peer", &second, assignment)
                .unwrap_err()
                .code(),
            "assignment_worktree_target_busy"
        );
        // Only alpha.txt, which the earlier member still writes, waits; the evidence
        // files nobody holds are already in the shared checkout.
        assert_eq!(
            fs::read(shared.path.join(&extra_screenshot)).unwrap(),
            b"\x89PNG\x00new-2"
        );
        assert_eq!(
            fs::read_to_string(shared.path.join("alpha.txt")).unwrap(),
            earlier
        );
        git(
            &shared.path,
            &[
                "commit",
                "-qm",
                "Earlier member",
                "--only",
                "--",
                "alpha.txt",
            ],
        );
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='fixture'",
                    [],
                )?;
                event_tx(
                    db,
                    "fixture",
                    "SPRINT_PARALLEL_WRITER_RELEASED",
                    json!({"batch_id":"batch","sprint_id":"sprint","draft_id":"draft-one"}),
                )?;
                Ok(())
            })
            .unwrap();
        integrate(&store, "peer", &second, assignment).unwrap();
        assert_eq!(
            fs::read_to_string(shared.path.join("alpha.txt")).unwrap(),
            "FIRST\nunchanged\nowner dirty line\nunchanged\nLAST\n"
        );
        assert_eq!(
            fs::read(shared.path.join(&screenshot)).unwrap(),
            b"\x89PNG\x00new-1"
        );
        assert_eq!(
            fs::read(shared.path.join(&extra_screenshot)).unwrap(),
            b"\x89PNG\x00new-2"
        );
        assert_eq!(
            checkout::ordinary::index_digest(&shared.path, &["beta.txt".into()]).unwrap(),
            staged
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "first\nunchanged\nunchanged\nunchanged\nlast\n"
        );
    }

    #[test]
    fn sprint_canonical_writer_allows_dirty_execution_before_its_release() {
        let fixture = Fixture::new();
        let (store, _, _) = setup(&fixture);
        sprint_pair(&store);
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json=? WHERE assignment_ref='a1'", [json!(["."]).to_string()])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE assignment_ref='peer-a'", [])?;
            assert!(matches!(sprint::admission(db, "peer", 1, "write")?,
                sprint::Admission::Dirty(Some(ref holder)) if holder == "fixture"));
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
    fn stale_incompatible_checkout_is_kept_separately_by_the_runtime_and_preserves_bytes() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let retained = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        fs::write(
            retained.path().join("alpha.txt"),
            "preserved earlier work\n",
        )
        .unwrap();
        settle(&store, "a1");
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'",
                    [],
                )?;
                for (node, scope) in [
                    ("independent", r#"["beta.txt"]"#),
                    ("overlapping", r#"["alpha.txt"]"#),
                ] {
                    db.execute(
                    "INSERT INTO runtime_nodes VALUES ('fixture',2,?,'worker-backend-dev','Work',
                    '[]',?,'execution','pending',NULL,NULL)",
                    (node, scope),
                )?;
                }
                Ok(())
            })
            .unwrap();
        // The runtime keeps the incompatible earlier copy separately and untouched and
        // continues: no owner question, and the overlapping work no longer waits on it.
        integrate_ready(&store, "fixture", &owner).unwrap();
        store
            .read(|db| {
                let questions: i64 = db.query_row(
                    "SELECT count(*) FROM pending_questions WHERE task_id='fixture'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(questions, 0);
                assert!(!pending_disposition(db, "fixture")?);
                assert!(!has_integration_candidates(db, "fixture")?);
                assert!(!pending_dependencies(db, "fixture", 2, "independent")?);
                assert!(!pending_dependencies(db, "fixture", 2, "overlapping")?);
                let (reason, decision): (String, String) = db.query_row(
                    "SELECT json_extract(r.payload_json,'$.reason'),json_extract(d.payload_json,'$.decision')
                     FROM runtime_events r JOIN runtime_events d ON d.task_id=r.task_id
                       AND d.type='CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME'
                       AND d.id=json_extract(r.payload_json,'$.decision_event')
                     WHERE r.task_id='fixture' AND r.type='ASSIGNMENT_WORKTREE_RETIRED'
                       AND json_extract(r.payload_json,'$.assignment_ref')='a1'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(reason, "runtime_retained_checkout");
                assert_eq!(decision, "preserve_separate");
                assert_eq!(
                    disposition::require_purge_safe(db, "fixture")
                        .unwrap_err()
                        .code(),
                    "assignment_worktree_retained_checkout"
                );
                require_integrated(db, "fixture")
            })
            .unwrap();
        // Nothing is discarded: the copy keeps its bytes and the project is untouched,
        // also after the cleanup pass.
        cleanup::reconcile(&store, Some(&trees)).unwrap();
        assert_eq!(
            fs::read(retained.path().join("alpha.txt")).unwrap(),
            b"preserved earlier work\n"
        );
        assert_eq!(
            fs::read(store.key().checkout_root().join("alpha.txt")).unwrap(),
            b"base alpha\n"
        );
    }

    #[test]
    fn dependency_checkpoint_rebinds_large_renamed_deleted_and_staged_files() {
        let fixture = Fixture::new();
        let (store, trees, old_owner) = setup(&fixture);
        let root = store.key().checkout_root();
        fs::create_dir(root.join("bulk")).unwrap();
        for index in 0..65 {
            fs::write(root.join(format!("bulk/chunk-{index}")), "base\n").unwrap();
        }
        git(root, &["add", "bulk"]);
        git(root, &["commit", "-qm", "Bulk input"]);
        let checkout = provision(&store, "fixture", &old_owner, "a1", &trees).unwrap();
        let tree = checkout.worktree.as_ref().unwrap();
        let legacy = store
            .read(|db| legacy_checkpoint_observation(db, "fixture", tree))
            .unwrap();
        assert!(store
            .read(|db| checkpoint_matches(db, "fixture", tree, &legacy))
            .unwrap());
        assert!(!store
            .read(|db| checkpoint_matches(db, "fixture", tree, &json!({"version":3})))
            .unwrap());

        git(checkout.path(), &["mv", "beta.txt", "renamed.txt"]);
        git(checkout.path(), &["rm", "bulk/chunk-0"]);
        for index in 1..65 {
            fs::write(
                checkout.path().join(format!("bulk/chunk-{index}")),
                "changed\n",
            )
            .unwrap();
        }
        let large = vec![b'x'; 4 * 1024 * 1024 + 1];
        fs::write(checkout.path().join("alpha.txt"), &large).unwrap();
        git(checkout.path(), &["add", "alpha.txt"]);
        let alpha = checkout.path().join("alpha.txt");
        fs::write(&alpha, [&large[..], b"unstaged"].concat()).unwrap();
        assert!(store
            .read(|db| checkpoint_available(db, "fixture", 1, "first", "a1", old_owner.epoch))
            .is_ok());
        settle(&store, "a1");
        let before = store.write(|db| {
            db.execute("UPDATE delegation_provisioning SET channel_id='old-channel' WHERE idempotency_key='a1'", [])?;
            db.execute("INSERT INTO trusted_channels VALUES
                ('old-channel','hash','fixture','old-thread',NULL,'worker','a1','attempt-a1',NULL,NULL,1,'now',NULL,'now')", [])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL
                WHERE task_id='fixture' AND node_id='first'", [])?;
            let observation = settled_checkpoint(
                db, "fixture", 1, "first", "a1", "attempt-a1", "old-channel", old_owner.epoch, None,
            )?;
            event_tx(db, "fixture", "WORKER_WAIT_CHANGED", json!({
                "wait_id":"parked","task_id":"fixture","kind":"dependency","status":"parked",
                "decision":"linked","revision":1,"node_id":"first","assignment_ref":"a1",
                "checkout_checkpoint":observation,"owner_epoch":old_owner.epoch,
            }))?;
            Ok(observation)
        }).unwrap();
        assert_eq!(before["version"], 2);
        assert_eq!(before["input_digest"].as_str().unwrap().len(), 64);
        let key = store.key().clone();
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        assert!(store
            .write(|db| checkpoint_claim_ready(db, "fixture", 1, "first"))
            .unwrap());
        // Moving only the staged version is drift even with identical working bytes.
        git(checkout.path(), &["add", "alpha.txt"]);
        assert!(!store
            .write(|db| checkpoint_claim_ready(db, "fixture", 1, "first"))
            .unwrap());
        fs::write(&alpha, &large).unwrap();
        git(checkout.path(), &["add", "alpha.txt"]);
        fs::write(&alpha, [&large[..], b"unstaged"].concat()).unwrap();
        assert!(store
            .write(|db| checkpoint_claim_ready(db, "fixture", 1, "first"))
            .unwrap());
        store
            .write(|db| {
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
                )?;
                require_launch(db, "fixture", &old_owner, "successor", Some(&tree.id))
            })
            .unwrap();
        assert_eq!(
            fs::read(store.key().checkout_root().join("alpha.txt")).unwrap(),
            b"base alpha\n"
        );
        assert!(!checkout.path().join("beta.txt").exists());
        assert!(!checkout.path().join("bulk/chunk-0").exists());
        assert!(checkout.path().join("renamed.txt").exists());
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
                None,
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
    fn assignment_transfer_rechecks_exact_exit_and_open_effect_evidence() {
        for case in [
            "missing_capacity",
            "ambiguous",
            "never_launched",
            "no_engine_process",
            "unknown_release",
            "wrong_assignment",
            "channel",
            "command",
            "confirmed",
        ] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            store
                .write(|db| {
                    db.execute("DELETE FROM runtime_nodes WHERE assignment_ref='a2'", [])?;
                    Ok(())
                })
                .unwrap();
            let checkout = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
            let source = checkout.path().join("alpha.txt");
            let target = store.key().checkout_root().join("alpha.txt");
            fs::write(&source, "worker result\n").unwrap();
            settle(&store, "a1");
            store.write(|db| {
                match case {
                    "missing_capacity" => { db.execute("DELETE FROM capacity_reservations WHERE assignment_ref='a1'", [])?; }
                    "ambiguous" => { db.execute("UPDATE capacity_reservations SET state='ambiguous',release_observation='termination_unconfirmed' WHERE assignment_ref='a1'", [])?; }
                    "never_launched" | "no_engine_process" => { db.execute("UPDATE capacity_reservations SET release_observation=? WHERE assignment_ref='a1'", [case])?; }
                    "unknown_release" => { db.execute("UPDATE capacity_reservations SET release_observation=NULL WHERE assignment_ref='a1'", [])?; }
                    "wrong_assignment" => { db.execute("UPDATE capacity_reservations SET assignment_ref='a2' WHERE assignment_ref='a1'", [])?; }
                    "channel" | "command" => {
                        db.execute("UPDATE delegation_provisioning SET channel_id='writer-channel' WHERE idempotency_key='a1'", [])?;
                        db.execute("INSERT INTO trusted_channels VALUES
                            ('writer-channel','hash','fixture','thread',NULL,'worker','a1','attempt-a1',NULL,NULL,1,'now',NULL,?)",
                            [if case == "channel" { None } else { Some("now") }])?;
                        if case == "command" {
                            event_tx(db, "fixture", "NATIVE_COMMAND_STARTED",
                                json!({"channel_id":"writer-channel","ref":"unsettled-fixture-command"}))?;
                        }
                    }
                    _ => {}
                }
                Ok(())
            }).unwrap();
            let observed = integrate(&store, "fixture", &owner, "a1");
            if case == "confirmed" {
                observed.unwrap();
                assert_eq!(fs::read(&target).unwrap(), b"worker result\n");
            } else {
                assert_eq!(
                    observed.unwrap_err().code(),
                    "assignment_worktree_not_settled",
                    "{case}"
                );
                assert_eq!(fs::read(&target).unwrap(), b"base alpha\n", "{case}");
            }
            assert_eq!(fs::read(&source).unwrap(), b"worker result\n");
        }
    }

    #[test]
    fn unwitnessed_provision_blocks_submission_without_trusting_the_existing_directory() {
        use crate::{lifecycle::domain, TaskState};
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        store.write(|db| {
            db.execute_batch("CREATE TRIGGER interrupt_witness BEFORE UPDATE OF witness_json ON assignment_worktrees
                BEGIN SELECT RAISE(ABORT,'interrupt witness'); END;")?;
            Ok(())
        }).unwrap();
        assert!(provision(&store, "fixture", &owner, "a1", &trees).is_err());
        let key = store.key().clone();
        let canonical = key.checkout_root().join("alpha.txt");
        let before = fs::read(&canonical).unwrap();
        assert!(fs::read_dir(&trees).unwrap().next().is_some());
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        for phase in [TaskState::Planning, TaskState::Reconciling] {
            store
                .write(|db| {
                    domain::state_tx(db, "fixture", TaskState::Recovering, None)?;
                    domain::state_tx(db, "fixture", phase, None)?;
                    let held = hold_submission_tx(db, "fixture")?.unwrap();
                    assert_eq!(
                        held["blocked_worktrees"][0]["checkout_state"],
                        "provisioning"
                    );
                    assert!(held["question_id"].is_null());
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(fs::read(canonical).unwrap(), before);
        store
            .read(|db| {
                assert!(resolve_on(store.key(), db, "fixture", &owner, "a1").is_err());
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
                 AND type='ASSIGNMENT_WORKTREE_PROVISIONING_UNCERTAIN'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )?,
                    1
                );
                assert!(require_integrated(db, "fixture").is_err());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn interrupted_apply_reconciles_exact_before_after_and_mixed_after_restart() {
        use std::os::unix::fs::MetadataExt;

        use crate::{
            channels::{self, Principal},
            lifecycle::question_routing,
            TaskState,
        };

        fn decide(
            db: &Transaction<'_>,
            owner: &ownership::OwnerEpoch,
            expected: &str,
            arguments: serde_json::Value,
        ) -> CoreResult<()> {
            let attempt = question_routing::begin(db, "fixture", owner)?.unwrap();
            assert_eq!(attempt.action, expected);
            assert_eq!(attempt.packet["kind"], "checkout_integration_uncertain");
            assert!(attempt.packet["facts"]["intent_event"].is_number());
            let channel = channels::issue_tx(
                db,
                "fixture",
                owner,
                Principal::TechnicalRecovery {
                    request: &attempt.key,
                    action: attempt.action,
                },
            )?;
            channels::bind_session_tx(db, &channel, "model-transfer-author")?;
            let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
            channels::record_technical_recovery_tx(db, &identity, &channel.channel_id, &arguments)?;
            channels::revoke_tx(db, &channel.channel_id)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&channel.channel_id],
            )?;
            question_routing::settle(
                db,
                "fixture",
                owner,
                &attempt.key,
                arguments["decision"].as_str().unwrap(),
            )
        }

        for (phase, outcome, replaced_owner) in [
            (TaskState::Executing, "before", false),
            (TaskState::Executing, "before", true),
            (TaskState::Executing, "after", false),
            (TaskState::Executing, "mixed", false),
            (TaskState::Planning, "before", true),
            (TaskState::Planning, "after", true),
            (TaskState::Planning, "mixed", true),
            (TaskState::Reconciling, "before", true),
            (TaskState::Reconciling, "after", true),
            (TaskState::Reconciling, "mixed", true),
        ] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            let key = store.key().clone();
            let root = key.checkout_root();
            let alpha = root.join("alpha.txt");
            let beta = root.join("beta.txt");
            fs::write(&alpha, "owner input\n").unwrap();
            store
                .write(|db| {
                    db.execute("DELETE FROM runtime_nodes WHERE assignment_ref='a2'", [])?;
                    db.execute(
                        "UPDATE runtime_nodes SET scope_json='[\"alpha.txt\",\"beta.txt\"]'
                    WHERE assignment_ref='a1'",
                        [],
                    )?;
                    event_tx(
                        db,
                        "fixture",
                        "ASSIGNMENT_WORKTREE_SELECTED",
                        json!({
                            "assignment_ref":"a1","revision":1,"ordinary_isolation":true,
                        }),
                    )?;
                    Ok(())
                })
                .unwrap();
            let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
            fs::write(source.path().join("alpha.txt"), "worker alpha\n").unwrap();
            fs::write(source.path().join("beta.txt"), "worker beta\n").unwrap();
            settle(&store, "a1");
            store
                .write(|db| {
                    // Interrupt only the transaction that certifies the real write.
                    db.execute_batch(
                        "CREATE TRIGGER interrupt_receipt BEFORE INSERT ON runtime_events
                    WHEN NEW.task_id='fixture' AND NEW.type='ASSIGNMENT_WORKTREE_INTEGRATED'
                    BEGIN SELECT RAISE(ABORT,'interrupted before receipt'); END;",
                    )?;
                    Ok(())
                })
                .unwrap();
            assert!(integrate(&store, "fixture", &owner, "a1").is_err());
            assert_eq!(fs::read(&alpha).unwrap(), b"worker alpha\n");
            assert_eq!(fs::read(&beta).unwrap(), b"worker beta\n");
            store
                .write(|db| {
                    db.execute_batch("DROP TRIGGER interrupt_receipt;")?;
                    if phase != TaskState::Executing {
                        crate::lifecycle::domain::state_tx(
                            db,
                            "fixture",
                            TaskState::Recovering,
                            None,
                        )?;
                    }
                    crate::lifecycle::domain::state_tx(db, "fixture", phase, None)?;
                    Ok(())
                })
                .unwrap();
            drop(store);

            if outcome != "after" {
                fs::write(&alpha, "owner input\n").unwrap();
            }
            if outcome == "before" {
                fs::write(&beta, "base beta\n").unwrap();
            }
            let original_inode = fs::metadata(&alpha).unwrap().ino();
            let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
            let owner = if replaced_owner {
                store
                    .write(|db| {
                        ownership::acquire_tx(db, "fixture", "replacement", Some(owner.epoch))
                    })
                    .unwrap()
            } else {
                owner
            };
            assert!(store
                .read(|db| has_integration_candidates(db, "fixture"))
                .unwrap());
            integrate_ready(&store, "fixture", &owner).unwrap();
            if outcome == "before" && phase != TaskState::Executing {
                integrate_ready(&store, "fixture", &owner).unwrap();
                assert_eq!(fs::read(&alpha).unwrap(), b"owner input\n");
                assert_eq!(fs::read(&beta).unwrap(), b"base beta\n");
                assert_eq!(
                    fs::read(source.path().join("alpha.txt")).unwrap(),
                    b"worker alpha\n"
                );
                // The transfer cannot apply over the restored owner input: the runtime
                // keeps the copy separately itself and the plan is not held for it.
                store
                    .write(|db| {
                        assert!(hold_submission_tx(db, "fixture")?.is_none());
                        assert_eq!(consultation::waiting(db, "fixture", 1)?, None);
                        let reason: String = db.query_row(
                            "SELECT json_extract(payload_json,'$.reason') FROM runtime_events
                             WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_RETIRED'
                               AND json_extract(payload_json,'$.assignment_ref')='a1'",
                            [],
                            |row| row.get(0),
                        )?;
                        assert_eq!(reason, consultation::RUNTIME_RETAINED);
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(
                    fs::read(source.path().join("beta.txt")).unwrap(),
                    b"worker beta\n"
                );
                continue;
            }
            if outcome == "mixed" {
                assert_eq!(fs::read(&alpha).unwrap(), b"owner input\n");
                assert_eq!(fs::read(&beta).unwrap(), b"worker beta\n");
                integrate_ready(&store, "fixture", &owner).unwrap();
                assert!(crate::scheduler::claim_ready(
                    &store,
                    "fixture",
                    &owner,
                    "host",
                    &crate::scheduler::policy::NativePolicy::default()
                )
                .unwrap()
                .is_empty());
                TaskMachine::new(&store)
                    .create("independent", "Independent integration", "owner")
                    .unwrap();
                store.read(|db| {
                    let root = root.to_str().unwrap();
                    assert!(pending_dependencies(db, "fixture", 1, "dependent")?);
                    assert!(integration_holder(db, root)?.is_none());
                    policy::require_ordinary_assignment_integration(db, "independent", root, &["gamma.txt".into()])?;
                    assert!(policy::require_ordinary_assignment_integration(db, "independent", root, &["alpha.txt".into()]).is_err());
                    let result: (String, i64, i64) = db.query_row("SELECT state,
                        (SELECT count(*) FROM pending_questions WHERE task_id='fixture' AND status='open'),
                        (SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_INTEGRATED')
                        FROM runtime_tasks WHERE task_id='fixture'", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                    assert_eq!(result, ("WAITING_USER".into(), 0, 0));
                    Ok(())
                }).unwrap();
                store.write(|db| {
                    decide(db, &owner, "retry", json!({
                        "decision":"retry","reason":"Observe both retained fingerprints again without replaying the transfer."
                    }))?;
                    assert_eq!(crate::lifecycle::domain::task_tx(db, "fixture")?.0, phase);
                    Ok(())
                }).unwrap();
                // The exact mixed state has not changed. Its bounded automatic
                // re-observation is spent; keep the transfer fenced until the owner acts.
                integrate_ready(&store, "fixture", &owner).unwrap();
                store.write(|db| {
                    decide(db, &owner, "ask_owner", json!({
                        "decision":"ask_owner","reason":"Only the owner can reconcile the mixed checkout.",
                        "question":{
                            "text":"Can you restore one complete checkout version?",
                            "description":"Compare `alpha.txt` and `beta.txt` with the retained checkout and restore a complete version before requesting a fresh read-only check.",
                            "options":[{"action":"recheck_checkout_integration","label":"Recheck the transfer"}],
                            "recommended":"recheck_checkout_integration"
                        }
                    }))
                }).unwrap();
                if phase == TaskState::Executing {
                    fs::write(&beta, "base beta\n").unwrap();
                } else {
                    fs::write(&alpha, "worker alpha\n").unwrap();
                }
                store.write(|db| {
                    let question: String = db.query_row(
                        "SELECT id FROM pending_questions WHERE task_id='fixture' AND status='open'",
                        [], |row| row.get(0),
                    )?;
                    assert!(crate::lifecycle::waits::answer_tx(
                        db, "fixture", &question, "Recheck the transfer", "text", None,
                    )?);
                    assert_eq!(crate::lifecycle::domain::task_tx(db, "fixture")?.0,
                        phase);
                    assert!(!crate::lifecycle::waits::answer_tx(
                        db, "fixture", &question, "Recheck the transfer", "text", None,
                    )?);
                    Ok(())
                }).unwrap();
                integrate_ready(&store, "fixture", &owner).unwrap();
                assert_eq!(fs::read(&alpha).unwrap(), b"worker alpha\n");
                assert_eq!(fs::read(&beta).unwrap(), b"worker beta\n");
                store
                    .read(|db| {
                        assert!(!has_integration_candidates(db, "fixture")?);
                        assert!(!pending_dependencies(db, "fixture", 1, "dependent")?);
                        Ok(())
                    })
                    .unwrap();
                continue;
            }

            assert_eq!(fs::read(&alpha).unwrap(), b"worker alpha\n");
            assert_eq!(fs::read(&beta).unwrap(), b"worker beta\n");
            if outcome == "after" {
                assert_eq!(fs::metadata(&alpha).unwrap().ino(), original_inode);
            }
            integrate_ready(&store, "fixture", &owner).unwrap();
            store
                .read(|db| {
                    assert!(!pending_dependencies(db, "fixture", 1, "dependent")?);
                    let receipts: (i64, i64) = db.query_row(
                        "SELECT
                    count(*) FILTER (WHERE type='ASSIGNMENT_WORKTREE_INTEGRATING'),
                    count(*) FILTER (WHERE type='ASSIGNMENT_WORKTREE_INTEGRATED')
                    FROM runtime_events WHERE task_id='fixture'",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?;
                    assert_eq!(receipts, if outcome == "before" { (2, 1) } else { (1, 1) });
                    Ok(())
                })
                .unwrap();
        }
    }

    #[test]
    fn ordinary_assignment_transfers_rename_and_tombstones_with_exact_target_cas() {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        let binary = [0, 0x80, 0xff, 42];
        fs::write(root.join("binary.dat"), [0, 1, 2, 3]).unwrap();
        fs::write(root.join("empty.txt"), "").unwrap();
        git(root, &["add", "--", "binary.dat", "empty.txt"]);
        git(root, &["commit", "-qm", "add removal fixtures"]);
        fs::write(root.join("binary.dat"), binary).unwrap();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET scope_json=? WHERE assignment_ref='a1'",
                    [json!([
                        "alpha.txt",
                        "binary.dat",
                        "empty.txt",
                        "moved/**",
                        "tools/**"
                    ])
                    .to_string()],
                )?;
                event_tx(
                    db,
                    "fixture",
                    "ASSIGNMENT_WORKTREE_SELECTED",
                    json!({
                        "assignment_ref":"a1","revision":1,"ordinary_isolation":true
                    }),
                )?;
                Ok(())
            })
            .unwrap();
        let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        fs::create_dir(source.path().join("moved")).unwrap();
        fs::rename(
            source.path().join("alpha.txt"),
            source.path().join("moved/alpha.txt"),
        )
        .unwrap();
        fs::remove_file(source.path().join("binary.dat")).unwrap();
        fs::remove_file(source.path().join("empty.txt")).unwrap();
        fs::create_dir(source.path().join("tools")).unwrap();
        for index in 0..75 {
            fs::write(
                source.path().join(format!("moved/generated-{index}.txt")),
                index.to_string(),
            )
            .unwrap();
        }
        let script = source.path().join("tools/android");
        fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o744)).unwrap();
        settle(&store, "a1");
        let index = ordinary::index_digest(
            root,
            &["alpha.txt".into(), "binary.dat".into(), "empty.txt".into()],
        )
        .unwrap();
        let original = fs::read(root.join("alpha.txt")).unwrap();
        fs::write(root.join("alpha.txt"), "owner's edit\n").unwrap();
        assert_eq!(
            integrate(&store, "fixture", &owner, "a1")
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict"
        );
        assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"owner's edit\n");
        assert_eq!(fs::read(root.join("binary.dat")).unwrap(), binary);
        assert!(root.join("empty.txt").exists());
        assert!(!root.join("moved/alpha.txt").exists());
        assert!(!root.join("tools/android").exists());
        assert!(!source.path().join("alpha.txt").exists());
        assert_eq!(
            fs::read(source.path().join("moved/alpha.txt")).unwrap(),
            original
        );
        store
            .read(|db| {
                let conflict: String = db.query_row(
                    "SELECT payload_json FROM runtime_events
                WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_REMOVAL_CONFLICT'",
                    [],
                    |row| row.get(0),
                )?;
                let payload: serde_json::Value = serde_json::from_str(&conflict)?;
                assert_eq!(payload["path"], "alpha.txt");
                assert!(payload["proposed"].is_null());
                Ok(())
            })
            .unwrap();
        fs::write(root.join("alpha.txt"), &original).unwrap();
        integrate(&store, "fixture", &owner, "a1").unwrap();
        for path in ["alpha.txt", "binary.dat", "empty.txt"] {
            assert!(!root.join(path).exists(), "{path}");
        }
        assert_eq!(fs::read(root.join("moved/alpha.txt")).unwrap(), original);
        for index in 0..75 {
            assert_eq!(
                fs::read_to_string(root.join(format!("moved/generated-{index}.txt"))).unwrap(),
                index.to_string()
            );
        }
        assert_eq!(
            fs::read(root.join("tools/android")).unwrap(),
            b"#!/bin/sh\nexit 0\n"
        );
        assert_ne!(
            fs::metadata(root.join("tools/android"))
                .unwrap()
                .permissions()
                .mode()
                & 0o100,
            0
        );
        assert_eq!(
            ordinary::index_digest(
                root,
                &["alpha.txt".into(), "binary.dat".into(), "empty.txt".into()]
            )
            .unwrap(),
            index
        );
        store
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT payload_json FROM runtime_events
                WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_INTEGRATED'",
                    [],
                    |row| row.get(0),
                )?;
                let payload: serde_json::Value = serde_json::from_str(&raw)?;
                assert_eq!(
                    payload["removed_paths"],
                    json!(["alpha.txt", "binary.dat", "empty.txt"])
                );
                assert_eq!(
                    payload["target_fingerprints"]["alpha.txt"],
                    serde_json::Value::Null
                );
                assert!(payload["path_hashes"].get("alpha.txt").is_none());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn ordinary_assignment_worktrees_merge_dirty_base_and_retain_conflict_inputs() {
        for overlap in [false, true] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            let root = store.key().checkout_root();
            let baseline = "dirty first line\nunchanged 1\nunchanged 2\nunchanged 3\nlast line\n";
            fs::write(root.join("alpha.txt"), baseline).unwrap();
            store.write(|db| {
                db.execute("UPDATE runtime_nodes SET scope_json='[\"alpha.txt\"]' WHERE assignment_ref='a2'", [])?;
                for assignment in ["a1", "a2"] {
                    event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED", json!({
                        "assignment_ref":assignment,"revision":1,"ordinary_isolation":true
                    }))?;
                }
                Ok(())
            }).unwrap();
            let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
            let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
            let first = baseline.replace("dirty first line", "first worker");
            let second = if overlap {
                baseline.replace("dirty first line", "second worker")
            } else {
                baseline.replace("last line", "second worker")
            };
            fs::write(a.path().join("alpha.txt"), &first).unwrap();
            fs::write(b.path().join("alpha.txt"), &second).unwrap();
            settle(&store, "a1");
            settle(&store, "a2");
            // An unlogged intervening version cannot create a resolution task.
            fs::write(root.join("alpha.txt"), "unwitnessed edit\n").unwrap();
            assert_eq!(
                integrate(&store, "fixture", &owner, "a1")
                    .unwrap_err()
                    .code(),
                "assignment_worktree_conflict"
            );
            assert!(store
                .read(|db| active_conflict(db, "fixture"))
                .unwrap()
                .is_none());
            fs::write(root.join("alpha.txt"), baseline).unwrap();
            integrate(&store, "fixture", &owner, "a1").unwrap();
            let result = integrate(&store, "fixture", &owner, "a2");
            if overlap {
                assert_eq!(result.unwrap_err().code(), "assignment_worktree_conflict");
                let conflict = store
                    .read(|db| active_conflict(db, "fixture"))
                    .unwrap()
                    .unwrap();
                for (side, expected) in [
                    ("base", baseline),
                    ("target", first.as_str()),
                    ("source", second.as_str()),
                ] {
                    let page = store
                        .read(|db| {
                            read_conflict(
                                &store,
                                db,
                                "fixture",
                                conflict["conflict_id"].as_str().unwrap(),
                                "alpha.txt",
                                side,
                                0,
                                6000,
                            )
                        })
                        .unwrap();
                    assert_eq!(page["content"], expected);
                }
                let changed = "unexpected target after conflict\n";
                fs::write(root.join("alpha.txt"), changed).unwrap();
                assert_eq!(
                    store
                        .read(|db| read_conflict(
                            &store,
                            db,
                            "fixture",
                            conflict["conflict_id"].as_str().unwrap(),
                            "alpha.txt",
                            "target",
                            0,
                            6000,
                        ))
                        .unwrap_err()
                        .code(),
                    "assignment_worktree_conflict_changed"
                );
            } else {
                result.unwrap();
                assert_eq!(
                    fs::read_to_string(root.join("alpha.txt")).unwrap(),
                    first.replace("last line", "second worker")
                );
                assert!(checkout::integration::clean_target_index(root).unwrap());
            }
        }
    }

    #[test]
    fn four_workspace_tasks_merge_one_file_and_preserve_an_overlapping_proposal() {
        struct TestHost;
        impl crate::scheduler::SchedulingPolicy for TestHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }
            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }
        let base = (0..60)
            .map(|i| format!("line {i:02}\n"))
            .collect::<String>();
        for overlap in [false, true] {
            let fixture = Fixture::new();
            let (store, trees, _) = setup(&fixture);
            let root = store.key().checkout_root();
            let path = "four-way.txt";
            fs::write(root.join(path), &base).unwrap();
            git(root, &["add", path]);
            git(root, &["commit", "-qm", "Common base"]);
            fs::write(root.join("beta.txt"), "owner staging\n").unwrap();
            git(root, &["add", "beta.txt"]);
            let index = std::process::Command::new("git")
                .current_dir(root)
                .args(["ls-files", "--stage"])
                .output()
                .unwrap()
                .stdout;
            store.write(|db| {
                db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='fixture'", [])?;
                db.execute("DELETE FROM runtime_nodes WHERE task_id='fixture'", [])?;
                db.execute("INSERT INTO runtime_nodes VALUES
                    ('fixture',1,'review','worker-code-reviewer','Review','[]','[]','review','running','four-guard',NULL)", [])?;
                event_tx(db, "fixture", "REVIEW_STARTED", json!({
                    "assignment_ref":"four-guard","binding":"checkout"
                }))?;
                Ok(())
            }).unwrap();
            let mut workers: Vec<(
                String,
                ownership::OwnerEpoch,
                String,
                crate::workspace::worktrees::ExecutionCheckout,
                usize,
                String,
            )> = Vec::new();
            for worker in 0..4 {
                let task = format!("editor-{worker}");
                let owner = TaskMachine::new(&store)
                    .create(&task, "Edit one block", "owner")
                    .unwrap();
                store.write(|db| {
                    db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [&task])?;
                    db.execute("INSERT INTO runtime_nodes VALUES
                        (?,1,'edit','worker-backend-dev','Edit one block','[]',?,'execution','pending',NULL,NULL)",
                        (&task, json!([path]).to_string()))?;
                    Ok(())
                }).unwrap();
                let claims =
                    crate::scheduler::claim_ready(&store, &task, &owner, "host", &TestHost)
                        .unwrap();
                let [assignment] = claims.as_slice() else {
                    panic!("{task} claims: {claims:?}")
                };
                let source = provision(&store, &task, &owner, assignment, &trees).unwrap();
                assert_ne!(source.path(), root);
                assert!(workers
                    .iter()
                    .all(|(_, _, _, prior, _, _)| prior.path() != source.path()));
                assert_eq!(fs::read_to_string(source.path().join(path)).unwrap(), base);
                let block = if overlap && worker == 3 {
                    2
                } else {
                    2 + worker * 15
                };
                let proposed =
                    base.replace(&format!("line {block:02}"), &format!("edit from {worker}"));
                fs::write(source.path().join(path), &proposed).unwrap();
                workers.push((task, owner, assignment.clone(), source, block, proposed));
            }
            assert_eq!(fs::read_to_string(root.join(path)).unwrap(), base);
            store
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='fixture'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();
            let mut expected = base.clone();
            for (worker, (task, owner, assignment, source, block, proposed)) in
                workers.iter().enumerate()
            {
                let attempt = format!("attempt-{assignment}");
                store.write(|db| {
                    db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id=? AND assignment_ref=?", (task,assignment))?;
                    db.execute("INSERT INTO delegation_provisioning
                       (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                       VALUES (?,?,?,'worker-backend-dev','ready','terminated',1,'now','now')",(assignment,task,&attempt))?;
                    db.execute("INSERT INTO capacity_reservations VALUES
                       (?,?,?,?,?,'worker','released','now','now','process_exited')", (&attempt,task,task,assignment,&attempt))?;
                    Ok(())
                }).unwrap();
                let run = integrate(&store, task, owner, assignment);
                if overlap && worker == 3 {
                    assert_eq!(run.unwrap_err().code(), "assignment_worktree_conflict");
                    store
                        .read(|db| {
                            let conflict = active_conflict(db, task)?.unwrap();
                            let version = &conflict["files"][0];
                            assert_eq!(version["base_sha256"], crate::digest(base.as_bytes()));
                            assert_eq!(
                                version["target_sha256"],
                                crate::digest(expected.as_bytes())
                            );
                            assert_eq!(
                                version["source_sha256"],
                                crate::digest(proposed.as_bytes())
                            );
                            assert_eq!(version["path"], path);
                            Ok(())
                        })
                        .unwrap();
                } else {
                    run.unwrap();
                    expected = expected
                        .replace(&format!("line {block:02}"), &format!("edit from {worker}"));
                    store
                        .read(|db| {
                            let raw: String = db.query_row(
                                "SELECT payload_json FROM runtime_events
                            WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_INTEGRATED'",
                                [task],
                                |row| row.get(0),
                            )?;
                            let record: serde_json::Value = serde_json::from_str(&raw)?;
                            assert_eq!(record["paths"], json!([path]));
                            assert_eq!(record["three_way"], worker != 0);
                            assert_eq!(
                                record["path_hashes"][path],
                                crate::digest(expected.as_bytes())
                            );
                            Ok(())
                        })
                        .unwrap();
                    store
                        .write(|db| {
                            db.execute(
                                "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id=?",
                                [task],
                            )?;
                            Ok(())
                        })
                        .unwrap();
                }
                assert_eq!(fs::read_to_string(root.join(path)).unwrap(), expected);
                assert_eq!(
                    fs::read_to_string(source.path().join(path)).unwrap(),
                    *proposed
                );
                assert_eq!(
                    std::process::Command::new("git")
                        .current_dir(root)
                        .args(["ls-files", "--stage"])
                        .output()
                        .unwrap()
                        .stdout,
                    index
                );
            }
        }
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
        exercise_shared_assignment_conflict(false);
    }

    #[test]
    fn ordinary_assignment_conflict_uses_settled_resolver_after_owner_replacement() {
        exercise_shared_assignment_conflict(true);
    }

    fn exercise_shared_assignment_conflict(ordinary: bool) {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        let base = if ordinary {
            "owner's dirty alpha\n"
        } else {
            "base alpha\n"
        };
        if ordinary {
            fs::write(root.join("alpha.txt"), base).unwrap();
        }
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET scope_json='[\"alpha.txt\",\"beta.txt\"]' WHERE assignment_ref='a2'", [])?;
            if ordinary {
                for assignment in ["a1", "a2"] {
                    event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED", json!({
                        "assignment_ref":assignment,"revision":1,"ordinary_isolation":true
                    }))?;
                }
            }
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
            ("base", base),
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
        assert!(!b.path().exists(), "the integrated copy is removed");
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
    fn ordinary_writer_starts_during_full_review_with_visible_dirty_inputs() {
        struct WorkspaceHost;
        impl crate::scheduler::SchedulingPolicy for WorkspaceHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }

            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }

        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root();
        let exact = "packages/workspace-ui/test/first-use.test.tsx";
        let input = "packages/workspace-ui/src/session.tsx";
        let new = "packages/workspace-ui/extra/new.ts";
        for (path, text) in [(exact, "test from HEAD\n"), (input, "session from HEAD\n")] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), text).unwrap();
        }
        git(root, &["add", "--", exact, input]);
        git(root, &["commit", "-qm", "Fixture product"]);
        fs::write(root.join(exact), "owner's unstaged test\n").unwrap();
        fs::write(root.join(input), "owner's staged session\n").unwrap();
        git(root, &["add", "--", input]);
        fs::write(root.join(input), "owner's current session\n").unwrap();
        fs::write(root.join("owner-notes.txt"), "owner's untracked data\n").unwrap();
        fs::create_dir(root.join(".dirty-inputs")).unwrap();
        for number in 0..92 {
            fs::write(
                root.join(format!(".dirty-inputs/{number}")),
                number.to_string(),
            )
            .unwrap();
        }
        let large_input = vec![0xA5; 5 * 1024 * 1024];
        for number in 0..4 {
            fs::write(
                root.join(format!(".dirty-inputs/large-{number}")),
                &large_input,
            )
            .unwrap();
        }

        TaskMachine::new(&store)
            .create("holder", "Independent checkout review", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,scope_json=?
                WHERE task_id='fixture' AND node_id='first'", [json!(["packages/workspace-ui/test/**"]).to_string()])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,scope_json=?
                WHERE task_id='fixture' AND node_id='second'",
                [json!(["packages/workspace-ui/extra/*.ts"]).to_string()])?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='holder'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('holder',1,'review','worker-code-reviewer','Review','[]','[]','review','running','review-live',NULL)", [])?;
            event_tx(db, "holder", "REVIEW_STARTED",
                json!({"assignment_ref":"review-live","binding":"checkout","reason":"turn_outcome_unknown"}))?;
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTION_DEFERRED",
                json!({"assignment_ref":"old-measured-selection","node":"first","revision":1,
                    "reason":"assignment_worktree_conflict"}))?;
            let transient = event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTION_DEFERRED",
                json!({"assignment_ref":"old-ordinary-selection","node":"second","revision":1,
                    "reason":"assignment_worktree_target_busy","ordinary_isolation":true}))?;
            db.execute("UPDATE runtime_events SET created_at='2001-01-01T00:00:00Z' WHERE id=?", [transient])?;
            assert!(observed_checkout_cost(db)?.is_none());
            Ok(())
        }).unwrap();

        let claims =
            crate::scheduler::claim_ready(&store, "fixture", &owner, "host", &WorkspaceHost)
                .unwrap();
        let [first, second] = claims.as_slice() else {
            panic!("both isolated writers were expected: {claims:?}")
        };
        for assignment in [first, second] {
            assert!(eligible_target(&store, "fixture", &owner, assignment).unwrap());
        }
        let a = provision(&store, "fixture", &owner, first, &trees).unwrap();
        let b = provision(&store, "fixture", &owner, second, &trees).unwrap();
        let a_id = a.worktree.as_ref().unwrap().id.as_str();
        let canonical = root.to_str().unwrap();
        store.write(|db| {
            db.execute("UPDATE assignment_worktrees SET state='integrating'
                WHERE task_id='fixture' AND assignment_ref=?", [first])?;
            assert_eq!(integration_overlaps(db, canonical, |_| false)?.as_deref(), Some("fixture"));
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_INTEGRATING", json!({
                "revision":1,"checkout_id":a_id,"assignment_ref":first,
                "target_root_sha256":crate::digest(canonical.as_bytes()),"effect_paths":[exact],
            }))?;
            assert!(integration_overlaps(db, canonical, |path| path == root.join(input))?.is_none());
            assert_eq!(integration_overlaps(db, canonical, |path| path == root.join(exact))?.as_deref(), Some("fixture"));
            db.execute("UPDATE assignment_worktrees SET state='bound'
                WHERE task_id='fixture' AND assignment_ref=?", [first])?;
            Ok(())
        }).unwrap();
        let private: (String, String) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT path,retained_text FROM assignment_worktree_baseline_files
                    WHERE task_id='fixture' AND checkout_id=? AND verified=1 AND retained_text IS NOT NULL",
                    [a_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            private,
            (exact.to_owned(), "owner's unstaged test\n".to_owned())
        );
        for worktree in [&a, &b] {
            assert_eq!(
                fs::read(worktree.path().join(".dirty-inputs/91")).unwrap(),
                b"91"
            );
            assert_eq!(
                fs::read(worktree.path().join(".dirty-inputs/large-3")).unwrap(),
                large_input
            );
            assert_eq!(
                fs::read_to_string(worktree.path().join(input)).unwrap(),
                "owner's current session\n"
            );
            assert_eq!(
                fs::read_to_string(worktree.path().join("owner-notes.txt")).unwrap(),
                "owner's untracked data\n"
            );
        }
        assert_eq!(
            fs::read_to_string(a.path().join(exact)).unwrap(),
            "owner's unstaged test\n"
        );
        fs::write(
            a.path().join(exact),
            "owner's unstaged test\nworker's new assertion\n",
        )
        .unwrap();
        fs::create_dir_all(b.path().join(new).parent().unwrap()).unwrap();
        fs::write(b.path().join(new), "export const test = true;\n").unwrap();
        settle(&store, first);
        settle(&store, second);
        for assignment in [first, second] {
            assert_eq!(
                integrate(&store, "fixture", &owner, assignment)
                    .unwrap_err()
                    .code(),
                "assignment_worktree_target_busy"
            );
        }
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='holder'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        TaskMachine::new(&store)
            .create("disjoint-writer", "Edit the unrelated session", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='disjoint-writer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('disjoint-writer',1,'work','worker-coder','Write',?,'[]','execution','running','disjoint-live',NULL)",
                [json!([input]).to_string()])?;
            Ok(())
        }).unwrap();
        let original_branch = checkout::ordinary::documented_ref(root).unwrap();
        git(root, &["switch", "-qc", "unexpected-destination"]);
        assert_eq!(
            integrate(&store, "fixture", &owner, first)
                .unwrap_err()
                .code(),
            "assignment_worktree_conflict"
        );
        git(
            root,
            &[
                "switch",
                "-q",
                original_branch.strip_prefix("refs/heads/").unwrap(),
            ],
        );
        let staged = checkout::ordinary::index_digest(root, &[input.into()]).unwrap();
        integrate_ready(&store, "fixture", &owner).unwrap();
        assert_eq!(
            fs::read_to_string(root.join(exact)).unwrap(),
            "owner's unstaged test\nworker's new assertion\n"
        );
        assert_eq!(
            fs::read_to_string(root.join(new)).unwrap(),
            "export const test = true;\n"
        );
        assert_eq!(
            fs::read_to_string(root.join(input)).unwrap(),
            "owner's current session\n"
        );
        assert_eq!(
            checkout::ordinary::index_digest(root, &[input.into()]).unwrap(),
            staged
        );
    }

    #[test]
    fn composer_wildcards_can_isolate_behind_review_or_verification_without_widening_writes() {
        struct WorkspaceHost;
        impl crate::scheduler::SchedulingPolicy for WorkspaceHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }
            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }

        for hold in ["REVIEWING", "VERIFYING"] {
            let fixture = Fixture::new();
            let (store, trees, owner) = setup(&fixture);
            let root = store.key().checkout_root();
            let scope = json!([
                "packages/workspace-ui/src/composer.tsx",
                "packages/workspace-ui/src/markdown-field.tsx",
                "packages/workspace-ui/src/workspace.css",
                "packages/workspace-ui/src/kit.tsx",
                "packages/workspace-ui/src/frame.tsx",
                "packages/workspace-ui/test/**",
                "docs/cortex-workspace/**"
            ]);
            let test = "packages/workspace-ui/test/shared/composer.test.tsx";
            let peer = "packages/workspace-ui/src/outside.tsx";
            for path in [test, peer] {
                fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                fs::write(root.join(path), "owner version\n").unwrap();
            }
            TaskMachine::new(&store)
                .create("hold", "Canonical check", "owner")
                .unwrap();
            store.write(|db| {
                db.execute("DELETE FROM runtime_nodes WHERE task_id='fixture' AND node_id!='first'", [])?;
                db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,scope_json=?
                    WHERE task_id='fixture'", [scope.to_string()])?;
                db.execute("UPDATE runtime_tasks SET state=?,revision=1 WHERE task_id='hold'", [hold])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('hold',1,'review','worker-code-reviewer',
                    'Canonical check','[]','[]','review','running','hold-review',NULL)", [])?;
                event_tx(db, "hold", "REVIEW_STARTED",
                    json!({"assignment_ref":"hold-review","binding":"checkout"}))?;
                assert_eq!(crate::scheduler::policy::write_conflict_tx(db, "fixture")?.unwrap()["holder_task"], "hold");
                Ok(())
            }).unwrap();
            let claims =
                crate::scheduler::claim_ready(&store, "fixture", &owner, "host", &WorkspaceHost)
                    .unwrap();
            let [assignment] = claims.as_slice() else {
                panic!("{hold}: expected one isolated claim, got {claims:?}");
            };
            assert!(store
                .read(|db| selected(db, "fixture", assignment))
                .unwrap());
            let isolated = provision(&store, "fixture", &owner, assignment, &trees).unwrap();
            assert_eq!(
                fs::read_to_string(isolated.path().join(peer)).unwrap(),
                "owner version\n"
            );
            fs::write(isolated.path().join(test), "matching glob change\n").unwrap();
            fs::write(isolated.path().join(peer), "outside glob\n").unwrap();
            settle(&store, assignment);
            assert_eq!(
                integrate(&store, "fixture", &owner, assignment)
                    .unwrap_err()
                    .code(),
                "assignment_worktree_outside_scope",
                "{hold}"
            );
            fs::write(isolated.path().join(peer), "owner version\n").unwrap();
            assert_eq!(
                integrate(&store, "fixture", &owner, assignment)
                    .unwrap_err()
                    .code(),
                "assignment_worktree_target_busy",
                "{hold}"
            );
            store
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='hold'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap();
            integrate(&store, "fixture", &owner, assignment).unwrap();
            assert_eq!(
                fs::read_to_string(root.join(test)).unwrap(),
                "matching glob change\n"
            );
            assert_eq!(
                fs::read_to_string(root.join(peer)).unwrap(),
                "owner version\n"
            );
        }
    }

    #[test]
    fn first_dirty_sprint_member_provisions_while_an_ordinary_review_holds_the_checkout() {
        struct WorkspaceHost;
        impl crate::scheduler::SchedulingPolicy for WorkspaceHost {
            fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
                Ok(true)
            }
            fn supports_assignment_worktrees(&self) -> bool {
                true
            }
        }

        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        sprint_pair(&store);
        let root = store.key().checkout_root();
        let large = vec![b'x'; 5 * 1024 * 1024 + 19];
        fs::write(root.join("large-input.dat"), &large).unwrap();
        fs::write(root.join("alpha.txt"), "owner input\n").unwrap();
        for n in 0..90 {
            fs::write(root.join(format!("uncommitted-{n:02}.txt")), n.to_string()).unwrap();
        }
        TaskMachine::new(&store)
            .create("review-holder", "Independent checkout review", "owner")
            .unwrap();
        let wait = store.write(|db| {
            db.execute("INSERT INTO acp_host_sessions VALUES ('session-one',?,'fixture','{}','{}','[]','now',NULL)",
                [root.to_str().unwrap()])?;
            db.execute("INSERT INTO acp_host_sessions VALUES ('review-session',?,'review-holder','{}','{}','[]','now',NULL)",
                [root.to_str().unwrap()])?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                VALUES ('review-card','project','Independent checkout review','review-execution','now')", [])?;
            db.execute("INSERT INTO workspace_executions VALUES ('review-execution','review-card','review-holder','review-session',1,1,'now')", [])?;
            db.execute("UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.cohort')
                WHERE type='SPRINT_PARALLEL_ADMITTED'", [])?;
            db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE
                (task_id='fixture' AND node_id='first') OR (task_id='peer' AND node_id='write')", [])?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='review-holder'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('review-holder',1,'review','worker-code-reviewer',
                'Independent review','[]','[]','review','running','review-live',NULL)", [])?;
            event_tx(db, "review-holder", "REVIEW_STARTED",
                json!({"assignment_ref":"review-live","binding":"checkout"}))?;
            assert!(matches!(sprint::admission(db, "fixture", 1, "first")?, sprint::Admission::Dirty(None)));
            let blocker = crate::scheduler::policy::write_conflict_tx(db, "fixture")?.unwrap();
            assert_eq!(blocker["holder_task"], "review-holder");
            let wait = event_tx(db, "fixture", "NATIVE_WRITE_CONFLICT_WAITING", blocker)?;
            let card = crate::projections::task_detail(db, "project", root.to_str().unwrap(), "draft-one")?.unwrap();
            assert_eq!(card.files_wait.unwrap().holder_task_id, "review-card");
            Ok(wait)
        }).unwrap();
        let claims =
            crate::scheduler::claim_ready(&store, "fixture", &owner, "host", &WorkspaceHost)
                .unwrap();
        let [assignment] = claims.as_slice() else {
            panic!("expected the first sprint member to claim an isolated attempt: {claims:?}");
        };
        assert!(store
            .read(|db| selected(db, "fixture", assignment))
            .unwrap());
        assert!(eligible_target(&store, "fixture", &owner, assignment).unwrap());
        let isolated = provision(&store, "fixture", &owner, assignment, &trees).unwrap();
        let worktree = isolated.worktree.as_ref().unwrap();
        assert_eq!(worktree.ordinary_batch_id.as_deref(), Some("batch"));
        assert_eq!(
            fs::read(isolated.path().join("large-input.dat")).unwrap(),
            large
        );
        assert_eq!(
            fs::read_to_string(isolated.path().join("alpha.txt")).unwrap(),
            "owner input\n"
        );
        for n in 0..90 {
            assert_eq!(
                fs::read_to_string(isolated.path().join(format!("uncommitted-{n:02}.txt")))
                    .unwrap(),
                n.to_string()
            );
        }
        store
            .write(|db| {
                require_launch(db, "fixture", &owner, assignment, Some(&worktree.id))?;
                let claim: i64 = db.query_row(
                    "SELECT id FROM runtime_events WHERE task_id='fixture'
                AND type='ASSIGNMENT_CREATED' AND json_extract(payload_json,'$.assignment_ref')=?",
                    [assignment],
                    |row| row.get(0),
                )?;
                assert!(claim > wait);
                assert_eq!(
                    crate::scheduler::policy::write_conflict_tx(db, "fixture")?,
                    None
                );
                let card = crate::projections::task_detail(
                    db,
                    "project",
                    root.to_str().unwrap(),
                    "draft-one",
                )?
                .unwrap();
                assert!(card.files_wait.is_none());
                Ok(())
            })
            .unwrap();
        fs::write(
            isolated.path().join("alpha.txt"),
            "owner input\nfirst sprint change\n",
        )
        .unwrap();
        settle(&store, assignment);
        assert_eq!(
            integrate(&store, "fixture", &owner, assignment)
                .unwrap_err()
                .code(),
            "assignment_worktree_target_busy"
        );
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "owner input\n"
        );
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='review-holder'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        integrate(&store, "fixture", &owner, assignment).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "owner input\nfirst sprint change\n"
        );
        assert_eq!(fs::read(root.join("large-input.dat")).unwrap(), large);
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
    let ordinary_isolation = ordinary_scope(tx, task, assignment, revision)?.is_some();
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
        json!({"revision":revision,"node":node,"assignment_ref":assignment,"reason":reason,
            "ordinary_isolation":ordinary_isolation}),
    )?;
    Ok(())
}

fn selected_dirty_batch(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.sprint_dirty_batch') FROM runtime_events
         WHERE task_id=? AND actor='runtime' AND type='ASSIGNMENT_WORKTREE_SELECTED'
         AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
            (task, assignment),
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

fn require_dirty_batch(db: &Connection, task: &str, source: &Worktree) -> CoreResult<()> {
    if source.ordinary_batch_id.is_some()
        && sprint::dirty_batch_id(db, task)? != source.ordinary_batch_id
    {
        return refuse("worktree_binding_invalid");
    }
    Ok(())
}

fn ordinary_scope(
    db: &Connection,
    task: &str,
    assignment: &str,
    revision: i64,
) -> CoreResult<Option<Vec<String>>> {
    let selected: bool = db.query_row(
        "SELECT coalesce((SELECT json_extract(payload_json,'$.ordinary_isolation')=1
           FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_SELECTED'
            AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1),0)",
        (task, assignment),
        |row| row.get(0),
    )?;
    if !selected {
        return Ok(None);
    }
    let raw: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=?",
        (task, revision, assignment),
        |row| row.get(0),
    )?;
    let scope: Vec<String> = serde_json::from_str(&raw)?;
    if !checkout::ordinary::supported_scope(&scope) {
        return refuse("assignment_worktree_outside_scope");
    }
    Ok(Some(scope))
}

pub(crate) fn ordinary_isolation_candidate(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    ordinary_candidate(db, task, revision, node, false)
}

pub(crate) fn ordinary_batch_isolation_candidate(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<bool> {
    ordinary_candidate(db, task, revision, node, true)
}

fn ordinary_candidate(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    batch: bool,
) -> CoreResult<bool> {
    if if batch {
        sprint::dirty_batch_id(db, task)?.is_none()
    } else {
        sprint::cohort(db, task)?.is_some()
    } {
        return Ok(false);
    }
    let root = policy::root_tx(db, task)?;
    let logical: String =
        db.query_row("SELECT project_root FROM tasks WHERE id=?", [task], |row| {
            row.get(0)
        })?;
    if !batch && root != logical {
        return Ok(false);
    }
    let raw: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, node),
        |row| row.get(0),
    )?;
    let scope: Vec<String> = serde_json::from_str(&raw)?;
    if !checkout::ordinary::supported_scope(&scope)
        || (!batch && !policy::ordinary_isolation_blocker(db, task, node, &root, &scope)?)
    {
        return Ok(false);
    }
    let blocked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1
          AND type='ASSIGNMENT_WORKTREE_SELECTION_DEFERRED'
          AND json_extract(payload_json,'$.revision')=?2 AND json_extract(payload_json,'$.node')=?3
          AND json_extract(payload_json,'$.ordinary_isolation')=1
          AND (json_extract(payload_json,'$.reason') IN ('worktree_engine_route_unavailable','worktree_host_unavailable','unsafe_worktree_root','worktree_settings_unavailable')
            OR julianday(created_at) > julianday('now','-2 seconds')))",
        (task, revision, node), |row| row.get(0),
    )?;
    if blocked {
        return Ok(false);
    }
    let root = Path::new(&root);
    // Admission checks the checkout and path declarations. The expensive
    // dirty inventory belongs to checkout preparation, outside the claim transaction.
    Ok(checkout::rework_base(root, None, true).is_ok())
}

/// Check for a matching clean committed canonical checkout before provisioning.
pub fn eligible_target(
    store: &Store,
    task: &str,
    owner: &ownership::OwnerEpoch,
    assignment: &str,
) -> CoreResult<bool> {
    let Some((scope, shared, sprint, root, ordinary)) = store.read(|db| {
        let dirty = selected_dirty_batch(db, task, assignment)?;
        if dirty.is_some() && sprint::dirty_batch_id(db, task)? != dirty {
            return Ok(None);
        }
        let sprint = if dirty.is_some() { None } else { sprint::cohort(db, task)? };
        let root = destination(store, db, task, owner, sprint.is_some() || dirty.is_some())?;
        let revision = active_execution(db, task, owner, assignment)?;
        let scope: String = db.query_row(
            "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=?",
            (task, revision, assignment), |r| r.get(0),
        )?;
        let ordinary = ordinary_scope(db, task, assignment, revision)?;
        Ok(Some((scope, shared_paths(db, task, assignment)?, sprint, root, ordinary)))
    })? else { return Ok(false) };
    let root = root.as_path();
    if let Some(scope) = ordinary {
        let Ok(head) = checkout::rework_base(root, None, true) else {
            return Ok(false);
        };
        return Ok(checkout::ordinary::visit_baseline(root, &head, &scope, |_, _| Ok(())).is_ok());
    }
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
