//! Native scope reservations, access FIFO, denial and persisted retry policy.
//! Python oracle: orchestration/state.py:1611-1788, access.py:44-309,
//! policy.py:42-58, project_paths.py:11-27. This coordinates cooperative writers;
//! it is NOT an OS filesystem grant or hostile-code containment.
use super::SchedulingPolicy;
use crate::{
    error::refuse,
    lifecycle::{domain, event_tx, reconciliation, request_tx, sprint_planning, waits},
    store::owner_file_leases as leases,
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::{collections::BTreeSet, os::unix::fs::MetadataExt, path::Path};

mod coordination;
pub mod peer_task_wait;
pub mod peer_yield;
mod scoped_verification;
pub use coordination::{
    handoff_pending as shared_file_handoff_pending, incoming_proposals, shared_file_coordination,
    SHARED_FILE_COORDINATION,
};
pub use peer_yield::peer_pending_turn;
pub use scoped_verification::{
    scoped_verification_fallback, scoped_verification_file, scoped_verification_inputs,
};
mod peer;
pub use peer::{
    confirm_delivery_tx, guidance_prompt, handoff_tx, peer_coordination, prepare_handoff,
    read_peer_coordination, PEER_COORDINATION,
};

pub fn read_only(role: &str, stage: &str) -> bool {
    stage == "review"
        || [
            "worker-architect",
            "worker-ux-designer",
            "worker-code-reviewer",
            "worker-senior-consultant",
            "senior-consultant",
            "worker-explorer",
            "worker-planner",
            "worker-security-auditor",
            "worker-accessibility-auditor",
            "worker-database-architect",
            "worker-performance-engineer",
            "worker-build-verification",
        ]
        .contains(&role)
}
pub fn plan_node_read_only(node: &Value) -> bool {
    node["read_only"] == true || read_only(node["role"].as_str().unwrap_or(""), "execution")
}

/// Keep the original plan's authority for live attempts from older revisions.
pub fn node_read_only(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    role: &str,
    stage: &str,
) -> CoreResult<bool> {
    if read_only(role, stage) {
        return Ok(true);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.plan.tasks') n
         WHERE e.id=(SELECT max(p.id) FROM runtime_events p WHERE p.task_id=?1
            AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED') AND json_extract(p.payload_json,'$.revision')=?2)
           AND json_extract(n.value,'$.id')=?3 AND json_extract(n.value,'$.read_only')=1)
         OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.type='SHARED_CONFLICT_ASSIGNED'
           AND json_extract(e.payload_json,'$.revision')=?2 AND json_extract(e.payload_json,'$.node')=?3)
         OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.type='REVIEW_EVIDENCE_RETURNED'
            AND e.actor='runtime' AND json_extract(e.payload_json,'$.revision')=?2
            AND json_extract(e.payload_json,'$.node')=?3)",
        (task, revision, node), |r| r.get(0),
    )?)
}
pub fn canonical(path: &str) -> String {
    let absolute = path.starts_with('/');
    let p = path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect::<Vec<_>>()
        .join("/");
    if absolute {
        format!("/{p}")
    } else if p.is_empty() {
        ".".into()
    } else {
        p
    }
}
fn scope_prefix(scope: &str) -> (String, bool) {
    let scope = canonical(scope);
    let idx = scope.find(['*', '?', '[']);
    let prefix = scope[..idx.unwrap_or(scope.len())].trim_end_matches('/');
    (
        if prefix == "." {
            String::new()
        } else {
            prefix.into()
        },
        idx.is_some(),
    )
}
fn prefix_overlaps((a, aw): &(String, bool), (b, bw): &(String, bool)) -> bool {
    a.is_empty()
        || b.is_empty()
        || a == b
        || a.strip_prefix(b.as_str())
            .is_some_and(|suffix| suffix.starts_with('/'))
        || b.strip_prefix(a.as_str())
            .is_some_and(|suffix| suffix.starts_with('/'))
        || *aw && b.starts_with(a)
        || *bw && a.starts_with(b)
}
/// A requested path that is the shared file or lies inside it. A directory that
/// merely contains the file (the project root a command runs in) is not a write
/// target of the shared file: writes to the file itself stay refused by
/// `project_*` and reverted after a host command.
pub fn names_shared_file(path: &str, shared: &str) -> bool {
    if !overlaps(path, shared) {
        return false;
    }
    let (path, shared) = (canonical(path), canonical(shared));
    let strictly_above = path == "."
        || shared
            .strip_prefix(path.as_str())
            .is_some_and(|rest| rest.starts_with('/'));
    !strictly_above
}
pub fn overlaps(left: &str, right: &str) -> bool {
    prefix_overlaps(&scope_prefix(left), &scope_prefix(right))
}
/// One-way containment, never the scheduler's symmetric conflict approximation.
/// Literal paths include descendants; '*' and '?' match within a component;
/// a whole '**' component matches zero or more components. Brackets are literal.
pub fn scope_covers(scope: &str, path: &str) -> bool {
    if scope == "." {
        return true;
    }
    if scope.starts_with('/') || scope.split('/').any(|p| matches!(p, "" | "." | "..")) {
        return false;
    }
    if !scope.contains(['*', '?']) {
        return Path::new(path).starts_with(scope);
    }
    scope_pattern_matches(scope, path, false)
}

fn scope_pattern_matches(scope: &str, path: &str, descendant: bool) -> bool {
    let parts: Vec<_> = path.split('/').collect();
    let mut reachable = vec![false; parts.len() + 1];
    reachable[0] = true;
    for pattern in scope.split('/') {
        // Once the concrete path prefix has matched, remaining pattern
        // components can name descendants of that path.
        if descendant && reachable[parts.len()] {
            return true;
        }
        if pattern == "**" {
            for n in 0..parts.len() {
                reachable[n + 1] |= reachable[n];
            }
        } else {
            for n in (0..parts.len()).rev() {
                reachable[n + 1] = reachable[n] && segment_matches(pattern, parts[n]);
            }
            reachable[0] = false;
        }
    }
    reachable[parts.len()]
}

pub(crate) fn scope_intersects_literal(scope: &str, file: &Path) -> bool {
    if !scope.contains(['*', '?']) {
        let path = Path::new(scope);
        return file.starts_with(path) || path.starts_with(file);
    }
    file.to_str()
        .is_none_or(|file| scope_pattern_matches(scope, file, true))
}

fn segment_matches(pattern: &str, segment: &str) -> bool {
    let chars: Vec<_> = segment.chars().collect();
    let mut reachable = vec![false; chars.len() + 1];
    reachable[0] = true;
    for ch in pattern.chars() {
        if ch == '*' {
            for n in 0..chars.len() {
                reachable[n + 1] |= reachable[n];
            }
        } else {
            for n in (0..chars.len()).rev() {
                reachable[n + 1] = reachable[n] && (ch == '?' || ch == chars[n]);
            }
            reachable[0] = false;
        }
    }
    reachable[chars.len()]
}

fn strings(v: &Value) -> CoreResult<Vec<String>> {
    v.as_array()
        .ok_or(CoreError::Refused("invalid_scope"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or(CoreError::Refused("invalid_scope"))
        })
        .collect()
}
pub(crate) fn root_tx(db: &Connection, task: &str) -> CoreResult<String> {
    Ok(db.query_row("SELECT coalesce((SELECT workspace_root FROM task_workspaces WHERE task_id=t.id),project_root) FROM tasks t WHERE id=?",
        [task],|r|r.get(0))?)
}
// The lease side is a literal path, not a glob. Scope patterns retain the
// reservation policy's conservative static-prefix semantics.
fn overlaps_file(scope: &str, file: &Path) -> bool {
    let scope = canonical(scope);
    let glob = scope.find(['*', '?', '[']);
    let prefix = scope[..glob.unwrap_or(scope.len())].trim_end_matches('/');
    let p = Path::new(prefix);
    file.starts_with(p)
        || p.starts_with(file)
        || glob.is_some() && file.to_str().is_some_and(|s| s.starts_with(prefix))
}

fn owner_blocker_tx(
    db: &Connection,
    root: &str,
    scope: &[String],
) -> CoreResult<Option<leases::OwnerBlocker>> {
    leases::scheduler_blocker(db, Path::new(root), |lease_root, path| {
        let file = lease_root.join(path.as_str());
        scope.iter().any(|s| overlaps_file(s, &file))
    })
}

pub(crate) fn file_write_holder(
    db: &Connection,
    root: &Path,
    path: &str,
) -> CoreResult<Option<String>> {
    let file = root.join(path);
    let checkout = root.to_str().ok_or(CoreError::Refused("invalid_project"))?;
    if let Some(task) =
        crate::workspace::worktrees::assignments::integration_overlaps(db, checkout, |changed| {
            file.starts_with(changed) || changed.starts_with(&file)
        })?
    {
        return Ok(Some(task));
    }
    if let Some((task, _)) = review_holders(db, None, checkout, None, None, |held| {
        file.starts_with(held) || held.starts_with(&file)
    })? {
        return Ok(Some(task));
    }
    Ok(holdings_tx(db)?
        .into_iter()
        .filter(|h| h.paths.iter().any(|s| overlaps_file(s, &file)))
        .map(|h| h.task)
        .min())
}
/// The task that may still write each of these files of `root` now (an overlapping
/// integration, review or verification reservation, or a writer's held scope), named by
/// its task. Files nobody holds are absent.
pub fn checkout_file_holders(
    db: &Connection,
    root: &Path,
    files: &[String],
) -> CoreResult<std::collections::BTreeMap<String, String>> {
    let mut held = std::collections::BTreeMap::new();
    for file in files {
        if let Some(holder) = file_write_holder(db, root, file)? {
            held.insert(file.clone(), holder);
        }
    }
    Ok(held)
}
pub(crate) fn absolute(root: &str, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .map(|p| {
            if canonical(p) == "." {
                root.trim_end_matches('/').into()
            } else {
                format!("{}/{}", root.trim_end_matches('/'), canonical(p))
            }
        })
        .collect()
}
pub(crate) const SHARED_FILE_PROPOSAL_SCOPE: &str = "SHARED_FILE_PROPOSAL_SCOPE";

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct SharedProposalFile {
    pub path: String,
    pub holder_assignment: String,
}

pub fn proposal_scope(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Vec<SharedProposalFile>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT CASE WHEN e.type=?3 THEN json_extract(e.payload_json,'$.files') ELSE NULL END
         FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id AND n.assignment_ref=?2
         JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type IN (?3,'ASSIGNMENT_CREATED')
           AND json_extract(e.payload_json,'$.assignment_ref')=?2
           AND json_extract(e.payload_json,'$.revision')=n.revision
         ORDER BY e.id DESC LIMIT 1",
            (task, assignment, SHARED_FILE_PROPOSAL_SCOPE),
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    Ok(raw
        .map(|value| serde_json::from_str(&value))
        .transpose()?
        .unwrap_or_default())
}

/// Paths for which this assignment can receive a peer's suggested edit.
pub fn incoming_proposal_paths(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Vec<String>> {
    let mut statement = db.prepare(
        "SELECT DISTINCT json_extract(file.value,'$.path') FROM runtime_events e
         JOIN runtime_tasks t ON t.task_id=e.task_id
         JOIN runtime_nodes n ON n.task_id=e.task_id AND n.revision=t.revision
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         JOIN json_each(e.payload_json,'$.files') AS file
         WHERE e.task_id=? AND e.type=? AND e.actor='runtime'
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND json_extract(file.value,'$.holder_assignment')=?
         ORDER BY 1 LIMIT 64",
    )?;
    let paths = statement.query_map((task, SHARED_FILE_PROPOSAL_SCOPE, assignment), |row| {
        row.get::<_, String>(0)
    })?;
    Ok(paths.collect::<Result<Vec<_>, _>>()?)
}

pub(crate) fn retain_proposal_scope(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
    files: &[SharedProposalFile],
) -> CoreResult<()> {
    event_tx(
        db,
        task,
        SHARED_FILE_PROPOSAL_SCOPE,
        json!({
            "revision":revision,"node":node,"assignment_ref":assignment,"files":files,
        }),
    )?;
    Ok(())
}

pub(crate) fn proposal_blockers(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Vec<SharedProposalFile>> {
    let root = root_tx(db, task)?;
    let raw: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, node),
        |row| row.get(0),
    )?;
    let scope = strings(&serde_json::from_str(&raw)?)?;
    let holders = holdings_tx(db)?;
    let mut files = Vec::new();
    for path in scope {
        if crate::store::owner_file_leases::RelativePath::new(&path).is_err()
            || !safe_path(&root, &path)
            || Path::new(&root).join(&path).is_dir()
        {
            continue;
        }
        let absolute = format!("{}/{path}", root.trim_end_matches('/'));
        let holder = holders.iter().find(|h| {
            h.task == task && h.node != node && h.paths.iter().any(|held| held == &absolute)
        });
        if let Some(assignment) = holder.and_then(|h| h.assignment.as_ref()) {
            files.push(SharedProposalFile {
                path,
                holder_assignment: assignment.clone(),
            });
        }
    }
    Ok(files)
}

fn without_proposals(scope: &mut Vec<String>, files: &[SharedProposalFile]) {
    scope.retain(|candidate| !files.iter().any(|file| overlaps(candidate, &file.path)));
}

pub fn effective_scope_tx(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
    scope: &str,
) -> CoreResult<Vec<String>> {
    let (grants, proposals) = if let Some(a) = assignment {
        let grants = db
            .prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='ACCESS_GRANTED'
            AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id",
            )?
            .query_map((task, a), |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        (grants, proposal_scope(db, task, a)?)
    } else {
        (Vec::new(), Vec::new())
    };
    effective_scope(scope, &grants, &proposals)
}

pub(crate) fn effective_scope(
    scope: &str,
    grants: &[String],
    proposals: &[SharedProposalFile],
) -> CoreResult<Vec<String>> {
    let mut scopes = strings(&serde_json::from_str(scope)?)?;
    for grant in grants {
        scopes.extend(strings(&serde_json::from_str::<Value>(grant)?["added_paths"])?);
    }
    without_proposals(&mut scopes, proposals);
    Ok(scopes
        .into_iter()
        .map(|s| canonical(&s))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}
struct Holding {
    task: String,
    assignment: Option<String>,
    node: String,
    role: String,
    root: Option<String>,
    paths: Vec<String>,
}
impl Holding {
    fn identify(&self, value: &mut Value) {
        value["holder_task"] = json!(self.task);
        value["holder_assignment"] = json!(self.assignment);
        value["holder_node"] = json!(self.node);
        value["holder_role"] = json!(self.role);
    }
}
/// The write scopes other work must not overlap. A node holds its files while its
/// task is unfinished and its worker may still write: never for a finished
/// (completed, cancelled or failed) task or one being deleted, whose channels are
/// revoked and whose nodes are never claimed again, and never for an attempt whose
/// every delegation row is terminated with no reservation left unreleased. Rows
/// written by earlier builds are read the same way.
fn holdings_tx(db: &Connection) -> CoreResult<Vec<Holding>> {
    let rows=db.prepare("SELECT n.task_id,n.assignment_ref,n.scope_json,n.role,n.stage,n.revision,n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
        WHERE t.state NOT IN ('COMPLETED','CANCELLED','FAILED')
        AND EXISTS(SELECT 1 FROM tasks b WHERE b.id=n.task_id)
        AND NOT EXISTS(SELECT 1 FROM pending_deletions d WHERE d.task_id=n.task_id)
        AND NOT (n.assignment_ref IS NOT NULL
            AND EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref)
            AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                AND p.status!='terminated')
            AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations a ON a.attempt_id=p.attempt_id
                WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref AND a.state IN ('reserved','ambiguous')))
        AND (n.assignment_ref IS NOT NULL OR n.revision=t.revision)
        AND (n.assignment_ref IS NULL OR NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=n.task_id
            AND e.type='WORKER_RELEASED' AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref))
        AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations r ON r.attempt_id=p.attempt_id
            AND r.kind='worker' AND r.state='released' WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
            AND NOT EXISTS(SELECT 1 FROM capacity_reservations a WHERE a.attempt_id=p.attempt_id AND a.state IN ('reserved','ambiguous')))
        AND ((n.status='running' AND t.state IN ('EXECUTING','REVIEWING')) OR EXISTS(
            SELECT 1 FROM delegation_provisioning p WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref))")?
        .query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,r.get::<_,i64>(5)?,r.get::<_,String>(6)?)))?
        .collect::<Result<Vec<_>,_>>()?;
    let mut out = Vec::new();
    for (task, a, scope, role, stage, revision, node) in rows {
        if let Some(assignment) = a.as_deref() {
            if waits::write_scope::yielded(db, &task, assignment)? {
                continue;
            }
        }
        if !node_read_only(db, &task, revision, &node, &role, &stage)? {
            use crate::workspace::worktrees::assignments;
            let logical_root = root_tx(db, &task)?;
            let isolated = a
                .as_deref()
                .map(|assignment| assignments::root_on(db, &task, assignment))
                .transpose()?
                .flatten();
            let root = match isolated {
                Some(path) => Some(
                    path.into_os_string()
                        .into_string()
                        .map_err(|_| crate::CoreError::Refused("invalid_project"))?,
                ),
                None if a
                    .as_deref()
                    .map(|assignment| assignments::selected(db, &task, assignment))
                    .transpose()?
                    .unwrap_or(false) =>
                {
                    None
                }
                None => Some(logical_root.clone()),
            };
            out.push(Holding {
                paths: absolute(
                    &logical_root,
                    &effective_scope_tx(db, &task, a.as_deref(), &scope)?,
                ),
                task,
                assignment: a,
                node,
                role,
                root,
            });
        }
    }
    Ok(out)
}
pub fn snapshot_verification_only(db: &Connection, task: &str) -> CoreResult<bool> {
    let Some(plan) = crate::lifecycle::plan::plan_in_force(db, task)? else {
        return Ok(false);
    };
    let Some(commands) = plan["verification"].as_array() else {
        return Ok(false);
    };
    Ok(!commands.is_empty()
        && commands
            .iter()
            .all(|argv| argv[0] == "cortex-verify-container"))
}

pub(crate) fn verification_reacquires_checkout(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(snapshot_verification_only(db, task)? || scoped_verification_inputs(db, task)?.is_some())
}

enum ReviewCheckout {
    Entry,
    Holder,
}

fn review_paths(
    db: &Connection,
    task: &str,
    root: &str,
    state: &str,
    revision: i64,
    purpose: ReviewCheckout,
) -> CoreResult<Vec<String>> {
    let checkout = || vec![root.to_owned()];
    match state {
        "REVIEWING" => {
            let review: Option<(String, Option<String>, bool)> = db
                .query_row(
                    "SELECT n.node_id, n.assignment_ref, coalesce((
                        SELECT coalesce(json_extract(e.payload_json,'$.binding'),'checkout')='checkout'
                        FROM runtime_events e WHERE e.task_id=n.task_id AND e.type='REVIEW_STARTED'
                        AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
                        ORDER BY e.id DESC LIMIT 1
                     ),0) FROM runtime_nodes n
                     WHERE n.task_id=? AND n.revision=? AND n.stage='review'
                     ORDER BY n.rowid DESC LIMIT 1",
                    (task, revision),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((node, assignment, checkout_bound)) = review {
                if let Some(assignment) = &assignment {
                    if crate::workspace::worktrees::assignments::review_bound(db, task, assignment)?
                    {
                        return Ok(Vec::new());
                    }
                }
                if sprint_planning::is_plan_review(&node) {
                    if matches!(purpose, ReviewCheckout::Entry) {
                        return Ok(Vec::new());
                    }
                    let verified: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
                         AND type='VERIFICATION_PASSED' AND json_extract(payload_json,'$.revision')=?)",
                        (task, revision),
                        |r| r.get(0),
                    )?;
                    return Ok(
                        if verified && !sprint_planning::uses_runtime_verification(db, task)? {
                            checkout()
                        } else {
                            Vec::new()
                        },
                    );
                }
                if checkout_bound {
                    // A live review bound to the whole checkout keeps holding it, so
                    // no new writer changes what it binds. Admitting it waits only
                    // for writers under the task's declared scopes.
                    if matches!(purpose, ReviewCheckout::Entry) {
                        if let Some(paths) = declared_review_hold(db, task, root)? {
                            return Ok(paths);
                        }
                    }
                    return Ok(checkout());
                }
                if let Some(assignment) = assignment {
                    if let Some(paths) =
                        crate::lifecycle::completion::review_bound_files(db, task, &assignment)?
                    {
                        return Ok(absolute(root, &paths));
                    }
                }
            }
        }
        // The container route refuses unrecognized shapes before launching and
        // checks sealed inputs independently of the live writer. Mixed plans
        // keep the normal checkout hold for their opaque host commands.
        "VERIFYING" if snapshot_verification_only(db, task)? => return Ok(Vec::new()),
        "VERIFYING" => {
            if sprint_planning::uses_runtime_verification(db, task)? {
                return Ok(Vec::new());
            }
            if let Some(mut paths) = scoped_verification_inputs(db, task)? {
                if scoped_verification_fallback(db, task, revision)?
                    || scoped_verification::unsealed_verification_active(db, task, revision)?
                {
                    return Ok(checkout());
                }
                if let Some(reviewed) =
                    crate::lifecycle::completion::scoped_verification_review_paths(db, task)?
                {
                    paths.extend(reviewed);
                    paths.sort_unstable();
                    paths.dedup();
                    return Ok(absolute(root, &paths));
                }
            }
            return Ok(checkout());
        }
        // Host commands and reconciliation may read any part of the checkout.
        "RECONCILING" | "ANSWER_READY" => {
            return Ok(if sprint_planning::uses_runtime_verification(db, task)? {
                Vec::new()
            } else {
                checkout()
            });
        }
        _ => {}
    }
    if sprint_planning::enabled(db, task)? {
        return Ok(Vec::new());
    }
    Ok(match reconciliation::review_lease_files(db, task)? {
        Some(paths) => absolute(root, &paths.into_iter().collect::<Vec<_>>()),
        None => declared_review_hold(db, task, root)?.unwrap_or_else(checkout),
    })
}

/// The narrowest hold of a review without a complete file-level binding: each
/// scope the task's execution nodes declared, a pattern cut back to its literal
/// directory. `None` keeps the checkout root: a node declared no scope or the
/// whole project, a pattern has no literal directory, or the plan hands its
/// review a private copy (`private_handoff_review`).
fn declared_review_hold(
    db: &Connection,
    task: &str,
    root: &str,
) -> CoreResult<Option<Vec<String>>> {
    if crate::lifecycle::plan::plan_in_force(db, task)?
        .is_some_and(|plan| plan.get("private_handoff_review").is_some())
    {
        return Ok(None);
    }
    let Some(scopes) = reconciliation::declared_execution_scopes(db, task)? else {
        return Ok(None);
    };
    let mut held = BTreeSet::new();
    for scope in scopes {
        let literal = match scope.find(['*', '?', '[']) {
            None => scope,
            Some(glob) => match scope[..glob].rfind('/') {
                Some(end) => scope[..end].to_owned(),
                None => return Ok(None),
            },
        };
        held.insert(literal);
    }
    Ok(Some(absolute(root, &held.into_iter().collect::<Vec<_>>())))
}

/// A live writer of a scoped result can still alter its canonical paths,
/// including through later integration of an isolated checkout.
pub(crate) fn outcome_write_pending(
    db: &Connection,
    task: &str,
    scope: &[String],
) -> CoreResult<bool> {
    Ok(outcome_write_conflict(db, &root_tx(db, task)?, scope, &holdings_tx(db)?)?.is_some())
}

fn outcome_write_conflict(
    db: &Connection,
    root: &str,
    scope: &[String],
    holdings: &[Holding],
) -> CoreResult<Option<Value>> {
    let paths = absolute(root, scope);
    if let Some(task) =
        crate::workspace::worktrees::assignments::integration_overlaps(db, root, |changed| {
            paths
                .iter()
                .any(|path| scope_intersects_literal(path, changed))
        })?
    {
        return Ok(Some(
            json!({"holder_task":task,"paths":paths,"integration":true}),
        ));
    }
    if let Some(held) = owner_blocker_tx(db, root, &paths)? {
        return Ok(Some(
            json!({"reason":"owner_file_lease_held","paths":[held.path],
            "retry_after_ms":held.remaining_ms}),
        ));
    }
    for holding in holdings {
        let Some(held_root) = holding.root.as_deref() else {
            continue;
        };
        if held_root != root && root_tx(db, &holding.task)? != root {
            continue;
        }
        let held = absolute(held_root, scope);
        if let Some(path) = held
            .iter()
            .find(|path| holding.paths.iter().any(|writer| overlaps(writer, path)))
        {
            let mut conflict = json!({"paths":[path]});
            holding.identify(&mut conflict);
            return Ok(Some(conflict));
        }
    }
    Ok(None)
}

fn scoped_review_holder(
    db: &Connection,
    root: &str,
    paths: &[String],
) -> CoreResult<Option<(String, Vec<String>)>> {
    let mut query = db.prepare(
        "SELECT n.task_id,p.value FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         JOIN tasks b ON b.id=t.task_id LEFT JOIN task_workspaces w ON w.task_id=t.task_id,
              json_each(n.scope_json) p
         WHERE t.state='EXECUTING' AND n.revision=t.revision AND n.stage='outcome_review'
           AND n.status='running' AND coalesce(w.workspace_root,b.project_root)=?",
    )?;
    let rows = query.query_map([root], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (task, relative) = row?;
        let path = Path::new(root).join(relative);
        if paths.iter().any(|scope| overlaps_file(scope, &path)) {
            return Ok(Some((task, vec![path.to_string_lossy().into_owned()])));
        }
    }
    Ok(None)
}

/// Check for an overlapping review input or full-checkout verification hold.
pub(crate) fn review_holder_tx(
    db: &Connection,
    task: &str,
    paths: &[String],
) -> CoreResult<Option<(String, Vec<String>)>> {
    let root = root_tx(db, task)?;
    if let Some(holder) = scoped_review_holder(db, &root, paths)? {
        return Ok(Some(holder));
    }
    review_holders(db, Some(task), &root, None, None, |held| {
        paths.iter().any(|scope| overlaps_file(scope, held))
    })
}

fn review_holder_for_node(
    db: &Connection,
    task: &str,
    node: &str,
    root: &str,
    paths: &[String],
) -> CoreResult<Option<(String, Vec<String>)>> {
    review_holders(db, Some(task), root, None, Some(node), |held| {
        paths.iter().any(|scope| overlaps_file(scope, held))
    })
}

/// Whether an independent task prevents a claim in the ordinary checkout.
/// Integration independently rechecks the destination before applying.
pub(crate) fn ordinary_isolation_blocker(
    db: &Connection,
    task: &str,
    node: &str,
    root: &str,
    scope: &[String],
) -> CoreResult<bool> {
    let paths = absolute(root, scope);
    if scoped_review_holder(db, root, &paths)?.is_some_and(|(holder, _)| holder != task)
        || review_holder_for_node(db, task, node, root, &paths)?.is_some()
        || crate::workspace::worktrees::assignments::integration_overlaps(db, root, |changed| {
            paths
                .iter()
                .any(|path| scope_intersects_literal(path, changed))
        })?
        .is_some()
    {
        return Ok(true);
    }
    for holding in holdings_tx(db)? {
        if holding.task != task
            && paths
                .iter()
                .any(|path| holding.paths.iter().any(|held| overlaps(path, held)))
            && root_tx(db, &holding.task)? == root
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn review_holders(
    db: &Connection,
    task: Option<&str>,
    root: &str,
    expanding: Option<&Holding>,
    beneficiary_node: Option<&str>,
    overlaps: impl Fn(&Path) -> bool,
) -> CoreResult<Option<(String, Vec<String>)>> {
    let mut query = db.prepare("SELECT t.task_id,t.state,t.revision FROM runtime_tasks t JOIN tasks b ON b.id=t.task_id
        LEFT JOIN task_workspaces w ON w.task_id=t.task_id
        WHERE t.task_id IS NOT ? AND coalesce(w.workspace_root,b.project_root)=?
        AND (t.state='VERIFYING' OR (t.state='REVIEWING' AND NOT EXISTS(
            SELECT 1 FROM runtime_nodes n WHERE n.rowid=(SELECT max(r.rowid) FROM runtime_nodes r
                WHERE r.task_id=t.task_id AND r.revision=t.revision AND r.stage='review')
            AND n.status='failed' AND EXISTS(SELECT 1 FROM runtime_events f
                WHERE f.task_id=t.task_id AND f.type='FAILURE_CLASSIFIED'
                AND json_extract(f.payload_json,'$.assignment_ref')=n.assignment_ref
                AND json_extract(f.payload_json,'$.class')='access')
            AND NOT EXISTS(SELECT 1 FROM capacity_reservations c
                WHERE c.task_id=t.task_id AND c.assignment_ref=n.assignment_ref AND c.state!='released')
        )) OR (t.state IN ('RECONCILING','ANSWER_READY')
          AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=t.task_id
            AND e.type='VERIFICATION_PASSED' AND json_extract(e.payload_json,'$.revision')=t.revision)) OR (t.state='EXECUTING'
          AND EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=t.task_id AND n.revision=t.revision)
          AND NOT EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=t.task_id AND n.revision=t.revision AND n.status!='completed')))
        AND NOT EXISTS(SELECT 1 FROM pending_deletions d WHERE d.task_id=t.task_id)
        ORDER BY t.task_id")?;
    let rows = query.query_map((task, root), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (candidate, state, revision) = row?;
        if state == "EXECUTING" {
            // These writers must integrate before review can bind the
            // destination. Reserving it here can deadlock two integrations.
            if crate::workspace::worktrees::assignments::ordinary_unsettled(db, &candidate)? {
                continue;
            }
            if let Some(task) = task {
                if crate::workspace::worktrees::assignments::sprint::review_waits_on_batch(
                    db, &candidate, task,
                )? {
                    continue;
                }
            }
        }
        let held = review_paths(
            db,
            &candidate,
            root,
            &state,
            revision,
            ReviewCheckout::Holder,
        )?;
        let overlapping: Vec<_> = held
            .iter()
            .filter(|file| overlaps(Path::new(file)))
            .cloned()
            .collect();
        if overlapping.is_empty() {
            continue;
        }
        // The destination is already reserved by this integration's committed
        // intent. A newly queued review must wait for that intent to settle.
        if let Some(task) = task {
            if crate::workspace::worktrees::assignments::integration_holder(db, root)?.as_deref()
                == Some(task)
                && review_not_admitted(db, &candidate, &state, revision)?
            {
                continue;
            }
        }
        // A queued review has priority over new writers. It cannot require
        // an existing writer to release the very scope it is waiting for
        // before that writer may request more paths. Review admission still
        // checks the writer's full effective scope in its own transaction.
        if let (Some(task), Some(node)) = (task, beneficiary_node) {
            // A review whose pending inputs overlap the approved handoff
            // is waiting for that earlier reservation too.
            if (peer_yield::ready_beneficiary(db, task, node)?
                || peer_task_wait::waits_for(db, &candidate, task)?)
                && review_not_admitted(db, &candidate, &state, revision)?
            {
                continue;
            }
        }
        if expanding.is_some_and(|writer| {
            writer.root.as_deref() == Some(root)
                && held.iter().any(|file| {
                    writer
                        .paths
                        .iter()
                        .any(|scope| overlaps_file(scope, Path::new(file)))
                })
        }) && review_not_admitted(db, &candidate, &state, revision)?
        {
            continue;
        }
        return Ok(Some((candidate, overlapping)));
    }
    Ok(None)
}

fn review_not_admitted(
    db: &Connection,
    task: &str,
    state: &str,
    revision: i64,
) -> CoreResult<bool> {
    if state == "VERIFYING" {
        if scoped_verification_fallback(db, task, revision)?
            && !scoped_verification::unsealed_verification_active(db, task, revision)?
        {
            // A sealed predecessor can still be awaiting settlement. Its
            // isolated input did not require a full reservation.
            return Ok(true);
        }
        return Ok(db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM runtime_requests i
             WHERE i.task_id=?1 AND i.actor='native-verifier'
               AND i.operation='native_verification_intent'
               AND json_extract(i.result_json,'$.revision')=?2
               AND NOT EXISTS(SELECT 1 FROM runtime_requests f WHERE f.task_id=i.task_id
                   AND f.actor='native-verifier-finish' AND f.request_key=i.request_key
                   AND f.operation='native_verification_finished'))",
            (task, revision),
            |row| row.get(0),
        )?);
    }
    if matches!(state, "RECONCILING" | "ANSWER_READY")
        && verification_reacquires_checkout(db, task)?
    {
        // Isolated verification can finish while a canonical writer is still
        // active. That earlier writer must be able to finish or expand its scope.
        return Ok(true);
    }
    if !matches!(state, "EXECUTING" | "REVIEWING") {
        return Ok(false);
    }
    // review_holders selects EXECUTING only after all current nodes complete.
    Ok(db.query_row(
        "SELECT (?3='EXECUTING' OR EXISTS(SELECT 1 FROM runtime_nodes pending
         WHERE pending.rowid=(SELECT max(n.rowid) FROM runtime_nodes n
             WHERE n.task_id=?1 AND n.revision=?2 AND n.stage='review')
         AND pending.status='pending' AND pending.assignment_ref IS NULL))
         AND NOT EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=?1
             AND n.stage='review' AND (n.status='running' OR EXISTS(
                 SELECT 1 FROM capacity_reservations c WHERE c.task_id=n.task_id
                   AND c.assignment_ref=n.assignment_ref AND c.state!='released')))",
        (task, revision, state),
        |row| row.get(0),
    )?)
}

/// Integration changes the shared checkout. Reuse its review and writer
/// reservations and check every path against a live owner file lease.
pub(crate) fn require_assignment_integration(
    db: &Connection,
    task: &str,
    root: &str,
    scope: &[String],
) -> CoreResult<()> {
    if root_tx(db, task)? != root
        || review_holder_tx(db, task, &absolute(root, scope))?.is_some()
        || integration_blocks_paths(db, task, root, &absolute(root, scope))?
        || holdings_tx(db)?
            .iter()
            .any(|h| h.root.as_deref() == Some(root))
        || owner_blocker_tx(db, root, &absolute(root, scope))?.is_some()
    {
        return crate::error::refuse("assignment_worktree_target_busy");
    }
    Ok(())
}

/// Ordinary integration verifies and applies only these concrete paths.
pub(crate) fn require_ordinary_assignment_integration(
    db: &Connection,
    task: &str,
    root: &str,
    scope: &[String],
) -> CoreResult<()> {
    let paths = absolute(root, scope);
    if root_tx(db, task)? != root
        || review_holder_tx(db, task, &paths)?.is_some()
        || integration_blocks_paths(db, task, root, &paths)?
        || holdings_tx(db)?.iter().any(|holding| {
            holding.root.as_deref() == Some(root)
                && holding.paths.iter().any(|held| {
                    paths
                        .iter()
                        .any(|path| scope_intersects_literal(held, Path::new(path)))
                })
        })
        || owner_blocker_tx(db, root, &paths)?.is_some()
    {
        return crate::error::refuse("assignment_worktree_target_busy");
    }
    Ok(())
}

/// The holder of each of these concrete paths that an ordinary integration may not
/// change now: an overlapping review or verification reservation, another
/// integration, a writer's held scope (each named by its task) or an owner file lease
/// (`owner`). Paths nobody holds are absent, so the free ones can transfer while the
/// held ones wait. A changed destination root is busy as a whole.
pub(crate) fn ordinary_integration_holders(
    db: &Connection,
    task: &str,
    root: &str,
    scope: &[String],
) -> CoreResult<std::collections::BTreeMap<String, String>> {
    let mut held = std::collections::BTreeMap::new();
    if require_ordinary_assignment_integration(db, task, root, scope).is_ok() {
        return Ok(held);
    }
    if root_tx(db, task)? != root {
        return crate::error::refuse("assignment_worktree_target_busy");
    }
    let holdings = holdings_tx(db)?;
    for relative in scope {
        let paths = absolute(root, std::slice::from_ref(relative));
        let holder = if let Some((holder, _)) = review_holder_tx(db, task, &paths)? {
            Some(holder)
        } else if let Some(holder) =
            crate::workspace::worktrees::assignments::integration_overlaps_except(
                db,
                root,
                Some(task),
                |changed| scope_intersects_literal(&paths[0], changed),
            )?
        {
            Some(holder)
        } else if let Some(holding) = holdings.iter().find(|holding| {
            holding.root.as_deref() == Some(root)
                && holding
                    .paths
                    .iter()
                    .any(|held| scope_intersects_literal(held, Path::new(&paths[0])))
        }) {
            Some(holding.task.clone())
        } else if owner_blocker_tx(db, root, &paths)?.is_some() {
            Some("owner".to_owned())
        } else {
            None
        };
        if let Some(holder) = holder {
            held.insert(relative.clone(), holder);
        }
    }
    Ok(held)
}

fn integration_blocks_paths(
    db: &Connection,
    task: &str,
    root: &str,
    paths: &[String],
) -> CoreResult<bool> {
    Ok(
        crate::workspace::worktrees::assignments::integration_overlaps_except(
            db,
            root,
            Some(task),
            |changed| {
                paths
                    .iter()
                    .any(|path| scope_intersects_literal(path, changed))
            },
        )?
        .is_some(),
    )
}

/// Check before entering review, in the transaction that reserves its inputs.
pub fn review_writer_tx(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let (state, revision): (String, i64) = db.query_row(
        "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let root = root_tx(db, task)?;
    let paths = review_paths(db, task, &root, &state, revision, ReviewCheckout::Entry)?;
    if state == "EXECUTING" {
        if let Some(peer) = crate::workspace::worktrees::assignments::sprint::review_peer(db, task)?
        {
            return Ok(Some(
                json!({"node":"review","holder_task":peer,"paths":[],"sprint_settlement":true}),
            ));
        }
    }
    if paths.is_empty() {
        return Ok(None);
    }
    if let Some((holder, paths)) = peer_yield::blocking(db, task, None, &root, &paths)? {
        return Ok(Some(
            json!({"node":"review","holder_task":holder,"paths":paths}),
        ));
    }
    if let Some(holder) =
        crate::workspace::worktrees::assignments::integration_overlaps(db, &root, |changed| {
            paths
                .iter()
                .any(|path| scope_intersects_literal(path, changed))
        })?
    {
        return Ok(Some(
            json!({"node":"review","holder_task":holder,"paths":[root]}),
        ));
    }
    if let Some(held) = leases::scheduler_blocker(db, Path::new(&root), |lease_root, path| {
        let file = lease_root.join(path.as_str());
        paths
            .iter()
            .map(Path::new)
            .any(|p| file.starts_with(p) || p.starts_with(&file))
    })? {
        return Ok(Some(
            json!({"node":"review","reason":"owner_file_lease_held",
            "paths":[held.path],"retry_after_ms":held.remaining_ms}),
        ));
    }
    for h in holdings_tx(db)? {
        if h.task != task && h.root.as_deref() == Some(&root) {
            let overlapping: Vec<_> = paths
                .iter()
                .filter(|file| {
                    h.paths
                        .iter()
                        .any(|scope| overlaps_file(scope, Path::new(file)))
                })
                .collect();
            if !overlapping.is_empty() {
                let mut conflict = json!({"node":"review","paths":overlapping});
                h.identify(&mut conflict);
                return Ok(Some(conflict));
            }
        }
    }
    // After a rejected snapshot or repeated external drift, an incomplete
    // binding still needs a quiet checkout. For an exact lease the checks
    // above already excluded writers of every bound path.
    if matches!(state.as_str(), "EXECUTING" | "REVIEWING") {
        let external_drift = crate::lifecycle::review::external_drift_exhausted(db, task)?;
        let deferred: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
                AND type='REVIEW_WORKTREE_DEFERRED' AND json_extract(payload_json,'$.revision')=?)",
            (task, revision),
            |row| row.get(0),
        )?;
        if external_drift || deferred {
            if reconciliation::review_lease_files(db, task)?.is_some_and(|files| {
                !files.is_empty()
                    && absolute(&root, &files.into_iter().collect::<Vec<_>>()) == paths
            }) {
                return Ok(None);
            }
            if let Some(h) = holdings_tx(db)?
                .into_iter()
                .find(|h| h.task != task && h.root.as_deref() == Some(&root))
            {
                let reason = if external_drift {
                    "external_drift_quiet_checkout"
                } else {
                    "deferred_review_quiet_checkout"
                };
                let mut conflict = json!({"node":"review","reason":reason,"paths":[]});
                h.identify(&mut conflict);
                return Ok(Some(conflict));
            }
        }
    }
    Ok(None)
}

/// A reviewer in a private checkout can work while a canonical writer is
/// active. Owner leases and other ordering barriers use their normal admission.
pub fn review_snapshot_candidate(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(review_snapshot_selection(db, task)?.is_some())
}

pub(super) enum ReviewSnapshot {
    Initial,
    Retry {
        deferral: i64,
        changed: &'static str,
    },
}

pub(super) fn review_snapshot_selection(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<ReviewSnapshot>> {
    let (state, revision): (String, i64) = db.query_row(
        "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !matches!(state.as_str(), "EXECUTING" | "REVIEWING")
        || sprint_planning::enabled(db, task)?
        || crate::lifecycle::plan::plan_in_force(db, task)?
            .is_some_and(|p| p.get("private_handoff_review").is_some())
    {
        return Ok(None);
    }
    let root = root_tx(db, task)?;
    if !Path::new(&root).join(".git").exists() {
        return Ok(None);
    }
    let (deferrals, last, reason, had_writer): (i64, i64, String, bool) = db.query_row(
        "SELECT count(*), coalesce(max(id),0), coalesce(max(json_extract(payload_json,'$.reason')),''),
                coalesce(max(json_extract(payload_json,'$.canonical_writer_active')),0)
         FROM runtime_events WHERE task_id=? AND actor='runtime'
           AND type='REVIEW_WORKTREE_DEFERRED' AND json_extract(payload_json,'$.revision')=?",
        (task, revision),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    if deferrals > 1 {
        return Ok(None);
    }
    if deferrals == 1 && reason != "review_worktree_source_changed" {
        // A failed comparison cannot be retried on the same inputs. Require a
        // quiet checkout, an exhausted live review and an observed transition.
        // A selection spends this retry even if the new copy is never launched.
        if !matches!(
            reason.as_str(),
            "review_snapshot_inventory_mismatch" | "review_snapshot_bound_paths_mismatch"
        ) || review_writer_tx(db, task)?.is_some()
            || shared_checkout_active_tx(db, task, &root)?
            || !crate::lifecycle::review::external_drift_exhausted(db, task)?
        {
            return Ok(None);
        }
        let (spent, unstable_since): (bool, bool) = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime' AND id>?2
                AND (type='TASK_REOPENED' OR (type='REVIEW_WORKTREE_SELECTED'
                     AND json_extract(payload_json,'$.revision')=?3))),
              EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime' AND id>?2
                AND type='REVIEW_REVISION_UNSTABLE' AND json_extract(payload_json,'$.drift')='external')",
            (task, last, revision),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if spent || !(had_writer || unstable_since) {
            return Ok(None);
        }
        return Ok(Some(ReviewSnapshot::Retry {
            deferral: last,
            changed: if had_writer {
                "canonical_writer_released"
            } else {
                "live_review_became_unstable"
            },
        }));
    }
    // An exact lease allows a disjoint writer to start after this claim. Freeze
    // the initial input before that race. An owner lease or sprint settlement
    // still blocks admission, and retries still require observed contention.
    let eligible = if let Some(blocker) = review_writer_tx(db, task)? {
        blocker["holder_assignment"].is_string()
    } else {
        (deferrals == 0
            && reconciliation::review_lease_files(db, task)?.is_some_and(|files| !files.is_empty()))
            || shared_checkout_active_tx(db, task, &root)?
            || crate::lifecycle::review::external_drift_exhausted(db, task)?
    };
    Ok(eligible.then_some(if deferrals == 1 {
        ReviewSnapshot::Retry {
            deferral: last,
            changed: "review_worktree_source_changed",
        }
    } else {
        ReviewSnapshot::Initial
    }))
}

pub(crate) fn canonical_writer_active_tx(db: &Connection, task: &str) -> CoreResult<bool> {
    shared_checkout_active_tx(db, task, &root_tx(db, task)?)
}

/// Whether another task holds a running writer in this same checkout and may
/// change files while this task is reviewed. The reviewer then reads a frozen
/// private copy of the reviewed state, so the other task's edits never change what
/// it reads. A writer in its own isolated checkout holds another root.
fn shared_checkout_active_tx(db: &Connection, task: &str, root: &str) -> CoreResult<bool> {
    Ok(holdings_tx(db)?
        .iter()
        .any(|h| h.task != task && h.root.as_deref() == Some(root)))
}
/// Explain contention at intake. Reservations are still granted by the
/// transactional claim path because a current holder can change at any time.
pub fn plan_scope_warnings(db: &Connection, task: &str, plan: &Value) -> CoreResult<Vec<Value>> {
    let root = root_tx(db, task)?;
    let holdings = holdings_tx(db)?;
    let Some(nodes) = plan["tasks"].as_array() else {
        return Ok(Vec::new());
    };
    let dependencies: std::collections::BTreeMap<&str, Vec<&str>> = nodes
        .iter()
        .filter_map(|n| {
            Some((
                n["id"].as_str()?,
                n["dependencies"]
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect(),
            ))
        })
        .collect();
    let ancestors = |node| {
        let mut pending = vec![node];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if seen.insert(id) {
                pending.extend(dependencies.get(id).into_iter().flatten().copied());
            }
        }
        seen
    };
    let mut writers = Vec::new();
    let mut warnings = Vec::new();
    let mut omitted = 0;
    let mut warn = |warning| {
        if warnings.len() < 64 {
            warnings.push(warning);
        } else {
            omitted += 1;
        }
    };
    for node in nodes.iter().filter(|n| !plan_node_read_only(n)) {
        let id = node["id"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_plan_node"))?;
        let scope = strings(&node["scope"])?;
        let paths = absolute(&root, &scope);
        if let Some(held) = owner_blocker_tx(db, &root, &paths)? {
            warn(json!({"reason":"owner_file_lease_held","node":id,"paths":[held.path]}));
        }
        if let Some((holder, _)) = review_holder_tx(db, task, &paths)? {
            warn(json!({"reason":"checkout_review_held","node":id,"holder_task":holder}));
        }
        if let Some(holder) = holdings.iter().find(|h| {
            h.task != task && paths.iter().any(|a| h.paths.iter().any(|b| overlaps(a, b)))
        }) {
            warn(json!({"reason":"write_scope_held","node":id,"holder_task":holder.task}));
        }
        let scopes = scope
            .into_iter()
            .map(|s| {
                let prefix = scope_prefix(&s);
                (s, prefix)
            })
            .collect::<Vec<_>>();
        writers.push((id, scopes, ancestors(id)));
    }
    for (index, (id, scope, parents)) in writers.iter().enumerate() {
        for (peer, other, peer_parents) in &writers[..index] {
            if parents.contains(peer) || peer_parents.contains(id) {
                continue;
            }
            if let Some((left, right)) = scope.iter().find_map(|(left, prefix)| {
                other
                    .iter()
                    .find(|(_, other)| prefix_overlaps(prefix, other))
                    .map(|(right, _)| (left, right))
            }) {
                warn(json!({"reason":"independent_write_scope_overlap",
                    "node":id,"peer_node":peer,"paths":[left,right]}));
            }
        }
    }
    if omitted != 0 {
        warnings.push(json!({"reason":"additional_scope_warnings","count":omitted}));
    }
    Ok(warnings)
}
fn pending_tx(db: &Connection) -> CoreResult<Vec<Value>> {
    let tasks = db
        .prepare("SELECT DISTINCT task_id FROM runtime_events WHERE type='WORKER_WAIT_CHANGED'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for task in tasks {
        for w in waits::projection_tx(db, &task)? {
            if w["kind"] == "access"
                && w["status"] == "open"
                && w["reason"] == "active_writer_conflict"
                && waits::valid_tx(db, &w)?
            {
                out.push(w);
            }
        }
    }
    out.sort_by_key(|w| w["created_at"].as_str().unwrap_or("").to_owned());
    Ok(out)
}
/// Peer identities can be disclosed only across the same owner's concrete
/// checkout. Logical scope reservations alone may span isolated worktrees.
fn coordinates_with(
    db: &Connection,
    h: &Holding,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    use crate::workspace::worktrees::assignments;
    let task_root = root_tx(db, task)?;
    let root = assignments::root_on(db, task, assignment)?;
    if root.is_none() && assignments::selected(db, task, assignment)? {
        return Ok(false);
    }
    let root = root
        .as_deref()
        .map(std::path::Path::to_str)
        .unwrap_or(Some(task_root.as_str()));
    let Some(holding_assignment) = h.assignment.as_deref() else {
        return Ok(false);
    };
    if root.is_none() || h.root.as_deref() != root {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_owners a JOIN task_owners b ON a.owner_ref=b.owner_ref
         WHERE a.task_id=?1 AND b.task_id=?2 AND
         EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
             JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.task_id=n.task_id AND c.attempt_id=p.attempt_id
             WHERE n.task_id=b.task_id AND n.assignment_ref=?3 AND n.revision=t.revision
               AND t.state='EXECUTING' AND n.status='running' AND n.result_json IS NULL
               AND p.status='ready' AND p.owner_epoch=b.epoch AND c.owner_epoch=b.epoch
               AND c.role='worker' AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?4)) AND
         (SELECT d.project_id FROM workspace_executions x JOIN workspace_tasks d
          ON d.task_id=x.task_id AND d.execution_id=x.execution_id WHERE x.runtime_task_id=a.task_id)
         IS
         (SELECT d.project_id FROM workspace_executions x JOIN workspace_tasks d
          ON d.task_id=x.task_id AND d.execution_id=x.execution_id WHERE x.runtime_task_id=b.task_id))",
        (task, &h.task, holding_assignment, crate::now()),
        |r| r.get(0),
    )?)
}

fn access_holders(db: &Connection, wait: &Value, paths: &[String]) -> CoreResult<Vec<Value>> {
    let task = waits::field(wait, "task_id")?;
    let assignment = waits::field(wait, "assignment_ref")?;
    let root = root_tx(db, task)?;
    let mut peers = Vec::new();
    for holder in holdings_tx(db)? {
        if holder.task == task && holder.assignment.as_deref() == Some(assignment) {
            continue;
        }
        let overlap: Vec<_> = paths
            .iter()
            .filter(|path| {
                let path = format!("{}/{}", root.trim_end_matches('/'), canonical(path));
                holder.paths.iter().any(|held| overlaps(&path, held))
            })
            .take(8)
            .collect();
        if !overlap.is_empty() && coordinates_with(db, &holder, task, assignment)? {
            let mut peer = json!({"paths":overlap});
            holder.identify(&mut peer);
            peers.push(peer);
            if peers.len() == 8 {
                break;
            }
        }
    }
    Ok(peers)
}

/// Return bounded, current hand-off notices for a file the holding assignment
/// has just read. The requested path, rather than a peer's scope or text, is
/// the entire file context delivered to this worker.
pub fn shared_file_waiters(
    db: &Connection,
    task: &str,
    assignment: &str,
    path: &str,
) -> CoreResult<Vec<Value>> {
    let path = canonical(path);
    // Narrow the history lookup to this path and the current owner. The
    // latest event check excludes released and superseded requests in SQL.
    let candidates = db.prepare(
        "SELECT e.payload_json FROM task_owners own
         JOIN task_owners peer ON peer.owner_ref=own.owner_ref
         JOIN runtime_events e ON e.task_id=peer.task_id AND e.type='WORKER_WAIT_CHANGED'
         WHERE own.task_id=?1 AND json_extract(e.payload_json,'$.kind')='access'
           AND json_extract(e.payload_json,'$.status')='open'
           AND json_extract(e.payload_json,'$.reason')='active_writer_conflict'
           AND EXISTS(SELECT 1 FROM json_each(e.payload_json,'$.paths') p WHERE p.value=?2)
           AND NOT EXISTS(SELECT 1 FROM runtime_events later WHERE later.task_id=e.task_id
              AND later.type='WORKER_WAIT_CHANGED' AND later.id>e.id
              AND json_extract(later.payload_json,'$.wait_id')=json_extract(e.payload_json,'$.wait_id'))
         ORDER BY e.id DESC LIMIT 32",
    )?.query_map((task, &path), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let Some(holder) = holdings_tx(db)?
        .into_iter()
        .find(|h| h.task == task && h.assignment.as_deref() == Some(assignment))
    else {
        return Ok(Vec::new());
    };
    let path_on = format!("{}/{}", root_tx(db, task)?.trim_end_matches('/'), path);
    if !holder.paths.iter().any(|held| overlaps(&path_on, held)) {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for candidate in candidates {
        let wait: Value = serde_json::from_str(&candidate)?;
        let waiting_task = waits::field(&wait, "task_id")?;
        let waiting_assignment = waits::field(&wait, "assignment_ref")?;
        if (waiting_task == task && waiting_assignment == assignment)
            || !waits::valid_tx(db, &wait)?
            || !coordinates_with(db, &holder, waiting_task, waiting_assignment)?
        {
            continue;
        }
        out.push(json!({"task_id":waiting_task,"assignment_ref":waiting_assignment,"path":path}));
        if out.len() == 8 {
            break;
        }
    }
    Ok(out)
}
/// The owner's write denials in force (lifted ones excluded).
fn denied_tx(db: &Connection, task: &str) -> CoreResult<Vec<String>> {
    crate::lifecycle::steering::denials(db, task)
}
/// Always applied by claim_ready, even when the adapter supplies extra policy.
pub struct NativePolicy {
    pub now_seconds: f64,
}
impl Default for NativePolicy {
    fn default() -> Self {
        Self {
            now_seconds: chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0,
        }
    }
}
/// The last outstanding timed hold on this node. An explicit owner retry
/// supersedes earlier holds. Resume of a runtime infrastructure pause also
/// clears the exhausted node's own delay (including pre-existing stores).
/// Older reports name only the lineage. Use the immediately preceding task
/// event only when it is the retry that produced this pause in the same revision.
/// A manual pause and a sibling's backoff preserve their original deadlines.
/// The claim policy and the driver's timer share this predicate.
fn node_retry_deadline(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<f64>> {
    Ok(db.query_row(
        "SELECT max(json_extract(e.payload_json,'$.retry_not_before'))
         FROM runtime_events e WHERE e.task_id=?1 AND e.type='ASSIGNMENT_RETRIED'
           AND json_extract(e.payload_json,'$.revision')=?2
           AND json_extract(e.payload_json,'$.node')=?3
           AND json_type(e.payload_json,'$.retry_not_before') IN ('real','integer')
           AND e.id>coalesce((SELECT max(o.id) FROM runtime_events o
                 WHERE o.task_id=?1 AND (o.type='OWNER_RETRY_REQUESTED'
                   OR (o.type='OWNER_TASK_RESUMED' AND EXISTS(
                     SELECT 1 FROM runtime_events p WHERE p.task_id=o.task_id
                       AND p.id=json_extract(o.payload_json,'$.runtime_pause')
                       AND p.type='TASK_PAUSED_BY_RUNTIME'
                       AND json_extract(p.payload_json,'$.situation')='worker_infrastructure'
                       AND json_extract(p.payload_json,'$.revision')=?2
                       AND json_extract(p.payload_json,'$.node')=?4
                       AND coalesce(json_extract(p.payload_json,'$.evidence.node_id'),(
                         SELECT CASE WHEN r.type='ASSIGNMENT_RETRIED'
                           AND json_extract(r.payload_json,'$.revision')=?2
                           AND json_extract(r.payload_json,'$.infrastructure_wait')=1
                           AND json_extract(r.payload_json,'$.failure_class')=json_extract(p.payload_json,'$.reason')
                           THEN json_extract(r.payload_json,'$.node') END
                         FROM runtime_events r WHERE r.task_id=p.task_id AND r.id<p.id
                         ORDER BY r.id DESC LIMIT 1))=?3)))),0)",
        (task, revision, node, super::retry::node_base(node)),
        |row| row.get(0),
    )?)
}

/// Inspect dependency-ready nodes without observing their checkout.
pub fn ready_retry_deadline_tx(
    db: &Connection,
    task: &str,
    revision: i64,
    stage: &str,
    now: f64,
) -> CoreResult<Option<f64>> {
    let graph = super::ready_graph(db, task, revision, stage)?;
    let mut earliest = None;
    for node in graph.ready {
        if let Some(due) = node_retry_deadline(db, task, revision, &node)?
            .filter(|due| due.is_finite() && *due > now)
        {
            earliest = Some(earliest.map_or(due, |current| due.min(current)));
        }
    }
    Ok(earliest)
}

impl SchedulingPolicy for NativePolicy {
    fn may_claim(&self, db: &Transaction<'_>, task: &str, node: &str) -> CoreResult<bool> {
        self.may_claim_scoped(db, task, node, ClaimCheckout::Canonical, &[])
    }
}

#[derive(Clone, Copy)]
enum ClaimCheckout<'a> {
    Canonical,
    Isolated { shared_peer: Option<&'a str> },
    OrdinaryIsolation,
}

impl NativePolicy {
    pub(crate) fn may_claim_with_checkout(
        &self,
        db: &Transaction<'_>,
        task: &str,
        node: &str,
        shared_peer: Option<&str>,
    ) -> CoreResult<bool> {
        self.may_claim_scoped(db, task, node, ClaimCheckout::Isolated { shared_peer }, &[])
    }

    pub(crate) fn may_claim_ordinary_isolation(
        &self,
        db: &Transaction<'_>,
        task: &str,
        node: &str,
    ) -> CoreResult<bool> {
        self.may_claim_scoped(db, task, node, ClaimCheckout::OrdinaryIsolation, &[])
    }

    pub(crate) fn may_claim_with_proposals(
        &self,
        db: &Transaction<'_>,
        task: &str,
        node: &str,
        files: &[SharedProposalFile],
    ) -> CoreResult<bool> {
        self.may_claim_scoped(db, task, node, ClaimCheckout::Canonical, files)
    }

    fn may_claim_scoped(
        &self,
        db: &Transaction<'_>,
        task: &str,
        node: &str,
        checkout: ClaimCheckout<'_>,
        proposals: &[SharedProposalFile],
    ) -> CoreResult<bool> {
        let isolated = !matches!(checkout, ClaimCheckout::Canonical);
        let (role,stage,scope,assignment,revision):(String,String,String,Option<String>,i64)=db.query_row(
            "SELECT role,stage,scope_json,assignment_ref,revision FROM runtime_nodes WHERE task_id=? AND revision=(SELECT revision FROM runtime_tasks WHERE task_id=?) AND node_id=?",
            (task,task,node),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
        if super::retry::exhausted(db, task, revision, node)?
            || node_retry_deadline(db, task, revision, node)?
                .is_some_and(|due| due.is_finite() && due > self.now_seconds)
        {
            return Ok(false);
        }
        if stage == "review" {
            return Ok(review_writer_tx(db, task)?.is_none());
        }
        if stage == crate::lifecycle::outcome_review::STAGE {
            let scope = strings(&serde_json::from_str(&scope)?)?;
            return Ok(!outcome_write_pending(db, task, &scope)?);
        }
        if node_read_only(db, task, revision, node, &role, &stage)? {
            return Ok(true);
        }
        let mut scope = effective_scope_tx(db, task, assignment.as_deref(), &scope)?;
        without_proposals(&mut scope, proposals);
        let denied = denied_tx(db, task)?;
        if scope.iter().any(|a| denied.iter().any(|b| overlaps(a, b))) {
            return Ok(false);
        }
        let root = root_tx(db, task)?;
        let paths = absolute(&root, &scope);
        if !isolated
            && crate::workspace::worktrees::assignments::integration_overlaps(
                db,
                &root,
                |changed| {
                    paths
                        .iter()
                        .any(|path| scope_intersects_literal(path, changed))
                },
            )?
            .is_some()
        {
            return Ok(false);
        }
        let peer_blocked = if isolated {
            peer_yield::ready_beneficiary(db, task, node)?
        } else {
            !peer_yield::permits(db, task, Some(node), &root, &paths)?
        };
        if peer_blocked {
            return Ok(false);
        }
        if !isolated
            && (scoped_review_holder(db, &root, &paths)?.is_some()
                || review_holder_for_node(db, task, node, &root, &paths)?.is_some())
        {
            return Ok(false);
        }
        // An owner file lease protects the canonical checkout. A worker in its own
        // isolated copy never writes there; its integration checks the lease again
        // before applying (`require_*assignment_integration`).
        if !isolated && owner_blocker_tx(db, &root, &paths)?.is_some() {
            return Ok(false);
        }
        for h in holdings_tx(db)? {
            if !paths.iter().any(|a| h.paths.iter().any(|b| overlaps(a, b))) {
                continue;
            }
            // The reservation's paths are expressed at the logical checkout
            // even after its holder binds a private working copy. A second
            // ordinary copy has independent write authority until integration.
            if matches!(checkout, ClaimCheckout::OrdinaryIsolation)
                && h.task != task
                && root_tx(db, &h.task)? == root
            {
                continue;
            }
            if let Some(assignment) = &h.assignment {
                if crate::workspace::worktrees::assignments::sprint::separate_dirty_holding(
                    db,
                    task,
                    &h.task,
                    assignment,
                    matches!(checkout, ClaimCheckout::OrdinaryIsolation),
                )? {
                    continue;
                }
            }
            if isolated
                && h.task != task
                && h.root.as_deref() != Some(&root)
                && paths
                    .iter()
                    .all(|a| h.paths.iter().all(|b| !overlaps(a, b) || a == b))
            {
                if let Some(assignment) = &h.assignment {
                    if crate::workspace::worktrees::assignments::sprint::shares_with(
                        db, task, revision, node, &h.task, assignment,
                    )? {
                        continue;
                    }
                }
            }
            if h.task == task
                && matches!(checkout, ClaimCheckout::Isolated { shared_peer: Some(peer) } if peer == h.node)
            {
                if let Some(assignment) = &h.assignment {
                    if crate::workspace::worktrees::assignments::shares_with(
                        db, task, assignment, node,
                    )? && paths
                        .iter()
                        .all(|a| h.paths.iter().all(|b| !overlaps(a, b) || a == b))
                    {
                        continue;
                    }
                }
            }
            return Ok(false);
        }
        for w in pending_tx(db)? {
            let other = waits::field(&w, "task_id")?;
            let other_assignment = waits::field(&w, "assignment_ref")?;
            if crate::workspace::worktrees::assignments::sprint::separate_dirty_holding(
                db,
                task,
                other,
                other_assignment,
                matches!(checkout, ClaimCheckout::OrdinaryIsolation),
            )? {
                continue;
            }
            let p = absolute(&root_tx(db, other)?, &strings(&w["paths"])?);
            if paths.iter().any(|a| p.iter().any(|b| overlaps(a, b))) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
/// First ready node blocked by a worker holding or owner lease (in claim order).
/// Owner waits carry a reason and expiry hint instead of a holder task. The node
/// stays queued; this query never records or changes lifecycle state.
pub fn write_conflict_tx(db: &Transaction<'_>, task: &str) -> CoreResult<Option<Value>> {
    write_conflict(db, task)
}

/// Read-only view of the same live blocker used by the runtime's wait loop.
pub(crate) fn write_conflict(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let Some((state, revision)): Option<(String, i64)> = db
        .query_row(
            "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    if matches!(state.as_str(), "REVIEWING" | "VERIFYING")
        || (matches!(state.as_str(), "RECONCILING" | "ANSWER_READY")
            && verification_reacquires_checkout(db, task)?)
    {
        if let Some(conflict) = review_writer_tx(db, task)? {
            return Ok(Some(conflict));
        }
    }
    let stage = match state.as_str() {
        "EXECUTING" => "execution",
        "REVIEWING" => "review",
        _ => return Ok(None),
    };
    let super::ReadyGraph { nodes, ready, .. } = super::ready_graph(db, task, revision, stage)?;
    if ready.is_empty() {
        if state == "EXECUTING"
            && !nodes.is_empty()
            && nodes.iter().all(|n| n.status == "completed")
        {
            return review_writer_tx(db, task);
        }
        return Ok(None);
    }
    let holdings = holdings_tx(db)?;
    let root = root_tx(db, task)?;
    for node in ready {
        if super::retry::exhausted(db, task, revision, &node)? {
            continue;
        }
        let (role, node_stage, scope, assignment): (String, String, String, Option<String>) = db.query_row(
            "SELECT role,stage,scope_json,assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, &node),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        if node_stage == crate::lifecycle::outcome_review::STAGE {
            let paths = strings(&serde_json::from_str(&scope)?)?;
            if let Some(mut conflict) = outcome_write_conflict(db, &root, &paths, &holdings)? {
                conflict["node"] = json!(node);
                return Ok(Some(conflict));
            }
            continue;
        }
        if node_read_only(db, task, revision, &node, &role, &node_stage)? {
            continue;
        }
        let paths = absolute(
            &root,
            &effective_scope_tx(db, task, assignment.as_deref(), &scope)?,
        );
        if node_stage == "execution" {
            use crate::workspace::worktrees::assignments::sprint;
            if let Some(holder) = sprint::admission(db, task, revision, &node)?.blocker() {
                return Ok(Some(
                    json!({"node":node,"holder_task":holder,"paths":[],"sprint_settlement":true}),
                ));
            }
        }
        if let Some((holder, overlap)) = review_holder_for_node(db, task, &node, &root, &paths)? {
            return Ok(Some(
                json!({"node":node,"holder_task":holder,"paths":overlap}),
            ));
        }
        if let Some(held) = owner_blocker_tx(db, &root, &paths)? {
            return Ok(Some(json!({
                "node":node, "reason":"owner_file_lease_held", "paths":[held.path],
                "retry_after_ms":held.remaining_ms
            })));
        }
        for h in holdings.iter().filter(|h| h.task != task) {
            if let Some(assignment) = &h.assignment {
                if crate::workspace::worktrees::assignments::sprint::separate_dirty_holding(
                    db, task, &h.task, assignment, false,
                )? {
                    continue;
                }
            }
            let held: Vec<&String> = h
                .paths
                .iter()
                .filter(|b| paths.iter().any(|a| overlaps(a, b)))
                .collect();
            if !held.is_empty() {
                let mut conflict = json!({"node":node,"paths":held});
                h.identify(&mut conflict);
                return Ok(Some(conflict));
            }
        }
        if let Some((holder, overlap)) = peer_yield::blocking(db, task, Some(&node), &root, &paths)?
        {
            return Ok(Some(
                json!({"node":node,"holder_task":holder,"paths":overlap}),
            ));
        }
    }
    Ok(None)
}
/// Why each dependency-ready node of the task's current revision is not claimed,
/// by the same rules and in the same order as `NativePolicy::may_claim`, so that a
/// stop names what really holds the step. Read-only; nothing is recorded. Each item
/// is `{"node","role","objective","scope","reason",..}` with `reason` one of
/// `retry_backoff`, `denied` (`paths` of the step, owner `rules` they overlap),
/// `held` (`holder_task`, `holder_assignment`, `holder_role`, `paths`; the holder
/// may be an earlier step of this same task), `access_wait` (`holder_task`) or
/// `claimable`. No ready node gives one `{"reason":"no_ready_nodes"}` item.
pub fn claim_obstacles_tx(db: &Connection, task: &str, now_seconds: f64) -> CoreResult<Vec<Value>> {
    let Some((state, revision)): Option<(String, i64)> = db
        .query_row(
            "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
    else {
        return Ok(Vec::new());
    };
    let stage = if state == "REVIEWING" {
        "review"
    } else {
        "execution"
    };
    let ready = super::ready_graph(db, task, revision, stage)?.ready;
    if ready.is_empty() {
        return Ok(vec![json!({"reason":"no_ready_nodes"})]);
    }
    let root = root_tx(db, task)?;
    let holdings = holdings_tx(db)?;
    let denied = denied_tx(db, task)?;
    let pending = pending_tx(db)?;
    let mut out = Vec::new();
    for node in ready {
        let (role, node_stage, scope, assignment, objective): (String, String, String, Option<String>, String) = db.query_row(
            "SELECT role,stage,scope_json,assignment_ref,objective FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, &node),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        let scope = if node_stage == crate::lifecycle::outcome_review::STAGE {
            strings(&serde_json::from_str(&scope)?)?
        } else {
            effective_scope_tx(db, task, assignment.as_deref(), &scope)?
        };
        let mut item = json!({"node":node,"role":role,"objective":objective,"scope":scope});
        let backoff = node_retry_deadline(db, task, revision, &node)?
            .is_some_and(|due| due.is_finite() && due > now_seconds);
        let reason = if super::retry::exhausted(db, task, revision, &node)? {
            json!("infrastructure_exhausted")
        } else if backoff {
            json!("retry_backoff")
        } else if node_stage == "review" {
            if let Some(wait) = review_writer_tx(db, task)? {
                item["holder_task"] = wait["holder_task"].clone();
                item["paths"] = wait["paths"].clone();
                json!("held")
            } else {
                json!("claimable")
            }
        } else if node_stage == crate::lifecycle::outcome_review::STAGE {
            if let Some(conflict) = outcome_write_conflict(db, &root, &scope, &holdings)? {
                item["holder_task"] = conflict["holder_task"].clone();
                item["paths"] = conflict["paths"].clone();
                item["retry_after_ms"] = conflict["retry_after_ms"].clone();
                json!(conflict["reason"].as_str().unwrap_or("held"))
            } else {
                json!("claimable")
            }
        } else if node_read_only(db, task, revision, &node, &role, &node_stage)? {
            json!("claimable")
        } else if let Some((holder, paths)) =
            review_holder_for_node(db, task, &node, &root, &absolute(&root, &scope))?
        {
            item["holder_task"] = json!(holder);
            item["paths"] = json!(paths);
            json!("held")
        } else if let Some(rules) = Some(
            denied
                .iter()
                .filter(|b| scope.iter().any(|a| overlaps(a, b)))
                .cloned()
                .collect::<Vec<_>>(),
        )
        .filter(|r| !r.is_empty())
        {
            item["rules"] = json!(rules);
            item["paths"] = json!(scope
                .iter()
                .filter(|a| rules.iter().any(|b| overlaps(a, b)))
                .collect::<Vec<_>>());
            json!("denied")
        } else if let Some(held) = owner_blocker_tx(db, &root, &absolute(&root, &scope))? {
            item["paths"] = json!([held.path]);
            item["retry_after_ms"] = json!(held.remaining_ms);
            json!("owner_file_lease_held")
        } else {
            let paths = absolute(&root, &scope);
            let holder = holdings.iter().find_map(|h| {
                let held: Vec<&String> = h
                    .paths
                    .iter()
                    .filter(|b| paths.iter().any(|a| overlaps(a, b)))
                    .collect();
                (!held.is_empty()).then_some((h, held))
            });
            if let Some((h, held)) = holder {
                h.identify(&mut item);
                item["paths"] = json!(held);
                json!("held")
            } else if let Some(w) = pending.iter().find(|w| {
                waits::field(w, "task_id")
                    .ok()
                    .zip(strings(&w["paths"]).ok())
                    .is_some_and(|(t, p)| {
                        root_tx(db, t).is_ok_and(|r| {
                            absolute(&r, &p)
                                .iter()
                                .any(|b| paths.iter().any(|a| overlaps(a, b)))
                        })
                    })
            }) {
                item["holder_task"] = w["task_id"].clone();
                item["holder_assignment"] = w["assignment_ref"].clone();
                json!("access_wait")
            } else {
                json!("claimable")
            }
        };
        item["reason"] = reason;
        out.push(item);
    }
    Ok(out)
}
fn safe_path(root: &str, path: &str) -> bool {
    if path.is_empty()
        || path.contains(['*', '?', '\\', '\0'])
        || path.starts_with('/')
        // Cortex private state and Git control paths may be reserved; each write
        // there is still decided by the runtime.
        || path.split('/').any(|p| p == "..")
    {
        return false;
    }
    let mut current = Path::new(root).to_path_buf();
    for p in canonical(path).split('/') {
        if p == "." {
            continue;
        }
        current.push(p);
        match std::fs::symlink_metadata(&current) {
            Ok(m) if m.file_type().is_symlink() || m.is_file() && m.nlink() > 1 => return false,
            Ok(m) if !m.is_dir() && !m.is_file() => return false,
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

struct AccessRequest<'a> {
    wait: &'a Value,
    task: &'a str,
    assignment: &'a str,
    paths: Vec<String>,
}

impl AccessRequest<'_> {
    fn order(&self) -> (Option<&str>, Option<&str>) {
        (
            self.wait["created_at"].as_str(),
            self.wait["wait_id"].as_str(),
        )
    }

    fn owns(&self, holding: &Holding) -> bool {
        holding.task == self.task && holding.assignment.as_deref() == Some(self.assignment)
    }

    fn is_held_by(&self, holding: &Holding) -> bool {
        !self.owns(holding)
            && self
                .paths
                .iter()
                .any(|p| holding.paths.iter().any(|h| overlaps(p, h)))
    }

    fn queues_behind(&self, other: &Self) -> bool {
        other.order() < self.order()
            && self
                .paths
                .iter()
                .any(|p| other.paths.iter().any(|h| overlaps(p, h)))
    }
}

/// Walk backwards from the requesting assignment through the open waits. A
/// holding belongs to an assignment, so a different worker in the same task
/// does not inherit the holder's place in the graph.
fn access_dependents(
    current: usize,
    requests: &[AccessRequest<'_>],
    holdings: &[Holding],
    include_queue: bool,
) -> BTreeSet<usize> {
    let mut seen = BTreeSet::from([current]);
    let mut frontier = vec![current];
    while let Some(index) = frontier.pop() {
        let blocker = &requests[index];
        let blocker_holdings = holdings.iter().filter(|holding| blocker.owns(holding));
        for (other, request) in requests.iter().enumerate() {
            if seen.contains(&other) {
                continue;
            }
            if (include_queue && request.queues_behind(blocker))
                || blocker_holdings
                    .clone()
                    .any(|holding| request.is_held_by(holding))
            {
                seen.insert(other);
                frontier.push(other);
            }
        }
    }
    seen
}

fn predicate_tx(
    db: &Transaction<'_>,
    w: &Value,
    paths: &[String],
) -> CoreResult<Option<&'static str>> {
    let task = waits::field(w, "task_id")?;
    let assignment = waits::field(w, "assignment_ref")?;
    let (role, stage, revision, node): (String, String, i64, String) = db.query_row(
        "SELECT role,stage,revision,node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (task, assignment),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    if node_read_only(db, task, revision, &node, &role, &stage)? {
        return Ok(Some("read_only_role"));
    }
    if paths
        .iter()
        .any(|p| p.starts_with('/') || p.split('/').any(|p| p == ".."))
    {
        return Ok(Some("outside_project"));
    }
    let root = root_tx(db, task)?;
    if paths.is_empty() || paths.iter().any(|p| !safe_path(&root, p)) {
        return Ok(Some("unsafe_path"));
    }
    let denied = denied_tx(db, task)?;
    if paths.iter().any(|p| denied.iter().any(|d| overlaps(p, d))) {
        return Ok(Some("deny_write_policy"));
    }
    use crate::workspace::worktrees::assignments;
    let distinct = |other: &str, other_assignment: Option<&str>| -> CoreResult<bool> {
        use crate::workspace::worktrees::assignments::sprint;
        if sprint::separate_dirty_holding(db, other, task, assignment, false)? {
            return Ok(true);
        }
        match other_assignment {
            Some(other_assignment) => {
                sprint::separate_dirty_holding(db, task, other, other_assignment, false)
            }
            None => Ok(false),
        }
    };
    let mut holdings = holdings_tx(db)?;
    for index in (0..holdings.len()).rev() {
        let holding = &holdings[index];
        if distinct(&holding.task, holding.assignment.as_deref())? {
            holdings.remove(index);
        }
    }
    let added = absolute(&root, paths);
    if assignments::root_on(db, task, assignment)?.is_none()
        && !assignments::selected(db, task, assignment)?
        && (!peer_yield::permits_access(db, task, assignment, &root, &added)?
            || assignments::integration_overlaps(db, &root, |changed| {
                added
                    .iter()
                    .any(|scope| scope_intersects_literal(scope, changed))
            })?
            .is_some()
            || review_holders(
                db,
                Some(task),
                &root,
                holdings
                    .iter()
                    .find(|h| h.task == task && h.assignment.as_deref() == Some(assignment)),
                None,
                |held| added.iter().any(|scope| overlaps_file(scope, held)),
            )?
            .is_some())
    {
        return Ok(Some("active_writer_conflict"));
    }
    let pending = pending_tx(db)?;
    let mut requests = vec![AccessRequest {
        wait: w,
        task,
        assignment,
        paths: added,
    }];
    for other in &pending {
        if other["request_id"] != w["request_id"] {
            let task = waits::field(other, "task_id")?;
            let assignment = waits::field(other, "assignment_ref")?;
            if distinct(task, Some(assignment))? {
                continue;
            }
            requests.push(AccessRequest {
                wait: other,
                task,
                assignment,
                paths: absolute(&root_tx(db, task)?, &strings(&other["paths"])?),
            });
        }
    }
    let request = &requests[0];
    if holdings.iter().any(|holding| request.is_held_by(holding)) {
        // A cycle formed entirely by active holdings cannot be resolved by
        // changing queue order. Return a decision so the worker can continue
        // without the additional reservation or finish and release its scope.
        let dependents = access_dependents(0, &requests, &holdings, false);
        if dependents.into_iter().filter(|&i| i != 0).any(|i| {
            holdings
                .iter()
                .any(|holding| requests[i].owns(holding) && request.is_held_by(holding))
        }) {
            return Ok(Some("access_deadlock"));
        }
        return Ok(Some("active_writer_conflict"));
    }
    if requests
        .iter()
        .skip(1)
        .any(|other| request.queues_behind(other))
    {
        // Queue precedence must not prevent a holder from advancing when an
        // earlier request is waiting for that same holder to release scope.
        let dependents = access_dependents(0, &requests, &holdings, true);
        if requests
            .iter()
            .enumerate()
            .skip(1)
            .any(|(i, other)| request.queues_behind(other) && !dependents.contains(&i))
        {
            return Ok(Some("active_writer_conflict"));
        }
    }
    Ok(None)
}
fn grant_tx(db: &Transaction<'_>, w: &Value, paths: &[String]) -> CoreResult<Value> {
    let task = waits::field(w, "task_id")?;
    let assignment = waits::field(w, "assignment_ref")?;
    let scope: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (task, assignment),
        |r| r.get(0),
    )?;
    let effective = effective_scope_tx(db, task, Some(assignment), &scope)?;
    let added: Vec<_> = paths
        .iter()
        .map(|p| canonical(p))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|p| {
            !effective
                .iter()
                .any(|s| s == p || s == "." || p.starts_with(&(s.clone() + "/")))
        })
        .collect();
    let revision: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='ACCESS_GRANTED'
        AND json_extract(payload_json,'$.assignment_ref')=?",
        (task, assignment),
        |r| r.get(0),
    )?;
    let decision = json!({"request_id":w["request_id"],"status":if added.is_empty(){"already_covered"}else{"granted"},
        "added_paths":added,"declared_scope_revision":revision+i64::from(!added.is_empty()),"enforcement":"already_project_writable"});
    if !added.is_empty() {
        let mut payload = decision.clone();
        payload["assignment_ref"] = json!(assignment);
        event_tx(db, task, "ACCESS_GRANTED", payload)?;
    }
    Ok(decision)
}
fn resolve_tx(db: &Transaction<'_>, w: &mut Value, reason: Option<&str>) -> CoreResult<()> {
    let paths = strings(&w["paths"])?;
    let mut decision = match reason {
        Some(r) => json!({"status":"denied","reason":r,"request_id":w["request_id"]}),
        None => grant_tx(db, w, &paths)?,
    };
    if matches!(reason, Some("active_writer_conflict" | "access_deadlock")) {
        let holders = access_holders(db, w, &paths)?;
        if !holders.is_empty() {
            decision["shared_file_holders"] = json!(holders);
        }
    }
    event_tx(
        db,
        waits::field(w, "task_id")?,
        "ACCESS_DECIDED",
        json!({"wait_id":w["wait_id"],"decision":decision}),
    )?;
    w["status"] = json!("ready");
    w["reason"] = json!(reason);
    w["retry_at"] = Value::Null;
    w["access_decision"] = decision;
    waits::change_tx(db, w)
}
/// No question card and no owner answer can grant an access reservation.
pub fn request_access_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    paths: &[String],
) -> CoreResult<Value> {
    let row: Option<(String, String, String, i64)> = db
        .query_row(
            "SELECT p.idempotency_key,p.attempt_id,p.engine_session_ref,c.owner_epoch
        FROM delegation_provisioning p JOIN trusted_channels c ON p.channel_id=c.channel_id
        WHERE c.task_id=? AND c.channel_id=? AND c.revoked_at IS NULL AND c.role='worker'",
            (task, channel),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (assignment, attempt, session, epoch) =
        row.ok_or(CoreError::Refused("stale_worker_authority"))?;
    let mut w = json!({"wait_id":format!("ww_{}",uuid::Uuid::new_v4().simple()),"task_id":task,"assignment_ref":assignment,
        "attempt_id":attempt,"engine_session_ref":session,"channel_id":channel,"owner_epoch":epoch,"revision":domain::task_tx(db,task)?.1,
        "created_at":crate::now(),"kind":"access","paths":paths,"request_id":format!("{channel}:{key}"),"status":"open","question_id":null});
    if !waits::valid_tx(db, &w)? {
        return refuse("stale_worker_authority");
    }
    request_tx(
        db,
        task,
        channel,
        key,
        "access_request",
        &json!({"paths":paths}),
        || {
            waits::check_mutation_tx(db, task, &assignment)?;
            if proposal_scope(db, task, &assignment)?
                .iter()
                .any(|file| paths.iter().any(|path| names_shared_file(path, &file.path)))
            {
                return refuse("shared_file_proposal_only");
            }
            let reason = predicate_tx(db, &w, paths)?;
            if reason == Some("active_writer_conflict") {
                w["paths"] = json!(paths.iter().map(|path| canonical(path)).collect::<Vec<_>>());
                w["reason"] = json!(reason);
                w["retry_at"] = json!((chrono::Utc::now() + chrono::Duration::seconds(1))
                    .to_rfc3339_opts(chrono::SecondsFormat::Micros, false));
                waits::change_tx(db, &mut w)?;
                let mut reply = json!({"status":"pending","wait_id":w["wait_id"],"reason":reason,"complete":true});
                let holders = access_holders(db, &w, paths)?;
                if !holders.is_empty() {
                    reply["shared_file_holders"] = json!(holders);
                }
                Ok(reply)
            } else if let Some(reason) = reason {
                // A denial is delivered through the same retained worker session,
                // never a user question or an OS permission escalation.
                resolve_tx(db, &mut w, Some(reason))?;
                let mut reply = json!({"status":"pending","request_id":w["request_id"],"wait_id":w["wait_id"],"reason":reason,"complete":true});
                if let Some(holders) = w["access_decision"].get("shared_file_holders") {
                    reply["shared_file_holders"] = holders.clone();
                }
                Ok(reply)
            } else {
                let mut decision = grant_tx(db, &w, paths)?;
                decision["complete"] = json!(true);
                event_tx(
                    db,
                    task,
                    "ACCESS_REQUESTED",
                    json!({"binding":w,"receipt":decision}),
                )?;
                Ok(decision)
            }
        },
    )
}
/// Advance this assignment's open access wait once. The caller arms a timer for
/// the returned duration; owner questions and paused tasks have no timer.
pub fn poll_access_tx(
    db: &Transaction<'_>,
    wait: &mut Value,
    now: &str,
) -> CoreResult<Option<std::time::Duration>> {
    if wait["kind"] != "access" || wait["status"] != "open" {
        return Ok(None);
    }
    if domain::task_tx(db, waits::field(wait, "task_id")?)?.0 == crate::TaskState::Paused {
        return Ok(None);
    }
    if !waits::valid_tx(db, wait)? {
        wait["status"] = json!("cancelled");
        wait["reason"] = json!("authority_lost");
        waits::change_tx(db, wait)?;
        return Ok(None);
    }
    let parse = |s: &str| {
        chrono::DateTime::parse_from_rfc3339(s).map_err(|_| CoreError::Refused("invalid_time"))
    };
    let now = parse(now)?;
    if let Some(at) = wait["retry_at"].as_str() {
        if let Ok(remaining) = (parse(at)? - now).to_std() {
            if !remaining.is_zero() {
                return Ok(Some(remaining));
            }
        }
    }
    let reason = predicate_tx(db, wait, &strings(&wait["paths"])?)?;
    // An unchanged conflict needs a timer, not another durable wait event.
    // A cycle of active holdings returns a denial so one worker can resume.
    if reason != Some("active_writer_conflict") {
        resolve_tx(db, wait, reason)?;
        return Ok(None);
    }
    Ok(Some(std::time::Duration::from_secs(4)))
}

pub fn reconcile_access_tx(db: &Transaction<'_>, task: &str, now: &str) -> CoreResult<()> {
    for mut wait in waits::projection_tx(db, task)? {
        poll_access_tx(db, &mut wait, now)?;
    }
    Ok(())
}
pub fn revalidate_access_tx(db: &Transaction<'_>, w: &mut Value) -> CoreResult<()> {
    if ["granted", "already_covered"]
        .contains(&w["access_decision"]["status"].as_str().unwrap_or(""))
    {
        if let Some(reason) = predicate_tx(db, w, &strings(&w["paths"])?)? {
            resolve_tx(db, w, Some(reason))?;
        }
    }
    Ok(())
}
#[cfg(test)]
mod reviewer_policy_tests {
    use super::{read_only, review_paths, ReviewCheckout};
    use serde_json::json;

    #[test]
    fn only_a_snapshot_plan_releases_checkout_during_verification() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_tasks (task_id TEXT, plan_json TEXT);")
            .unwrap();
        db.execute("INSERT INTO runtime_tasks VALUES ('task', NULL)", [])
            .unwrap();
        let snapshot = json!(["cortex-verify-container", "sha256:example", "--", "cargo"]);
        let live = json!(["npm", "run", "build"]);
        for (verification, expected) in [
            (json!([snapshot]), true),
            (json!([live]), false),
            (json!([snapshot, live]), false),
        ] {
            db.execute(
                "UPDATE runtime_tasks SET plan_json=?",
                [json!({"verification":verification}).to_string()],
            )
            .unwrap();
            assert_eq!(
                super::snapshot_verification_only(&db, "task").unwrap(),
                expected
            );
            if expected {
                assert!(review_paths(
                    &db,
                    "task",
                    "/project",
                    "VERIFYING",
                    1,
                    ReviewCheckout::Entry
                )
                .unwrap()
                .is_empty());
                assert!(review_paths(
                    &db,
                    "task",
                    "/project",
                    "VERIFYING",
                    1,
                    ReviewCheckout::Holder
                )
                .unwrap()
                .is_empty());
            }
        }
    }
    /// The review stage and the reviewer role are read-only for native edit tools,
    /// whichever stage a reviewer role is recorded under.
    #[test]
    fn reviewers_are_read_only_in_every_stage() {
        for stage in ["review", "execution", ""] {
            assert!(read_only("worker-code-reviewer", stage));
        }
        assert!(read_only("worker-backend-dev", "review"));
        assert!(!read_only("worker-backend-dev", "execution"));
    }
}
