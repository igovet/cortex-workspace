//! Durable custody for the read-only private input of an independent review.
use super::{
    checkout, destination, ordinary, require_unlaunched, ExecutionCheckout, Witness, Worktree,
};
use crate::{
    error::refuse, lifecycle::event_tx, ownership::OwnerEpoch, CoreError, CoreResult, ProjectKey,
    Store,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS review_worktrees (
 task_id TEXT NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
 revision INTEGER NOT NULL,
 node_id TEXT NOT NULL,
 assignment_ref TEXT NOT NULL,
 owner_epoch INTEGER NOT NULL,
 plan_json TEXT NOT NULL,
 witness_json TEXT,
 source_digest TEXT,
 CHECK(source_digest IS NULL OR witness_json IS NOT NULL),
 PRIMARY KEY(task_id,revision,assignment_ref)
) WITHOUT ROWID;
CREATE TRIGGER IF NOT EXISTS review_worktree_bound_immutable
 BEFORE UPDATE ON review_worktrees WHEN OLD.source_digest IS NOT NULL
 BEGIN SELECT RAISE(ABORT, 'immutable'); END;
"#;

fn installed(db: &Connection) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='review_worktrees')",
        [],
        |row| row.get(0),
    )?)
}

pub(super) fn assignment_for_receipt(
    db: &Connection,
    task: &str,
    checkout: &serde_json::Value,
) -> CoreResult<Option<String>> {
    if !installed(db)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT assignment_ref FROM review_worktrees
         WHERE task_id=? AND json_extract(plan_json,'$.id')=?",
            (task, checkout["id"].as_str()),
            |r| r.get(0),
        )
        .optional()?)
}

pub fn review_selected(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks t JOIN runtime_nodes n
           ON n.task_id=t.task_id AND n.revision=t.revision
         JOIN runtime_events e ON e.task_id=t.task_id AND e.actor='runtime'
           AND e.type='REVIEW_WORKTREE_SELECTED'
           AND json_extract(e.payload_json,'$.revision')=n.revision
           AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE t.task_id=? AND n.assignment_ref=? AND n.stage='review')",
        (task, assignment),
        |row| row.get(0),
    )?)
}

pub(super) fn reserved(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    if review_selected(db, task, assignment)? {
        return Ok(true);
    }
    if !installed(db)? {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM review_worktrees WHERE task_id=? AND assignment_ref=?)",
        (task, assignment),
        |row| row.get(0),
    )?)
}

fn input_scopes(db: &Connection, task: &str, revision: i64) -> CoreResult<Vec<String>> {
    let mut query = db.prepare(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND stage='execution'",
    )?;
    let scopes = query.query_map((task, revision), |row| row.get::<_, String>(0))?;
    let mut paths = BTreeSet::new();
    for scope in scopes {
        let declared: Vec<String> = serde_json::from_str(&scope?)?;
        paths.extend(declared.into_iter().filter(|path| {
            path != "." && crate::store::owner_file_leases::RelativePath::new(path).is_ok()
        }));
    }
    Ok(paths.into_iter().collect())
}

fn active(
    db: &Connection,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
) -> CoreResult<(i64, String)> {
    crate::ownership::check_tx(db, task, owner)?;
    if !review_selected(db, task, assignment)? {
        return refuse("review_worktree_not_selected");
    }
    db.query_row(
        "SELECT n.revision,n.node_id FROM runtime_tasks t JOIN runtime_nodes n
         ON n.task_id=t.task_id AND n.revision=t.revision
         WHERE t.task_id=? AND t.state='REVIEWING' AND n.assignment_ref=?
           AND n.stage='review' AND n.status='running' AND n.result_json IS NULL
           AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_deletions WHERE task_id=t.task_id)",
        (task, assignment),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or(CoreError::Refused("review_worktree_not_active"))
}

pub fn review_source_digest(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<String>> {
    if !installed(db)? || !review_selected(db, task, assignment)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT w.source_digest FROM review_worktrees w
         JOIN runtime_tasks t ON t.task_id=w.task_id AND t.revision=w.revision
         JOIN task_owners o ON o.task_id=w.task_id AND o.epoch=w.owner_epoch
         WHERE w.task_id=? AND w.assignment_ref=? AND w.source_digest IS NOT NULL",
            (task, assignment),
            |row| row.get(0),
        )
        .optional()?)
}

/// The ordinary ignored-files digest covers metadata. Check receipt-only
/// inputs by content and mode on the exact checkout used for this verdict.
pub(crate) fn require_exact_inputs(
    db: &Connection,
    task: &str,
    assignment: &str,
    source: &serde_json::Value,
) -> CoreResult<()> {
    let (path,raw):(String,Option<String>)=db.query_row(
        "SELECT json_extract(w.plan_json,'$.path'),json_extract(w.plan_json,'$.review_exact_inputs')
         FROM review_worktrees w JOIN runtime_tasks t USING(task_id)
         WHERE w.task_id=? AND w.assignment_ref=? AND w.revision=t.revision
           AND w.source_digest IS NOT NULL AND json_extract(w.plan_json,'$.id')=? AND w.owner_epoch=?",
         (task,assignment,source["checkout"]["id"].as_str(),source["checkout"]["owner_epoch"].as_i64()),
         |r|Ok((r.get(0)?,r.get(1)?)),
    ).optional()?.ok_or(CoreError::Refused("review_revision_unavailable"))?;
    if source["cwd"] != path || source["checkout"]["root"] != path {
        return refuse("review_revision_unavailable");
    }
    let Some(raw) = raw else {
        return Ok(());
    };
    let exact: BTreeMap<String, super::FileFingerprint> = serde_json::from_str(&raw)?;
    if exact.len() > checkout::integration::MAX_FILES {
        return refuse("review_revision_unavailable");
    }
    for (name, expected) in exact {
        if ordinary::exact_review_input(Path::new(&path), &name, None)?.as_ref() != Some(&expected)
        {
            return refuse("review_worktree_ignored_input_changed");
        }
    }
    Ok(())
}

pub fn review_bound(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(review_source_digest(db, task, assignment)?.is_some())
}

pub fn defer_review(
    tx: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    reason: &str,
) -> CoreResult<()> {
    defer_with_details(tx, task, owner, assignment, json!({"reason": reason}))
}

/// Keep names, hashes, link targets and other project data out of diagnostics.
/// The comparison fields are counters and flags from the failed guard itself.
#[derive(Clone, Copy, Debug, serde::Serialize)]
#[serde(tag = "reason", content = "comparison")]
pub enum SnapshotDeferral {
    #[serde(rename = "review_snapshot_canonical_unobservable")]
    CanonicalUnobservable,
    #[serde(rename = "review_snapshot_binding_unavailable")]
    BindingUnavailable,
    #[serde(rename = "review_snapshot_observation_incomplete")]
    ObservationIncomplete,
    #[serde(rename = "review_snapshot_head_mismatch")]
    HeadMismatch,
    #[serde(rename = "review_snapshot_inventory_mismatch")]
    InventoryMismatch {
        canonical_only: usize,
        private_only: usize,
        changed: usize,
        empty_directory_differences: usize,
        index_changed: bool,
    },
    #[serde(rename = "review_snapshot_bound_paths_unsupported")]
    BoundPathsUnsupported { required: usize, unsupported: usize },
    #[serde(rename = "review_snapshot_bound_paths_mismatch")]
    BoundPathsMismatch {
        required: usize,
        canonical_only: usize,
        private_only: usize,
        content_changed: usize,
        mode_only: usize,
        private_unsupported: usize,
        canonical_changed_since_inventory: usize,
    },
}

pub fn defer_snapshot(
    tx: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    reason: SnapshotDeferral,
) -> CoreResult<()> {
    let mut details = serde_json::to_value(reason)?;
    if matches!(
        reason,
        SnapshotDeferral::InventoryMismatch { .. } | SnapshotDeferral::BoundPathsMismatch { .. }
    ) {
        details["canonical_writer_active"] = json!(
            crate::scheduler::policy::canonical_writer_active_tx(tx, task)?
        );
    }
    defer_with_details(tx, task, owner, assignment, details)
}

fn defer_with_details(
    tx: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    mut details: serde_json::Value,
) -> CoreResult<()> {
    let (revision, node) = active(tx, task, owner, assignment)?;
    require_unlaunched(tx, task, assignment)?;
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM review_worktrees WHERE task_id=? AND assignment_ref=?
           AND witness_json IS NULL)",
        (task, assignment),
        |row| row.get::<_, bool>(0),
    )? {
        return refuse("review_worktree_outcome_unknown");
    }
    let retained: Option<String> = tx
        .query_row(
            "SELECT json_extract(plan_json,'$.id') FROM review_worktrees
         WHERE task_id=? AND revision=? AND assignment_ref=?
           AND witness_json IS NOT NULL AND source_digest IS NULL",
            (task, revision, assignment),
            |row| row.get(0),
        )
        .optional()?;
    tx.execute(
        "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL
         WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, &node),
    )?;
    details["revision"] = json!(revision);
    details["node"] = json!(node);
    details["assignment_ref"] = json!(assignment);
    event_tx(tx, task, "REVIEW_WORKTREE_DEFERRED", details.clone())?;
    if let Some(checkout) = retained {
        details["checkout_id"] = json!(checkout);
        event_tx(tx, task, "REVIEW_WORKTREE_RETAINED", details)?;
    }
    Ok(())
}

pub(super) fn root_on(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<PathBuf>> {
    if !review_bound(db, task, assignment)? {
        return refuse("review_worktree_outcome_unknown");
    }
    Ok(Some(
        db.query_row(
            "SELECT json_extract(w.plan_json,'$.path') FROM review_worktrees w JOIN runtime_tasks t
         ON t.task_id=w.task_id AND t.revision=w.revision WHERE w.task_id=? AND w.assignment_ref=?",
            (task, assignment),
            |row| row.get::<_, String>(0),
        )?
        .into(),
    ))
}

pub(super) fn require_launch(
    db: &Connection,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    checkout: Option<&str>,
) -> CoreResult<()> {
    let (revision, node) = active(db, task, owner, assignment)?;
    let id: Option<String> = db.query_row(
        "SELECT json_extract(plan_json,'$.id') FROM review_worktrees WHERE task_id=? AND revision=?
           AND node_id=? AND assignment_ref=? AND owner_epoch=? AND source_digest IS NOT NULL",
        (task, revision, node, assignment, owner.epoch), |row| row.get(0),
    ).optional()?;
    if id.is_none() || id.as_deref() != checkout {
        return refuse("review_worktree_launch_unavailable");
    }
    Ok(())
}

pub(super) fn resolve_on(
    key: &ProjectKey,
    db: &Connection,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
) -> CoreResult<ExecutionCheckout> {
    let (revision, node) = active(db, task, owner, assignment)?;
    let (plan, witness): (String, String) = db
        .query_row(
            "SELECT plan_json,witness_json FROM review_worktrees WHERE task_id=? AND revision=?
           AND node_id=? AND assignment_ref=? AND owner_epoch=? AND source_digest IS NOT NULL",
            (task, revision, node, assignment, owner.epoch),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(CoreError::Refused("review_worktree_outcome_unknown"))?;
    let plan: Worktree = serde_json::from_str(&plan)?;
    let witness: Witness = serde_json::from_str(&witness)?;
    super::require_target(db, task, key.checkout_root())?;
    plan.verify_initial(key.checkout_root(), &witness)?;
    Ok(ExecutionCheckout {
        logical: key.clone(),
        worktree: Some(plan),
    })
}

#[cfg(test)]
thread_local! {
    static AFTER_CAPTURE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `action` once between the snapshot capture and its verification.
#[cfg(test)]
pub(super) fn set_after_capture(action: impl FnOnce() + 'static) {
    AFTER_CAPTURE.with(|hook| *hook.borrow_mut() = Some(Box::new(action)));
}

fn after_capture() {
    #[cfg(test)]
    if let Some(action) = AFTER_CAPTURE.with(|hook| hook.borrow_mut().take()) {
        action();
    }
}

fn append(hash: &mut Sha256, value: &str) {
    hash.update((value.len() as u64).to_le_bytes());
    hash.update(value.as_bytes());
}

struct Snapshot<'a> {
    task: &'a str,
    owner: &'a OwnerEpoch,
    assignment: &'a str,
    revision: i64,
    plan: &'a Worktree,
    scope: &'a [String],
}

impl Snapshot<'_> {
    fn check(&self, db: &Connection) -> CoreResult<()> {
        if active(db, self.task, self.owner, self.assignment)?.0 != self.revision {
            return refuse("review_worktree_stale");
        }
        require_unlaunched(db, self.task, self.assignment)
    }

    fn record(&self, store: &Store, rows: &mut Vec<(String, String)>) -> CoreResult<()> {
        if rows.is_empty() {
            return Ok(());
        }
        store.write(|db| {
            self.check(db)?;
            let mut query = db.prepare(
                "INSERT INTO assignment_worktree_baseline_files
                   (task_id,checkout_id,path,fingerprint_json,verified) VALUES (?,?,?,?,1)",
            )?;
            for (path, fingerprint) in rows.iter() {
                query.execute((self.task, &self.plan.id, path, fingerprint))?;
            }
            Ok(())
        })?;
        rows.clear();
        Ok(())
    }

    fn capture(&self, store: &Store, canonical: &Path) -> CoreResult<()> {
        let mut rows = Vec::new();
        ordinary::scan_review(
            canonical,
            &self.plan.base_sha,
            self.scope,
            Some(&self.plan.path),
            |path, state| {
                rows.push((path.to_owned(), serde_json::to_string(&state)?));
                if rows.len() >= 128 {
                    self.record(store, &mut rows)?;
                }
                Ok(())
            },
        )?;
        for (path, expected) in &self.plan.review_exact_inputs {
            let state = ordinary::exact_review_input(canonical, path, Some(&self.plan.path))?;
            if state.as_ref() != Some(expected) {
                return refuse("review_worktree_ignored_input_changed");
            }
            rows.push((path.clone(), serde_json::to_string(&state)?));
        }
        self.record(store, &mut rows)?;
        if let Some(directories) = &self.plan.review_empty_directories {
            ordinary::align_review_directories(&self.plan.path, directories)?;
        }
        Ok(())
    }

    fn verify(&self, db: &Connection, root: &Path, expected: usize) -> CoreResult<()> {
        let mut matched = 0;
        let mut query = db.prepare(
            "SELECT fingerprint_json FROM assignment_worktree_baseline_files
             WHERE task_id=? AND checkout_id=? AND path=?",
        )?;
        ordinary::scan_review(
            root,
            &self.plan.base_sha,
            self.scope,
            None,
            |path, state| {
                let exact = query
                    .query_row((self.task, &self.plan.id, path), |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()?;
                if exact.as_deref() != Some(&serde_json::to_string(&state)?) {
                    return refuse("review_worktree_source_changed");
                }
                matched += 1;
                Ok(())
            },
        )?;
        for (path, version) in &self.plan.review_exact_inputs {
            if ordinary::exact_review_input(root, path, None)?.as_ref() != Some(version)
                || super::baseline_lookup(db, self.task, &self.plan.id, path)?
                    .flatten()
                    .as_ref()
                    != Some(version)
            {
                return refuse("review_worktree_source_changed");
            }
            matched += 1;
        }
        if expected != matched {
            return refuse("review_worktree_source_changed");
        }
        if let Some(directories) = &self.plan.review_empty_directories {
            if ordinary::review_empty_directories(root)? != *directories {
                return refuse("review_worktree_source_changed");
            }
        }
        Ok(())
    }

    /// Pin the same files as review admission. Re-reading the entire canonical
    /// inventory here can race with a disjoint writer even inside a declared
    /// directory. The private copy itself always passes the full journal check.
    fn verify_pinned(&self, db: &Connection, root: &Path) -> CoreResult<()> {
        for (path, expected) in &self.plan.review_exact_inputs {
            if ordinary::exact_review_input(root, path, None)?.as_ref() != Some(expected) {
                return refuse("review_worktree_ignored_input_changed");
            }
        }
        if let Some(paths) = crate::lifecycle::reconciliation::review_lease_files(db, self.task)?
            .filter(|paths| !paths.is_empty())
        {
            let compare = |path: &str, version| {
                let expected = super::baseline_lookup(db, self.task, &self.plan.id, path)?;
                if version != expected.flatten() {
                    return refuse("review_worktree_source_changed");
                }
                Ok(())
            };
            return ordinary::visit_review_paths(root, &self.plan.base_sha, &paths, compare);
        }
        if self.scope.is_empty() {
            return Ok(());
        }
        let pinned = |path: &str| {
            self.scope.iter().any(|scope| {
                path == scope
                    || path
                        .strip_prefix(scope.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        };
        let mut expected = std::collections::BTreeMap::new();
        let mut query = db.prepare(
            "SELECT path,fingerprint_json FROM assignment_worktree_baseline_files
             WHERE task_id=? AND checkout_id=?",
        )?;
        let rows = query.query_map((self.task, &self.plan.id), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (path, fingerprint) = row?;
            if pinned(&path) {
                expected.insert(path, fingerprint);
            }
        }
        let mut seen = std::collections::BTreeMap::new();
        ordinary::scan_review(
            root,
            &self.plan.base_sha,
            self.scope,
            None,
            |path, state| {
                if pinned(path) {
                    seen.insert(path.to_owned(), serde_json::to_string(&state)?);
                }
                Ok(())
            },
        )?;
        if seen != expected {
            return refuse("review_worktree_source_changed");
        }
        Ok(())
    }

    fn digest(
        &self,
        db: &Connection,
        reference: &str,
        canonical: &str,
        index: &str,
    ) -> CoreResult<(String, usize)> {
        let mut hash = Sha256::new();
        for field in [
            "review-worktree-v1",
            canonical,
            reference,
            &self.plan.base_sha,
            index,
        ] {
            append(&mut hash, field);
        }
        if let Some(directories) = &self.plan.review_empty_directories {
            append(&mut hash, "empty-directory-inventory-v1");
            for path in directories {
                append(&mut hash, path);
            }
        }
        if !self.plan.review_exact_inputs.is_empty() {
            append(&mut hash, "review-exact-inputs-v1");
            append(
                &mut hash,
                &serde_json::to_string(&self.plan.review_exact_inputs)?,
            );
        }
        let mut query = db.prepare(
            "SELECT path,fingerprint_json FROM assignment_worktree_baseline_files
             WHERE task_id=? AND checkout_id=? ORDER BY path",
        )?;
        let mut rows = query.query((self.task, &self.plan.id))?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            append(
                &mut hash,
                row.get_ref(0)?
                    .as_str()
                    .map_err(|_| CoreError::Refused("review_worktree_invalid"))?,
            );
            append(
                &mut hash,
                row.get_ref(1)?
                    .as_str()
                    .map_err(|_| CoreError::Refused("review_worktree_invalid"))?,
            );
            count += 1;
        }
        Ok((format!("{:x}", hash.finalize()), count))
    }
}

/// A historical ignored input is admissible by exact identity only. A path
/// seen by a command, a scope or an earlier plan cannot grant access. Match
/// the latest write to its completed worker request before reading any bytes.
fn exact_review_inputs(
    db: &Connection,
    task: &str,
    assignment: &str,
    paths: &BTreeSet<String>,
) -> CoreResult<BTreeMap<String, String>> {
    let scope: String = db.query_row(
        "SELECT n.scope_json FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.assignment_ref=? AND n.stage='review'",
        (task, assignment),
        |r| r.get(0),
    )?;
    let scope: Vec<String> = serde_json::from_str(&scope)?;
    let mut query = db.prepare(
        "WITH latest AS (
           SELECT json_extract(payload_json,'$.path') AS path, max(id) AS id
           FROM runtime_events WHERE task_id=?1 AND type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
             AND json_extract(payload_json,'$.path') IN (SELECT value FROM json_each(?2))
           GROUP BY 1
         )
         SELECT l.path,json_extract(e.payload_json,'$.sha256')
         FROM latest l JOIN runtime_events e ON e.id=l.id AND e.task_id=?1
         JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         JOIN runtime_requests r ON r.task_id=c.task_id AND r.actor=c.channel_id
             AND r.request_key=json_extract(e.payload_json,'$.request_key')
         WHERE e.actor='runtime' AND e.type='NATIVE_PROJECT_WRITTEN'
           AND c.role='worker' AND c.assignment_id IS NOT NULL
           AND r.operation IN ('project_write','project_edit') AND r.operation=json_extract(e.payload_json,'$.operation')
           AND json_extract(r.result_json,'$.revision')=json_extract(e.payload_json,'$.revision')
           AND json_extract(r.result_json,'$.complete')=1 AND json_extract(r.result_json,'$.reply.isError')=0
           AND json_extract(r.result_json,'$.reply.structuredContent.path')=l.path
           AND json_extract(r.result_json,'$.reply.structuredContent.sha256')=json_extract(e.payload_json,'$.sha256')",
    )?;
    let writes = query
        .query_map((task, serde_json::to_string(paths)?), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    for path in paths {
        if crate::store::owner_file_leases::RelativePath::new(path).is_err()
            || crate::access::credential_file(path)
            || !scope
                .iter()
                .any(|entry| crate::scheduler::policy::scope_covers(entry, path))
            || !writes
                .get(path)
                .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return refuse("review_worktree_ignored_input_outside_scope");
        }
    }
    Ok(writes)
}

/// Persist the exact snapshot and witnessed checkout before an engine may use it.
/// An interrupted intent is left unresolved and cannot dispatch in the project.
pub fn provision_review(
    store: &Store,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
    directory: &Path,
) -> CoreResult<ExecutionCheckout> {
    let logical = store.key().checkout_root();
    let (revision, node, target, prior, scope) = store.read(|db| {
        let (revision, node) = active(db, task, owner, assignment)?;
        let target = destination(store, db, task, owner, true)?;
        let exists = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM review_worktrees WHERE task_id=? AND assignment_ref=?)",
            (task, assignment),
            |row| row.get::<_, bool>(0),
        )?;
        let prior = exists
            .then(|| resolve_on(store.key(), db, task, owner, assignment))
            .transpose()?;
        Ok((
            revision,
            node,
            target,
            prior,
            input_scopes(db, task, revision)?,
        ))
    })?;
    if let Some(prior) = prior {
        return Ok(prior);
    }
    // Do not turn an ignored receipt into a directory scope or a file lease.
    let paths = store
        .read(|db| crate::lifecycle::reconciliation::review_snapshot_candidates(db, task))?
        .ok_or(CoreError::Refused("review_worktree_unsupported_scope"))?;
    let ignored = ordinary::ignored_review_inputs(&target, &scope, &paths)?;
    let mut exact = BTreeMap::new();
    if !ignored.is_empty() {
        let writes = store.read(|db| exact_review_inputs(db, task, assignment, &ignored))?;
        for (path, hash) in writes {
            let version = ordinary::exact_review_input(&target, &path, None)?
                .filter(|(_, observed)| *observed == hash)
                .ok_or(CoreError::Refused("review_worktree_ignored_input_changed"))?;
            exact.insert(path, version);
        }
    }
    let head = checkout::rework_base(&target, None, true)?;
    let reference = ordinary::documented_ref(&target)?;
    let root_digest = crate::digest(target.as_os_str().as_encoded_bytes());
    let id = format!("{task}:{revision}:{assignment}:review");
    let mut plan = checkout::plan_at(logical, directory, &root_digest, &id, "review", Some(&head))?;
    plan.ordinary_target_root = Some(root_digest.clone());
    plan.ordinary_target_ref = Some(reference.clone());
    plan.ordinary_declared_scope = Some(scope.clone());
    plan.review_empty_directories = Some(ordinary::review_empty_directories(&target)?);
    plan.review_exact_inputs = exact;
    let _supported = ordinary::review_index(&target, &head, None)?;
    let encoded = serde_json::to_string(&plan)?;
    let snapshot = Snapshot {
        task,
        owner,
        assignment,
        revision,
        plan: &plan,
        scope: &scope,
    };
    store.write(|db| {
        snapshot.check(db)?;
        if db.execute(
            "INSERT INTO review_worktrees (task_id,revision,node_id,assignment_ref,owner_epoch,plan_json)
             VALUES (?,?,?,?,?,?) ON CONFLICT DO NOTHING",
            (task, revision, &node, assignment, owner.epoch, &encoded),
        )? != 1 {
            return refuse("review_worktree_outcome_unknown");
        }
        Ok(())
    })?;
    let witness = plan.provision_review(logical)?;
    plan.verify_initial(logical, &witness)?;
    let encoded_witness = serde_json::to_string(&witness)?;
    store.write(|db| {
        snapshot.check(db)?;
        if db.execute(
            "UPDATE review_worktrees SET witness_json=? WHERE task_id=? AND revision=?
               AND node_id=? AND assignment_ref=? AND owner_epoch=? AND witness_json IS NULL
               AND plan_json=?",
            (
                &encoded_witness,
                task,
                revision,
                &node,
                assignment,
                owner.epoch,
                &encoded,
            ),
        )? != 1
        {
            return refuse("review_worktree_outcome_unknown");
        }
        Ok(())
    })?;
    // The private index is the exact stage-zero listing that was imported; a
    // writer changing the canonical index afterwards does not alter this copy.
    let index = ordinary::review_index(&target, &head, Some(&plan.path))?;
    snapshot.capture(store, &target)?;
    after_capture();
    let digest = store.read(|db| {
        let (digest, count) = snapshot.digest(db, &reference, &root_digest, &index)?;
        snapshot.verify(db, &plan.path, count)?;
        snapshot.verify_pinned(db, &target)?;
        Ok(digest)
    })?;
    if ordinary::review_index(&plan.path, &head, None)? != index {
        return refuse("review_worktree_source_changed");
    }
    ordinary::require_target(&target, &head, Some(&reference))?;
    plan.verify_initial(logical, &witness)?;
    store.write(|db| {
        snapshot.check(db)?;
        if !ignored.is_empty() {
            let writes = exact_review_inputs(db, task, assignment, &ignored)?;
            if plan
                .review_exact_inputs
                .iter()
                .any(|(path, (_, hash))| writes.get(path) != Some(hash))
            {
                return refuse("review_worktree_ignored_input_changed");
            }
        }
        if db.execute(
            "UPDATE review_worktrees SET source_digest=?
             WHERE task_id=? AND revision=? AND node_id=? AND assignment_ref=? AND owner_epoch=?
               AND source_digest IS NULL AND witness_json=? AND plan_json=?",
            (
                &digest,
                task,
                revision,
                &node,
                assignment,
                owner.epoch,
                &encoded_witness,
                &encoded,
            ),
        )? != 1
        {
            return refuse("review_worktree_outcome_unknown");
        }
        event_tx(
            db,
            task,
            "REVIEW_WORKTREE_BOUND",
            json!({
                "revision":revision, "node":node, "assignment_ref":assignment,
                "checkout_id":plan.id, "source_digest":digest,
                "exact_ignored_inputs":plan.review_exact_inputs.len()
            }),
        )?;
        Ok(())
    })?;
    Ok(ExecutionCheckout {
        logical: store.key().clone(),
        worktree: Some(plan),
    })
}

fn require_retired(
    db: &Connection,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
) -> CoreResult<()> {
    crate::ownership::check_tx(db, task, owner)?;
    let settled: bool = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t
                 ON t.task_id=n.task_id AND t.revision=n.revision
                 WHERE n.task_id=?1 AND n.assignment_ref=?2 AND n.status='running')
           AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
                 WHERE p.task_id=?1 AND p.idempotency_key=?2
                 AND (p.status!='terminated' OR NOT EXISTS(
                   SELECT 1 FROM capacity_reservations cap WHERE cap.task_id=p.task_id
                     AND cap.attempt_id=p.attempt_id AND cap.assignment_ref=?2 AND cap.state='released'
                     AND cap.release_observation IN ('process_exited','never_launched','no_engine_process'))
                   OR EXISTS(SELECT 1 FROM trusted_channels c WHERE c.task_id=p.task_id
                     AND c.attempt_id=p.attempt_id AND c.revoked_at IS NULL)
                   OR EXISTS(SELECT 1 FROM attempt_process_registry q WHERE q.task_id=p.task_id
                     AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)))",
        (task, assignment), |row| row.get(0),
    )?;
    if !settled {
        return refuse("review_worktree_cleanup_active");
    }
    Ok(())
}

fn cleanup_event(
    db: &Connection,
    task: &str,
    assignment: &str,
    checkout: &str,
) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT type FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type IN ('REVIEW_WORKTREE_CLEANUP_STARTED','REVIEW_WORKTREE_CLEANUP_COMPLETED')
         AND json_extract(payload_json,'$.assignment_ref')=?
         AND json_extract(payload_json,'$.checkout_id')=? ORDER BY id DESC LIMIT 1",
            (task, assignment, checkout),
            |row| row.get(0),
        )
        .optional()?)
}

fn check_namespace(
    snapshot: &Snapshot<'_>,
    db: &Connection,
    relative: &Path,
    depth: usize,
) -> CoreResult<()> {
    if depth > 64 {
        return refuse("review_worktree_cleanup_unobserved");
    }
    let mut query = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM assignment_worktree_baseline_files
          WHERE task_id=?1 AND checkout_id=?2 AND fingerprint_json!='null'
            AND (path=?3 OR (path>=?4 AND path<?5)))",
    )?;
    for entry in std::fs::read_dir(snapshot.plan.path.join(relative))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = relative.join(entry.file_name());
        if path == Path::new(".git") && kind.is_file() {
            continue;
        }
        if path == Path::new(".tmp")
            && kind.is_dir()
            && std::fs::read_dir(entry.path())?.next().is_none()
        {
            continue;
        }
        let name = path
            .to_str()
            .ok_or(CoreError::Refused("review_worktree_cleanup_unobserved"))?;
        let (file, before, after) = if kind.is_file() {
            (name, String::new(), String::new())
        } else if kind.is_dir() {
            ("", format!("{name}/"), format!("{name}0"))
        } else {
            return refuse("review_worktree_cleanup_unobserved");
        };
        let known_directory = kind.is_dir()
            && snapshot
                .plan
                .review_empty_directories
                .as_ref()
                .is_some_and(|directories| {
                    directories.iter().any(|directory| {
                        directory == name
                            || directory
                                .strip_prefix(name)
                                .is_some_and(|rest| rest.starts_with('/'))
                    })
                });
        if !known_directory
            && !query.query_row(
                (snapshot.task, &snapshot.plan.id, file, before, after),
                |row| row.get::<_, bool>(0),
            )?
        {
            return refuse("review_worktree_cleanup_unobserved");
        }
        if kind.is_dir() {
            check_namespace(snapshot, db, &path, depth + 1)?;
        }
    }
    Ok(())
}

fn finish_cleanup(
    db: &Connection,
    task: &str,
    plan: &Worktree,
    payload: serde_json::Value,
) -> CoreResult<()> {
    db.execute(
        "DELETE FROM assignment_worktree_baseline_files WHERE task_id=? AND checkout_id=?",
        (task, &plan.id),
    )?;
    event_tx(db, task, "REVIEW_WORKTREE_CLEANUP_COMPLETED", payload)?;
    Ok(())
}

/// A bounded recovery scan. Each candidate is re-authenticated with the exact
/// current owner and settled engine evidence at the cleanup operation.
pub fn retired_review_batch(
    store: &Store,
    after: Option<(&str, &str)>,
) -> CoreResult<Vec<(String, OwnerEpoch, String)>> {
    let (task, assignment) = after.unwrap_or_default();
    store.read(|db| {
        if !installed(db)? {
            return Ok(Vec::new());
        }
        let mut query = db.prepare(
            "SELECT w.task_id,o.owner_ref,o.epoch,w.assignment_ref FROM review_worktrees w
             JOIN task_owners o ON o.task_id=w.task_id JOIN tasks t ON t.id=w.task_id
             WHERE t.project_root=?1 AND w.source_digest IS NOT NULL
               AND (w.task_id,w.assignment_ref)>(?2,?3)
               AND NOT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks r
                 ON r.task_id=n.task_id AND r.revision=n.revision
                 WHERE n.task_id=w.task_id AND n.assignment_ref=w.assignment_ref AND n.status='running')
               AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=w.task_id
                 AND e.actor='runtime' AND e.type='REVIEW_WORKTREE_CLEANUP_COMPLETED'
                 AND json_extract(e.payload_json,'$.assignment_ref')=w.assignment_ref
                 AND json_extract(e.payload_json,'$.checkout_id')=json_extract(w.plan_json,'$.id'))
             ORDER BY w.task_id,w.assignment_ref LIMIT 16"
        )?;
        let rows = query.query_map((store.key().checkout_root().to_str(), task, assignment), |row| {
            Ok((row.get(0)?, OwnerEpoch { owner:row.get(1)?, epoch:row.get(2)? }, row.get(3)?))
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })
}

/// Retire a known private checkout after its assignment can no longer launch
/// and all provisioned engine access for it is settled. Retain the immutable
/// review binding even after the removable filesystem copy is gone.
pub fn cleanup_review(
    store: &Store,
    task: &str,
    owner: &OwnerEpoch,
    assignment: &str,
) -> CoreResult<()> {
    let logical = store.key().checkout_root();
    let row: Option<(i64, String, String, String)> = store.read(|db| {
        if !installed(db)? {
            return Ok(None);
        }
        Ok(db
            .query_row(
                "SELECT revision,plan_json,witness_json,source_digest FROM review_worktrees
             WHERE task_id=? AND assignment_ref=? AND source_digest IS NOT NULL
             ORDER BY revision DESC LIMIT 1",
                (task, assignment),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?)
    })?;
    let Some((revision, plan, witness, expected)) = row else {
        return Ok(());
    };
    let plan: Worktree = serde_json::from_str(&plan)?;
    let witness: Witness = serde_json::from_str(&witness)?;
    let (Some(reference), Some(root), Some(scope)) = (
        &plan.ordinary_target_ref,
        &plan.ordinary_target_root,
        &plan.ordinary_declared_scope,
    ) else {
        return refuse("review_worktree_cleanup_unobserved");
    };
    let snapshot = Snapshot {
        task,
        owner,
        assignment,
        revision,
        plan: &plan,
        scope,
    };
    let payload = json!({"revision":revision,"assignment_ref":assignment,"checkout_id":plan.id,
        "source_digest":expected});
    let started = store.write(|db| {
        require_retired(db, task, owner, assignment)?;
        match cleanup_event(db, task, assignment, &plan.id)?.as_deref() {
            Some("REVIEW_WORKTREE_CLEANUP_COMPLETED") => return Ok(false),
            Some(_) if plan.review_cleanup_complete(logical, &witness)? => {
                finish_cleanup(db, task, &plan, payload.clone())?;
                return Ok(false);
            }
            Some(_) => return refuse("review_worktree_cleanup_unconfirmed"),
            None => {}
        }
        plan.verify_initial(logical, &witness)?;
        let index = ordinary::review_index(&plan.path, &plan.base_sha, None)?;
        let (digest, count) = snapshot.digest(db, reference, root, &index)?;
        if digest != expected {
            return refuse("review_worktree_cleanup_unobserved");
        }
        snapshot.verify(db, &plan.path, count)?;
        check_namespace(&snapshot, db, Path::new(""), 0)?;
        event_tx(db, task, "REVIEW_WORKTREE_CLEANUP_STARTED", payload.clone())?;
        Ok(true)
    })?;
    if started {
        store.write(|db| {
            require_retired(db, task, owner, assignment)?;
            plan.remove_review(logical, &witness)?;
            finish_cleanup(db, task, &plan, payload)
        })?;
    }
    Ok(())
}
