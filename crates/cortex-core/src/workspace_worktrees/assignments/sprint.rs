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
    Wait(String),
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
    if batch.cohort.is_some() && can_isolate(db, task, revision, node)? {
        for peer in earlier() {
            if peer.planning() || peer.canonical_work(db)? {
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
    for peer in peers(db, task, &batch)? {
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
    if !peers(db, reviewer, &batch)?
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
    let Some(cohort) = &batch.cohort else {
        return Ok(None);
    };
    let mut statement = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM runtime_events own
         JOIN json_each(own.payload_json,'$.paths') op
         JOIN runtime_events peer ON peer.task_id=?2
         JOIN json_each(peer.payload_json,'$.paths') pp ON pp.value=op.value
         WHERE own.task_id=?1 AND own.actor='runtime' AND peer.actor='runtime'
         AND own.type='ASSIGNMENT_WORKTREE_INTEGRATED' AND peer.type=own.type
         AND json_extract(own.payload_json,'$.sprint_cohort')=?3
         AND json_extract(peer.payload_json,'$.sprint_cohort')=?3)",
    )?;
    for peer in peers(db, task, &batch)? {
        if peer.task != task
            && !settled_drafts.contains(&peer.draft)
            && statement.query_row((task, &peer.task, &cohort.id), |row| row.get::<_, bool>(0))?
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
