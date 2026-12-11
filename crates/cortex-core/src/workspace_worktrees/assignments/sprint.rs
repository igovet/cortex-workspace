//! Runtime-owned admission and integration evidence for a sprint's shared destination.
use super::{checkout, is_literal_tracked_file_candidate};
use crate::{error::refuse, scheduler::policy, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde::Deserialize;
use std::path::Path;

#[derive(Deserialize)]
struct Batch {
    batch_id: String,
    members: Vec<String>,
    cohort: Option<Cohort>,
}

#[derive(Deserialize)]
pub(super) struct Cohort {
    pub(super) id: String,
    branch: String,
    pub(super) head: String,
}

fn batch(db: &Connection, task: &str) -> CoreResult<Option<Batch>> {
    let raw: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='SPRINT_PARALLEL_ADMITTED'
         AND actor='runtime' ORDER BY id DESC LIMIT 1",
        [task], |row| row.get(0),
    ).optional()?;
    Ok(raw.map(|value| serde_json::from_str(&value)).transpose()?)
}

pub(super) fn cohort(db: &Connection, task: &str) -> CoreResult<Option<Cohort>> {
    Ok(batch(db, task)?.and_then(|batch| batch.cohort))
}

impl Cohort {
    pub(super) fn require_target(&self, root: &Path, base: &str) -> CoreResult<()> {
        if self.head != base
            || checkout::rework_base(root, Some(&self.branch), true)
                .ok()
                .as_deref()
                != Some(base)
        {
            return refuse("assignment_worktree_conflict");
        }
        Ok(())
    }
    pub(super) fn conflict_holder(&self, db: &Connection, task: &str) -> CoreResult<bool> {
        let Some(batch) = batch(db, task)? else {
            return Ok(false);
        };
        for peer in peers(db, task, &batch)? {
            if peer.task != task
                && !peer.released
                && super::active_conflict(db, &peer.task)?
                    .is_some_and(|conflict| conflict["sprint_cohort"] == self.id)
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

struct Peer {
    task: String,
    draft: String,
    state: String,
    revision: i64,
    isolated: bool,
    integrated: bool,
    released: bool,
}

fn peers(db: &Connection, task: &str, batch: &Batch) -> CoreResult<Vec<Peer>> {
    let mut statement = db.prepare(
        "SELECT t.task_id,w.task_id,t.state,t.revision,
         EXISTS(SELECT 1 FROM assignment_worktrees a WHERE a.task_id=t.task_id AND a.state!='integrated'),
         EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=t.task_id AND r.actor='runtime'
            AND r.type='SPRINT_PARALLEL_WRITER_RELEASED' AND r.id>e.id
            AND json_extract(r.payload_json,'$.batch_id')=?2 AND json_extract(r.payload_json,'$.draft_id')=w.task_id),
         EXISTS(SELECT 1 FROM assignment_worktrees a WHERE a.task_id=t.task_id AND a.state='integrated')
         FROM runtime_events e JOIN runtime_tasks t ON t.task_id=e.task_id
         JOIN workspace_executions x ON x.runtime_task_id=t.task_id
         JOIN workspace_tasks w ON w.execution_id=x.execution_id AND w.task_id=x.task_id
         JOIN tasks peer ON peer.id=t.task_id
         JOIN tasks own ON own.id=?1 AND own.project_root=peer.project_root
         LEFT JOIN task_workspaces ps ON ps.task_id=peer.id
         LEFT JOIN task_workspaces os ON os.task_id=own.id
         WHERE e.type='SPRINT_PARALLEL_ADMITTED' AND e.actor='runtime'
         AND e.id=(SELECT max(s.id) FROM runtime_events s WHERE s.task_id=e.task_id
            AND s.type=e.type AND s.actor='runtime')
         AND coalesce(ps.workspace_root,peer.project_root)=coalesce(os.workspace_root,own.project_root)
         AND json_extract(e.payload_json,'$.batch_id')=?2 ORDER BY e.id",
    )?;
    let rows = statement.query_map((task, &batch.batch_id), |row| {
        Ok(Peer {
            task: row.get(0)?,
            draft: row.get(1)?,
            state: row.get(2)?,
            revision: row.get(3)?,
            isolated: row.get(4)?,
            released: row.get(5)?,
            integrated: row.get(6)?,
        })
    })?;
    let mut peers = Vec::new();
    for row in rows {
        let peer = row?;
        if batch.members.contains(&peer.draft) {
            peers.push(peer);
        }
    }
    Ok(peers)
}

pub(crate) enum Admission {
    Ordinary,
    Canonical,
    Isolate,
    Dirty(Option<String>),
    Wait(String),
}

impl Admission {
    pub(crate) fn blocker(&self) -> Option<&str> {
        match self {
            Self::Dirty(Some(peer)) | Self::Wait(peer) => Some(peer),
            _ => None,
        }
    }
}

pub(crate) fn dirty_batch_id(db: &Connection, task: &str) -> CoreResult<Option<String>> {
    Ok(batch(db, task)?.map(|batch| batch.batch_id))
}

pub(crate) fn has_dirty_selection(
    db: &Connection,
    task: &str,
    assignment: &str,
    batch: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
           AND type='ASSIGNMENT_WORKTREE_SELECTED'
           AND json_extract(payload_json,'$.assignment_ref')=?2
           AND json_extract(payload_json,'$.sprint_dirty_batch')=?3)
         OR EXISTS(SELECT 1 FROM assignment_worktrees WHERE task_id=?1 AND assignment_ref=?2
           AND json_extract(plan_json,'$.ordinary_batch_id')=?3)",
        (task, assignment, batch),
        |row| row.get(0),
    )?)
}

pub(crate) fn separate_dirty_holding(
    db: &Connection,
    task: &str,
    holder: &str,
    assignment: &str,
    isolated: bool,
) -> CoreResult<bool> {
    if task == holder {
        return Ok(false);
    }
    let Some(batch) = batch(db, task)? else {
        return Ok(false);
    };
    if !super::selected(db, holder, assignment)?
        || !has_dirty_selection(db, holder, assignment, &batch.batch_id)?
    {
        return Ok(false);
    }
    let peers = peers(db, task, &batch)?;
    let own = peers.iter().position(|peer| peer.task == task);
    let other = peers
        .iter()
        .position(|peer| peer.task == holder && !peer.released);
    Ok(own
        .zip(other)
        .is_some_and(|(own, other)| isolated || own < other))
}

fn dirty_selected(db: &Connection, batch: &Batch, peers: &[Peer]) -> CoreResult<bool> {
    for peer in peers {
        if db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
               AND type='ASSIGNMENT_WORKTREE_SELECTED'
               AND json_extract(payload_json,'$.sprint_dirty_batch')=?)",
            (&peer.task, &batch.batch_id),
            |row| row.get::<_, bool>(0),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn clean_custody(db: &Connection, batch: &Batch, peers: &[Peer]) -> CoreResult<bool> {
    for peer in peers.iter().filter(|peer| !peer.released) {
        for (_, _, assignment) in peer.writers(db)? {
            if let Some(assignment) = assignment {
                if super::selected(db, &peer.task, &assignment)?
                    && !has_dirty_selection(db, &peer.task, &assignment, &batch.batch_id)?
                {
                    return Ok(true);
                }
            }
        }
        // A checkout of an earlier revision can still hold unresolved effects.
        if peer.isolated && !db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM assignment_worktrees WHERE task_id=?
               AND state!='integrated' AND json_type(plan_json,'$.ordinary_baseline') IS NOT 'object')",
            [&peer.task], |row| row.get::<_, bool>(0),
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Parallel admission already requires settled explicit sprint dependencies.
/// Keep precedence only for an unresolved peer that can affect these exact
/// paths, or whose input/effect cannot be scoped.
fn ordinary_peer_blocks(
    db: &Connection,
    peer: &Peer,
    batch: &Batch,
    paths: &[String],
    waiter: Option<&str>,
) -> CoreResult<bool> {
    if !matches!(peer.state.as_str(), "EXECUTING" | "REVIEWING" | "VERIFYING") {
        return Ok(true);
    }
    let scope_blocks = |scope: &[String]| {
        scope.is_empty()
            || !checkout::ordinary::supported_scope(scope)
            || paths.iter().any(|path| {
                scope.iter().any(|scope| {
                    scope == "." || policy::scope_intersects_literal(scope, Path::new(path))
                })
            })
    };
    let mut nodes = db.prepare(
        "SELECT assignment_ref,scope_json,node_id,status FROM runtime_nodes
         WHERE task_id=? AND revision=? AND stage='execution' AND status IN ('pending','running')",
    )?;
    let mut rows = nodes.query((&peer.task, peer.revision))?;
    while let Some(row) = rows.next()? {
        let assignment: Option<String> = row.get(0)?;
        let raw: String = row.get(1)?;
        let node: String = row.get(2)?;
        let status: String = row.get(3)?;
        let scope = policy::effective_scope_tx(db, &peer.task, assignment.as_deref(), &raw)?;
        if scope_blocks(&scope) {
            if status == "pending" && assignment.is_none() {
                if let Some(waiter) = waiter {
                    if waits_only_on(db, peer, &node, waiter)? {
                        continue;
                    }
                }
            }
            return Ok(true);
        }
    }

    let mut worktrees = db.prepare(&format!(
        "SELECT state,json_extract(plan_json,'$.ordinary_batch_id'),
         json_extract(plan_json,'$.ordinary_declared_scope')
         FROM assignment_worktrees w WHERE task_id=? AND state!='integrated' AND {}",
        super::recovery::NOT_RETIRED,
    ))?;
    let mut rows = worktrees.query([&peer.task])?;
    while let Some(row) = rows.next()? {
        let state: String = row.get(0)?;
        let owner_batch: Option<String> = row.get(1)?;
        let scope: Option<String> = row.get(2)?;
        let scope = scope
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok());
        if state != "bound"
            || owner_batch.as_deref() != Some(&batch.batch_id)
            || scope.as_ref().is_none_or(|scope| scope_blocks(scope))
        {
            return Ok(true);
        }
    }

    // A running host command of the peer writes within its node's scope, checked
    // above; files outside every scope it holds are not the peer's to wait for. Its
    // change record attributes conservatively (it can only name more paths, never
    // fewer), and review and verification reservations are checked separately by
    // policy.
    Ok(false)
}

/// A peer's unstarted node is ready by its dependencies and the scheduler holds its
/// claim for `waiter` (the same blocker a stop or wait would name for that node).
fn waits_only_on(db: &Connection, peer: &Peer, node: &str, waiter: &str) -> CoreResult<bool> {
    Ok(policy::write_conflict(db, &peer.task)?.is_some_and(|conflict| {
        conflict["node"] == node && conflict["holder_task"] == waiter
    }))
}

/// Tasks admitted earlier into this task's sprint batch that have not released their
/// writers yet: the ordinary integration lets them go first on overlapping paths.
pub(super) fn unreleased_earlier_peers(db: &Connection, task: &str) -> CoreResult<Vec<String>> {
    let Some(batch) = batch(db, task)? else {
        return Ok(Vec::new());
    };
    let peers = peers(db, task, &batch)?;
    let Some(position) = peers.iter().position(|peer| peer.task == task) else {
        return Ok(Vec::new());
    };
    Ok(peers[..position]
        .iter()
        .filter(|peer| !peer.released)
        .map(|peer| peer.task.clone())
        .collect())
}

pub(super) fn require_ordinary_integration(
    db: &Connection,
    task: &str,
    expected_batch: &str,
    paths: &[String],
) -> CoreResult<Vec<String>> {
    let (released, held) = ordinary_integration_holders(db, task, expected_batch, paths)?;
    if !held.is_empty() {
        return refuse("assignment_worktree_target_busy");
    }
    Ok(released)
}

/// The earlier members of the sprint batch that released their writers, and the
/// earlier unreleased member that still goes first on each of these paths. A path no
/// earlier member can affect is absent from the map and may transfer now.
pub(super) fn ordinary_integration_holders(
    db: &Connection,
    task: &str,
    expected_batch: &str,
    paths: &[String],
) -> CoreResult<(Vec<String>, std::collections::BTreeMap<String, String>)> {
    let Some(batch) = batch(db, task)?.filter(|batch| batch.batch_id == expected_batch) else {
        return refuse("assignment_worktree_conflict");
    };
    let peers = peers(db, task, &batch)?;
    let Some(position) = peers.iter().position(|peer| peer.task == task) else {
        return refuse("assignment_worktree_conflict");
    };
    if batch.cohort.is_some() && clean_custody(db, &batch, &peers)? {
        return refuse("assignment_worktree_target_busy");
    }
    let mut released = Vec::new();
    let mut held = std::collections::BTreeMap::new();
    for peer in &peers[..position] {
        if peer.released {
            released.push(peer.task.clone());
            continue;
        }
        let open = paths
            .iter()
            .filter(|path| !held.contains_key(*path))
            .cloned()
            .collect::<Vec<_>>();
        if open.is_empty() || !ordinary_peer_blocks(db, peer, &batch, &open, None)? {
            continue;
        }
        // The earlier member may itself wait for this task: its only overlapping work
        // is unstarted and the scheduler holds that node for this task. Neither could
        // move, so this completed transfer lands first and the unstarted node then
        // starts on the combined destination.
        if !ordinary_peer_blocks(db, peer, &batch, &open, Some(task))? {
            record_cycle(db, task, &peer.task, &batch.batch_id)?;
            continue;
        }
        // Only the paths the earlier member can still affect wait for it.
        for path in open {
            if ordinary_peer_blocks(db, peer, &batch, std::slice::from_ref(&path), Some(task))? {
                held.insert(path, peer.task.clone());
            }
        }
    }
    // Only writers actually released by the sprint can authorize
    // intervening working-file provenance. A branch advance is checked per
    // transferred path against the committed tip by the integration itself.
    Ok((released, held))
}

fn record_cycle(db: &Connection, task: &str, holder: &str, batch: &str) -> CoreResult<()> {
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
           AND type='ASSIGNMENT_WORKTREE_WAIT_CYCLE_RESOLVED'
           AND json_extract(payload_json,'$.holder')=?2 AND json_extract(payload_json,'$.batch_id')=?3)",
        (task, holder, batch),
        |row| row.get(0),
    )?;
    if !recorded {
        crate::lifecycle::event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_WAIT_CYCLE_RESOLVED",
            serde_json::json!({
                "holder":holder,"batch_id":batch,
                "order":"completed_transfer_before_unstarted_peer_node",
            }),
        )?;
    }
    Ok(())
}

pub(crate) fn shares_with(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    peer: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let Some(batch) = batch(db, task)? else {
        return Ok(false);
    };
    if batch.cohort.is_none()
        || !can_isolate(db, task, revision, node)?
        || !super::selected(db, peer, assignment)?
    {
        return Ok(false);
    }
    Ok(peers(db, task, &batch)?
        .iter()
        .any(|holder| holder.task == peer && !holder.released))
}

pub(crate) fn admission(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Admission> {
    let Some(batch) = batch(db, task)? else {
        return Ok(Admission::Ordinary);
    };
    if !writing(db, task, revision, node)? {
        return Ok(Admission::Ordinary);
    }
    let peers = peers(db, task, &batch)?;
    let earlier = || {
        peers
            .iter()
            .take_while(|peer| peer.task != task)
            .filter(|peer| !peer.released)
    };
    let clean_eligible = batch.cohort.is_some() && can_isolate(db, task, revision, node)?;
    if batch.cohort.is_none()
        || dirty_selected(db, &batch, &peers)?
        || !clean_eligible && !clean_custody(db, &batch, &peers)?
    {
        return Ok(Admission::Dirty(
            earlier().next().map(|peer| peer.task.clone()),
        ));
    }
    if clean_eligible {
        for peer in earlier() {
            if peer.canonical_work(db)? {
                if !clean_custody(db, &batch, &peers)? {
                    return Ok(Admission::Dirty(Some(peer.task.clone())));
                }
                return Ok(Admission::Wait(peer.task.clone()));
            }
            if peer.planning() {
                return Ok(Admission::Wait(peer.task.clone()));
            }
        }
        // A later peer can have fallen back to a continuation of its merged work.
        for peer in peers
            .iter()
            .filter(|peer| !peer.released && peer.task != task && peer.integrated)
        {
            if peer.canonical_work(db)? {
                return Ok(Admission::Wait(peer.task.clone()));
            }
        }
        return Ok(Admission::Isolate);
    }
    let continued = batch.cohort.is_some()
        && peers
            .iter()
            .any(|peer| peer.task == task && peer.integrated);
    let canonical_blocker = earlier().find(|_| !continued).or_else(|| {
        peers
            .iter()
            .find(|peer| peer.task != task && peer.isolated && !peer.released)
    });
    Ok(canonical_blocker.map_or(Admission::Canonical, |peer| {
        Admission::Wait(peer.task.clone())
    }))
}

fn writing(db: &Connection, task: &str, revision: i64, node: &str) -> CoreResult<bool> {
    let role: String = db.query_row(
        "SELECT role FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, node),
        |row| row.get(0),
    )?;
    Ok(!policy::node_read_only(
        db,
        task,
        revision,
        node,
        &role,
        "execution",
    )?)
}

fn can_isolate(db: &Connection, task: &str, revision: i64, node: &str) -> CoreResult<bool> {
    if super::selection_deferred(db, task, revision, node)? {
        return Ok(false);
    }
    let root = policy::root_tx(db, task)?;
    let scope: String = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, node),
        |row| row.get(0),
    )?;
    let scope: Vec<String> = serde_json::from_str(&scope)?;
    if scope.is_empty()
        || scope.len() > checkout::integration::MAX_FILES
        || !scope
            .iter()
            .all(|path| is_literal_tracked_file_candidate(Path::new(&root), path))
    {
        return Ok(false);
    }
    // A later writer may need files produced by its own earlier steps.
    let mut statement = db.prepare(
        "SELECT node_id FROM runtime_nodes WHERE task_id=? AND revision=?
         AND stage='execution' AND status='completed'",
    )?;
    let rows = statement.query_map((task, revision), |row| row.get::<_, String>(0))?;
    for previous in rows {
        if writing(db, task, revision, &previous?)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Peer {
    fn planning(&self) -> bool {
        matches!(
            self.state.as_str(),
            "CREATED" | "PLANNING" | "PLAN_READY" | "RECOVERING"
        )
    }

    fn writers(&self, db: &Connection) -> CoreResult<Vec<(String, String, Option<String>)>> {
        let mut statement = db.prepare(
            "SELECT node_id,status,assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=?
             AND stage='execution' AND status IN ('pending','running','completed')",
        )?;
        let rows = statement.query_map((&self.task, self.revision), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut writers = Vec::new();
        for row in rows {
            let item = row?;
            if writing(db, &self.task, self.revision, &item.0)? {
                writers.push(item);
            }
        }
        Ok(writers)
    }

    fn canonical_work(&self, db: &Connection) -> CoreResult<bool> {
        for (node, status, assignment) in self.writers(db)? {
            if let Some(assignment) = assignment {
                if !super::selected(db, &self.task, &assignment)? {
                    return Ok(true);
                }
            } else if status == "pending" && !can_isolate(db, &self.task, self.revision, &node)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn may_change_before_review(&self, db: &Connection) -> CoreResult<bool> {
        if self.released {
            return Ok(false);
        }
        if self.planning() || self.isolated {
            return Ok(true);
        }
        if self.state != "EXECUTING" {
            return Ok(false);
        }
        for (node, status, assignment) in self.writers(db)? {
            if status == "completed" {
                continue;
            }
            if let Some(assignment) = assignment {
                // A claimed writer can be between claim and provisioning.
                if super::selected(db, &self.task, &assignment)? || self.integrated {
                    return Ok(true);
                }
            } else if matches!(
                admission(db, &self.task, self.revision, &node)?,
                Admission::Isolate
            ) || self.integrated
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Review must see the combined destination result. Drafts that never started
/// carry no runtime checkout authority and do not hold review.
pub(crate) fn review_peer(db: &Connection, task: &str) -> CoreResult<Option<String>> {
    if !super::installed(db)? {
        return Ok(None);
    }
    let Some(batch) = batch(db, task)? else {
        return Ok(None);
    };
    if batch.cohort.is_none() {
        return Ok(None);
    }
    let peers = peers(db, task, &batch)?;
    if dirty_selected(db, &batch, &peers)? {
        return Ok(None);
    }
    for peer in peers {
        if peer.task != task && peer.may_change_before_review(db)? {
            return Ok(Some(peer.task));
        }
    }
    Ok(None)
}

/// A provisional review reservation must yield to the exact batch whose
/// outstanding effects need to land before that review can be admitted.
pub(crate) fn review_waits_on_batch(
    db: &Connection,
    reviewer: &str,
    member: &str,
) -> CoreResult<bool> {
    let Some(batch) = batch(db, reviewer)? else {
        return Ok(false);
    };
    if batch.cohort.is_none() {
        return Ok(false);
    }
    let peers = peers(db, reviewer, &batch)?;
    if dirty_selected(db, &batch, &peers)?
        || !peers
            .iter()
            .any(|peer| peer.task == member && !peer.released)
    {
        return Ok(false);
    }
    Ok(super::unsettled(db, reviewer)? || review_peer(db, reviewer)?.is_some())
}

/// A same-branch commit stages the whole file, including bytes integrated by
/// another member. The queue checks all such contributors before finishing.
pub(in crate::workspace) fn unsettled_peer_effect(
    db: &Connection,
    task: &str,
    settled_drafts: &std::collections::HashSet<String>,
) -> CoreResult<Option<String>> {
    let Some(batch) = batch(db, task)? else {
        return Ok(None);
    };
    let cohort = batch.cohort.as_ref().map(|cohort| cohort.id.as_str());
    let root = policy::root_tx(db, task)?;
    let target = crate::digest(root.as_bytes());
    let mut statement = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM runtime_events own
         JOIN json_each(own.payload_json,'$.paths') op
         JOIN runtime_events peer ON peer.task_id=?2
         JOIN json_each(peer.payload_json,'$.paths') pp ON pp.value=op.value
         WHERE own.task_id=?1 AND own.actor='runtime' AND peer.actor='runtime'
         AND own.type='ASSIGNMENT_WORKTREE_INTEGRATED' AND peer.type=own.type
         AND ((json_extract(own.payload_json,'$.sprint_cohort')=?3
               AND json_extract(peer.payload_json,'$.sprint_cohort')=?3)
           OR (json_extract(own.payload_json,'$.sprint_dirty_batch')=?4
               AND json_extract(peer.payload_json,'$.sprint_dirty_batch')=?4
               AND json_extract(own.payload_json,'$.ordinary_target')=?5
               AND json_extract(peer.payload_json,'$.ordinary_target')=?5)))",
    )?;
    for peer in peers(db, task, &batch)? {
        if peer.task != task
            && !settled_drafts.contains(&peer.draft)
            && statement.query_row(
                (task, &peer.task, cohort, &batch.batch_id, &target),
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(Some(peer.draft));
        }
    }
    Ok(None)
}

pub(super) fn history(
    db: &Connection,
    task: &str,
    cohort: &Cohort,
) -> CoreResult<Option<(String, String)>> {
    let root = policy::root_tx(db, task)?;
    let root_digest = crate::digest(root.as_bytes());
    Ok(db.query_row(
        "SELECT a.integrated_digest,e.payload_json FROM assignment_worktrees a
         JOIN runtime_events e ON e.id=a.integrated_event AND e.task_id=a.task_id
         JOIN tasks peer ON peer.id=a.task_id JOIN tasks own ON own.id=?1 AND own.project_root=peer.project_root
         LEFT JOIN task_workspaces ps ON ps.task_id=peer.id
         LEFT JOIN task_workspaces os ON os.task_id=own.id
         WHERE coalesce(ps.workspace_root,peer.project_root)=coalesce(os.workspace_root,own.project_root)
         AND a.state='integrated' AND e.type='ASSIGNMENT_WORKTREE_INTEGRATED' AND e.actor='runtime'
         AND json_extract(e.payload_json,'$.sprint_cohort')=?2 AND json_extract(e.payload_json,'$.base')=?3
         AND json_extract(e.payload_json,'$.sprint_target')=?4
         ORDER BY e.id DESC LIMIT 1",
        (task, &cohort.id, &cohort.head, root_digest), |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?)
}
