//! Read-only desktop provider. Each reply observes one committed file prefix
//! or a consistent transaction for queries that still require SQL.
use crate::{
    error::refuse,
    events::{EventStream, StreamFrame, Subscription},
    CoreError, CoreResult, Store,
};
use rusqlite::{Connection, OptionalExtension, Params};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};
use workspace_protocol::{
    core::{CoreCommand, CoreQuery, NativeBody, Protocol, Version},
    events::{DeltaBatch, DeltaOperation, EntityChange, EntityKind, PublicEntity, StreamKey},
    read::{
        FilesWait, QueryReply, ReadPage, ReadReply, TaskDescription, TaskProjection,
        CHECKOUT_WAIT_NO_ACTIVE_WORK, CHECKOUT_WAIT_WORK_CONTINUES,
    },
};

pub(super) fn row(db: &Connection, sql: &str, params: impl Params) -> CoreResult<Option<Value>> {
    let mut stmt = db.prepare(sql)?;
    Ok(stmt.query_row(params, json_row).optional()?)
}

fn json_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let stmt = row.as_ref();
    let mut value = serde_json::Map::new();
    for i in 0..stmt.column_count() {
        use rusqlite::types::ValueRef;
        value.insert(
            stmt.column_name(i)?.to_owned(),
            match row.get_ref(i)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(n) => json!(n),
                ValueRef::Text(s) => json!(String::from_utf8_lossy(s)),
                ValueRef::Blob(_) => Value::Null,
            },
        );
    }
    Ok(Value::Object(value))
}

fn field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v[key].as_str()
}
fn ver(n: i64) -> CoreResult<Version> {
    Version::new(n).map_err(CoreError::Refused)
}
fn number(v: &Value, key: &str) -> i64 {
    v[key].as_i64().unwrap_or(0)
}
fn lifecycle(state: &str) -> (&'static str, &'static str) {
    match state {
        "CREATED" => ("planning", "starting"),
        "PLANNING" | "PLAN_READY" => ("planning", "running"),
        "EXECUTING" => ("execution", "running"),
        "REVIEWING" => ("review", "running"),
        "VERIFYING" => ("verification", "running"),
        "RECONCILING" | "ANSWER_READY" => ("finalizing", "running"),
        "WAITING_USER" => ("waiting", "waiting_user"),
        "RECOVERING" => ("recovery", "recovering"),
        "BLOCKED" => ("blocked", "blocked"),
        "FAILED" => ("failed", "failed"),
        "CANCELLED" => ("stopped", "stopped"),
        "COMPLETED" => ("result", "result"),
        "PAUSED" => ("paused", "paused"),
        _ => ("unknown", "unknown"),
    }
}

pub(crate) const CLOSE_UNCONFIRMED: &str = "tasks.close_unconfirmed";
pub(crate) const CLOSED_UNCONFIRMED: &str = "owner_closed_unconfirmed";
pub(crate) const CONTRADICTORY_EVIDENCE: &str = "contradictory_evidence";

// Internal request identities are not accepted as client request IDs. The receipt
// belongs to the Workspace task and execution pointer, not to a disputed runtime owner.
pub(crate) fn unconfirmed_close_key(
    db: &Connection,
    task: &str,
    execution: &str,
) -> CoreResult<String> {
    let generation: Option<i64> = db.query_row(
        "SELECT max(v.id) FROM workspace_executions e JOIN runtime_events v ON v.task_id=e.runtime_task_id
         WHERE e.execution_id=? AND e.task_id=? AND v.type='TASK_REOPENED'
         AND json_extract(v.payload_json,'$.origin')='owner_rework'",
        (execution, task), |r| r.get(0),
    )?;
    // The wire Identity allows any string up to 128 characters.
    let generation = generation.map(|id| id.to_string()).unwrap_or_default();
    Ok(format!("/close-unconfirmed/{task}/{generation:0>129}"))
}

pub(crate) fn unconfirmed_close_at(
    db: &Connection,
    project: &str,
    root: &str,
    id: &str,
    execution: &str,
) -> CoreResult<Option<String>> {
    let close = row(
        db,
        "SELECT json_extract(w.receipt_json,'$.closedAt') AS closed_at
         FROM workspace_requests w JOIN workspace_projects p USING(project_id)
         WHERE w.project_id=? AND p.project_root=? AND w.actor_id=p.activated_by
         AND w.request_id=? AND w.operation=?
         AND json_extract(w.receipt_json,'$.executionId')=?",
        (
            project,
            root,
            unconfirmed_close_key(db, id, execution)?,
            CLOSE_UNCONFIRMED,
            execution,
        ),
    )?;
    Ok(close
        .as_ref()
        .and_then(|v| field(v, "closed_at"))
        .map(str::to_owned))
}

pub fn task_records(
    db: &Connection,
    project: &str,
    root: &str,
    id: &str,
) -> CoreResult<Option<TaskProjection>> {
    task_with_disposition(db, project, root, id, true, false)
}

/// The bounded task detail and state reads include the waiting branches.
pub fn task_detail(
    db: &Connection,
    project: &str,
    root: &str,
    id: &str,
) -> CoreResult<Option<TaskProjection>> {
    task_with_disposition(db, project, root, id, true, true)
}

pub(crate) fn read_orchestration_waits(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Vec<workspace_protocol::read::OrchestrationWait>> {
    use workspace_protocol::read::OrchestrationWait;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    // A terminal task is historical evidence, not an actionable wait.  Guard
    // the whole reconstruction so a late event or an unfinished node cannot
    // leak a stale branch into the detail projection after settlement.
    let active: bool = db.query_row(
        "SELECT state NOT IN ('COMPLETED','FAILED','CANCELLED') FROM runtime_tasks WHERE task_id=? AND revision=?",
        (task, revision),
        |r| r.get(0),
    )?;
    if !active {
        return Ok(out);
    }
    let mut add = |node: Option<String>,
                   assignment: Option<String>,
                   rev: i64,
                   reason: &str,
                   actor: &str,
                   resume: &str,
                   recheck_at: Option<String>| {
        // A wait names a branch of an accepted plan. Before the first plan revision there is none, and the wire
        // schema (`PositiveDecimal`) refuses revision 0: one such row would make the whole board read invalid.
        if rev < 1 {
            return;
        }
        let key = format!(
            "{}|{}|{}",
            node.as_deref().unwrap_or(""),
            assignment.as_deref().unwrap_or(""),
            reason
        );
        if !seen.insert(key) {
            return;
        }
        out.push(OrchestrationWait {
            node,
            revision: ver(rev.max(0)).expect("nonnegative revision"),
            assignment_ref: assignment,
            reason: reason.into(),
            next_actor: actor.into(),
            resume_when: resume.into(),
            recheck_at,
        });
    };
    if let Some(assignment) =
        crate::workspace::worktrees::assignments::disposition::consultation::waiting(
            db, task, revision,
        )?
    {
        add(
            None,
            Some(assignment),
            revision,
            "checkout_consultation",
            "agent",
            "The coordinator is reviewing how to handle the retained checkout.",
            None,
        );
    }
    let mut stmt = db.prepare(
        "SELECT json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.assignment_ref'),
            json_extract(e.payload_json,'$.holder_task'),coalesce(json_extract(e.payload_json,'$.sprint_settlement'),0)
         FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
          AND n.revision=?2 AND n.node_id=json_extract(e.payload_json,'$.node')
         WHERE e.task_id=?1 AND e.type='NATIVE_WRITE_CONFLICT_WAITING' AND n.status='pending'
         AND (json_extract(e.payload_json,'$.holder_task') IS NULL OR json_extract(e.payload_json,'$.sprint_settlement')=1 OR EXISTS (SELECT 1 FROM runtime_tasks h
           WHERE h.task_id=json_extract(e.payload_json,'$.holder_task') AND h.state NOT IN ('COMPLETED','FAILED','CANCELLED')))
         AND e.id>coalesce((SELECT max(p.id) FROM runtime_events p WHERE p.task_id=e.task_id
           AND ((p.type='PLAN_ACCEPTED' AND json_extract(p.payload_json,'$.revision')=?2)
             OR p.type='NATIVE_WRITE_CONFLICT_WAIT_ENDED')),0)
         AND (coalesce(json_extract(e.payload_json,'$.sprint_settlement'),0)=0 OR NOT EXISTS
             (SELECT 1 FROM runtime_events later WHERE later.task_id=e.task_id AND later.id>e.id AND later.type IN
              ('ASSIGNMENT_CREATED','NATIVE_WRITE_CONFLICT_WAITING','USER_STEERING','USER_ANSWER_RECEIVED')))
         ORDER BY e.id DESC",
    )?;
    for row in stmt.query_map((task, revision), |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })? {
        let (node, assignment, holder, sprint_queue) = row?;
        if sprint_queue
            && !crate::scheduler::policy::write_conflict(db, task)?.is_some_and(|wait| {
                wait["sprint_settlement"] == true
                    && wait["node"].as_str() == node.as_deref()
                    && wait["holder_task"].as_str() == holder.as_deref()
            })
        {
            continue;
        }
        add(
            node,
            assignment,
            revision,
            if sprint_queue {
                "sprint_settlement"
            } else {
                "file_scope"
            },
            "runtime",
            if sprint_queue {
                "sprint_peer_settled"
            } else {
                "file_holder_releases"
            },
            None,
        );
    }
    let mut stmt = db.prepare(
        "SELECT json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.assignment_ref')
         FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
          AND n.revision=?2 AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id=?1 AND e.type='NATIVE_WORKER_CAPACITY_WAITING' AND n.status='running'
         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
           AND x.type='NATIVE_WORKER_CAPACITY_WAIT_ENDED'
           AND json_extract(x.payload_json,'$.assignment_ref')=json_extract(e.payload_json,'$.assignment_ref'))
         ORDER BY e.id DESC",
    )?;
    for row in stmt.query_map((task, revision), |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
        ))
    })? {
        let (node, assignment) = row?;
        add(
            node,
            assignment,
            revision,
            "engine_capacity",
            "runtime",
            "engine_slot_released",
            None,
        );
    }
    for (node, assignment, reason, detail) in resource_waits(db, task)? {
        let resume = if reason.starts_with("memory_") {
            "memory_recovers"
        } else if reason == "service_upgrade_hold" {
            "service_upgrade_finished"
        } else {
            "resource_slot_released"
        };
        add(
            node,
            assignment,
            revision,
            detail.as_deref().unwrap_or(&reason),
            "runtime",
            resume,
            None,
        );
    }
    // A pending node whose predecessor is not complete is a real graph wait.
    // Keep the predecessor id in the reason so the detail view names the branch
    // that will release it. Independent ready/running nodes are never included.
    let mut stmt = db.prepare(
        "SELECT n.node_id,dep.value
         FROM runtime_nodes n JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
         JOIN json_each(n.dependencies_json) dep
         LEFT JOIN runtime_nodes p ON p.task_id=n.task_id AND p.revision=n.revision
           AND p.node_id=dep.value
         WHERE n.task_id=?1 AND n.revision=?2 AND n.status='pending'
           AND (p.node_id IS NULL OR p.status!='completed')
         ORDER BY n.rowid",
    )?;
    for row in stmt.query_map((task, revision), |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (node, predecessor) = row?;
        add(
            Some(node),
            None,
            revision,
            &format!("dependency:{predecessor}"),
            "task",
            "dependency_completed",
            None,
        );
    }
    use crate::lifecycle::waits::dependency;
    for wait in dependency::parked_waits(db, task, revision)? {
        let node = wait["node_id"].as_str().map(str::to_owned);
        let assignment = wait["assignment_ref"].as_str().map(str::to_owned);
        if let Some(producer) = wait["producer"].as_str() {
            add(
                node,
                assignment,
                revision,
                &format!("dependency:{producer}"),
                "task",
                "dependency_completed",
                None,
            );
        } else {
            add(
                node,
                assignment,
                revision,
                "handoff",
                "runtime",
                "coordinator_handoff",
                None,
            );
        }
    }
    // A handoff is an open, node-local runtime decision. It disappears after
    // the exact assignment is retried or after the task reaches a terminal state.
    let mut stmt = db.prepare(
        "SELECT json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.assignment_ref')
         FROM runtime_events e JOIN runtime_tasks t ON t.task_id=e.task_id
         JOIN runtime_nodes n ON n.task_id=e.task_id AND n.revision=t.revision
           AND n.node_id=json_extract(e.payload_json,'$.node')
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id=?1 AND t.revision=?2 AND t.state='EXECUTING'
           AND e.type='HANDOFF_COORDINATOR_REQUIRED' AND n.status='failed'
           AND NOT EXISTS (SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
             AND x.type='ASSIGNMENT_RETRIED'
             AND json_extract(x.payload_json,'$.node')=json_extract(e.payload_json,'$.node')
             AND json_extract(x.payload_json,'$.revision')=?2)
           AND NOT EXISTS (SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
             AND x.type='HANDOFF_COORDINATOR_FALLBACK'
             AND json_extract(x.payload_json,'$.node')=json_extract(e.payload_json,'$.node')
             AND json_extract(x.payload_json,'$.revision')=?2
             AND json_extract(x.payload_json,'$.assignment_ref')=json_extract(e.payload_json,'$.assignment_ref'))
         ORDER BY e.id DESC")?;
    for row in stmt.query_map((task, revision), |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
        ))
    })? {
        let (node, assignment) = row?;
        add(
            node,
            assignment,
            revision,
            "handoff",
            "runtime",
            "coordinator_handoff",
            None,
        );
    }
    let mut stmt = db.prepare(
        "SELECT json_extract(e.payload_json,'$.node'),json_extract(e.payload_json,'$.assignment_ref'),json_extract(e.payload_json,'$.reason')
         FROM runtime_events e
         WHERE e.task_id=?1 AND e.type='NATIVE_PROVIDER_ROUTE_WAITING'
         AND EXISTS (SELECT 1 FROM runtime_tasks t WHERE t.task_id=e.task_id AND
             (json_extract(e.payload_json,'$.revision') IS NULL OR json_extract(e.payload_json,'$.revision')=t.revision) AND
             EXISTS (SELECT 1 FROM task_owners o WHERE o.task_id=t.task_id AND
                 (json_extract(e.payload_json,'$.owner_epoch') IS NULL OR json_extract(e.payload_json,'$.owner_epoch')=o.epoch)))
         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
           AND x.type='NATIVE_PROVIDER_ROUTE_WAIT_ENDED' AND json_extract(x.payload_json,'$.wait_id')=json_extract(e.payload_json,'$.wait_id'))
         ORDER BY e.id DESC",
    )?;
    for row in stmt.query_map([task], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    })? {
        let (node, assignment, reason) = row?;
        add(
            node,
            assignment,
            revision,
            reason.as_deref().unwrap_or("provider_capacity"),
            "runtime",
            "provider_recheck",
            None,
        );
    }
    for wait in crate::lifecycle::obstacles::open_actions(db, task)? {
        let node = wait["node"].as_str().map(str::to_owned);
        let assignment = wait["assignment_ref"].as_str().map(str::to_owned);
        add(
            node,
            assignment,
            wait["revision"].as_i64().unwrap_or(revision),
            wait["kind"].as_str().unwrap_or("owner_action"),
            "owner",
            "owner_action",
            None,
        );
    }
    for wait in crate::lifecycle::obstacles::open_decisions(db, task)? {
        let node = wait["node"].as_str().map(str::to_owned);
        let assignment = wait["assignment_ref"].as_str().map(str::to_owned);
        add(
            node,
            assignment,
            wait["revision"].as_i64().unwrap_or(revision),
            "owner_decision",
            "owner",
            "owner_decision",
            None,
        );
    }
    // Older stores may retain an open question from a replaced worker. Use
    // the same authority as the decision card before showing an owner wait.
    let mut restart_questions = None;
    let mut stmt = db.prepare(
        "SELECT n.node_id,n.assignment_ref,q.id,q.assignment_ref IS NOT NULL FROM pending_questions q
         LEFT JOIN runtime_nodes n ON n.task_id=q.task_id AND n.assignment_ref=q.assignment_ref
         WHERE q.task_id=?1 AND q.status='open' ORDER BY q.id",
    )?;
    for row in stmt.query_map([task], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, bool>(3)?,
        ))
    })? {
        let (node, assignment, question, worker) = row?;
        if worker {
            use crate::lifecycle::waits;
            if restart_questions.is_none() {
                let mut stale = BTreeSet::new();
                for wait in waits::projection_tx(db, task)? {
                    use crate::lifecycle::transition::question::RestartDecision;
                    if matches!(
                        waits::restart_question_decision(db, &wait)?,
                        RestartDecision::Replaced | RestartDecision::Superseded
                    ) {
                        stale.extend(waits::question_ids(&wait));
                    }
                }
                restart_questions = Some(stale);
            }
            if restart_questions
                .as_ref()
                .is_some_and(|ids| ids.contains(&question))
            {
                continue;
            }
        }
        add(
            node,
            assignment,
            revision,
            "owner_question",
            "owner",
            "owner_answer",
            None,
        );
    }
    for wait in crate::lifecycle::obstacles::open_waits(db, task)? {
        if wait["revision"]
            .as_i64()
            .is_some_and(|wait_revision| wait_revision != revision)
        {
            continue;
        }
        let at = wait["next_check_at"].as_i64().and_then(|seconds| {
            chrono::DateTime::from_timestamp(seconds, 0).map(|d| d.to_rfc3339())
        });
        add(
            wait["node"].as_str().map(str::to_owned),
            None,
            wait["revision"].as_i64().unwrap_or(revision),
            "external_outage",
            "runtime",
            "external_recheck",
            at,
        );
    }
    if let Some(missing) = crate::lifecycle::liveness::exposed(db, task)? {
        add(
            None,
            None,
            revision,
            "no_live_attempt",
            if missing["owner"] == true {
                "owner"
            } else {
                "agent"
            },
            if missing["owner"] == true {
                "owner_review_or_next_recovery"
            } else {
                "coordinator_recovery"
            },
            None,
        );
    }
    use crate::lifecycle::effects::{self, Purpose, Verdict};
    if effects::assess(db, task, Purpose::Recovery)? == Verdict::Blocked {
        add(
            None,
            None,
            revision,
            "effect_uncertain",
            "runtime",
            "effect_settlement",
            None,
        );
    }
    Ok(out)
}

pub(super) fn task(
    db: &Connection,
    project: &str,
    root: &str,
    id: &str,
) -> CoreResult<Option<TaskProjection>> {
    task_with_disposition(db, project, root, id, true, false)
}

/// The task as the Workspace window reads it: the board, the task pages and the live deltas.
/// The waiting branches (named wait, who acts, what resumes it) travel with the
/// listed task itself. A terminal task lists none, and the
/// task version moves with every event that opens or ends a wait, so a delta reaches the
/// window when its waits change.
pub(super) fn listed_task(
    db: &Connection,
    project: &str,
    root: &str,
    id: &str,
) -> CoreResult<Option<TaskProjection>> {
    task_with_disposition(db, project, root, id, true, true)
}

pub(crate) fn task_with_disposition(
    db: &Connection,
    project: &str,
    root: &str,
    id: &str,
    include_unconfirmed_close: bool,
    include_waits: bool,
) -> CoreResult<Option<TaskProjection>> {
    let sql = format!(
        "{} WHERE t.project_id=? AND t.task_id=?",
        task_card_columns(db)?
    );
    let mut query = db.prepare(&sql)?;
    let Some(row) = query.query_row((project, id), json_row).optional()? else {
        return Ok(None);
    };
    task_card(
        Some(db),
        project,
        root,
        &row,
        include_unconfirmed_close,
        include_waits,
    )
    .map(Some)
}

// Keep the large runtime plan and result text out of every card read. The
// joins still allow a draft, an incomplete start and an unbound execution to
// reach the same projection and fail-closed binding checks.
const TASK_CARD_COLUMNS_BASE: &str = "
    SELECT t.task_id,t.description,t.created_at,t.version,t.execution_id,
           json_extract(%OPTIONS%,'$.planningSprintId') AS planning_sprint_id,
           e.runtime_task_id,e.acp_session_id,e.owner_epoch AS execution_epoch,
           s.task_id AS session_task,s.project_root AS session_root,
           ow.epoch AS owner_epoch,st.state AS start_state,
           r.task_id AS runtime_row,r.state,r.revision,r.blocker,r.updated_at,
           base.project_root,org.wait_reason
    FROM workspace_tasks t
    %OPTIONS_JOIN%
    LEFT JOIN workspace_executions e ON e.execution_id=t.execution_id AND e.task_id=t.task_id
    LEFT JOIN acp_host_sessions s ON s.session_id=e.acp_session_id
    LEFT JOIN task_owners ow ON ow.task_id=e.runtime_task_id
    LEFT JOIN workspace_starts st ON st.execution_id=e.execution_id
    LEFT JOIN tasks base ON base.id=e.runtime_task_id
    LEFT JOIN runtime_tasks r ON r.task_id=base.id
    LEFT JOIN task_orchestration org ON org.task_id=r.task_id";

fn task_card_columns(db: &Connection) -> CoreResult<String> {
    let has_hot: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='workspace_task_options_hot')",
        [], |r| r.get(0),
    )?;
    let (options, join) = if has_hot {
        ("COALESCE(h.options_json,json_remove(o.options_json,'$.attachments'))", "LEFT JOIN workspace_task_options o ON o.task_id=t.task_id\n    LEFT JOIN workspace_task_options_hot h ON h.task_id=t.task_id")
    } else {
        (
            "json_remove(o.options_json,'$.attachments')",
            "LEFT JOIN workspace_task_options o ON o.task_id=t.task_id",
        )
    };
    Ok(TASK_CARD_COLUMNS_BASE
        .replace("%OPTIONS%", options)
        .replace("%OPTIONS_JOIN%", join))
}

const BOARD_TASK_LIMIT: i64 = 1000;

pub use crate::store::owner_commands::DraftDisplay as PendingBoardDraft;

impl PendingBoardDraft {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn payload(&self) -> &Value {
        &self.payload
    }

    fn card(&self, project: &str, root: &str) -> CoreResult<TaskProjection> {
        let description = if self.description_truncated {
            ""
        } else {
            &self.description
        };
        let mut card = task_card(
            None,
            project,
            root,
            &json!({
                "task_id": self.id,
                "created_at": self.created_at,
                "description": description,
                "version": 1,
            }),
            true,
            true,
        )?;
        if self.description_truncated {
            card.description_availability = Some("unavailable".into());
            card.warnings
                .push("description_unavailable:page_limit".into());
            card.description_preview = Some(self.description.clone());
        }
        Ok(card)
    }
}

/// Read durable draft acknowledgements within the same checkout-authorized
/// transaction that reads the corresponding materialized task rows.
pub fn pending_board_drafts(
    db: &Connection,
    project: &str,
    actor: &str,
    root: &str,
) -> CoreResult<Vec<PendingBoardDraft>> {
    project_row(db, project, actor, root)?;
    crate::store::owner_commands::pending_drafts(db, project, actor, std::path::Path::new(root))
}

fn board_tasks_on(
    db: &Connection,
    project: &str,
    root: &str,
    pending: &[PendingBoardDraft],
) -> CoreResult<Vec<TaskProjection>> {
    let count: i64 = db.query_row(
        "SELECT count(*) FROM (SELECT 1 FROM workspace_tasks WHERE project_id=? LIMIT ?)",
        rusqlite::params![project, BOARD_TASK_LIMIT + 1],
        |row| row.get(0),
    )?;
    if count as usize + pending.len() > BOARD_TASK_LIMIT as usize {
        return refuse("board_too_large");
    }
    let mut items = listed_tasks_on(db, project, root)?;
    for draft in pending {
        items.push(draft.card(project, root)?);
    }
    Ok(items)
}

fn owner_task_detail_on(
    db: &Connection,
    project: &str,
    actor: &str,
    root: &str,
    id: &str,
) -> CoreResult<TaskProjection> {
    if let Some(task) = task_detail(db, project, root, id)? {
        return Ok(task);
    }
    let pending = pending_board_drafts(db, project, actor, root)?;
    pending
        .iter()
        .find(|draft| draft.id() == id)
        .ok_or(CoreError::Refused("not_found"))?
        .card(project, root)
}

fn task_page_binding(
    generation: &str,
    project: &str,
    version: Version,
    high: Version,
    limit: u16,
    pending: &[PendingBoardDraft],
) -> CoreResult<String> {
    let mut identity = json!([generation, project, version, high, limit]);
    if !pending.is_empty() {
        identity.as_array_mut().unwrap().push(json!(pending
            .iter()
            .map(PendingBoardDraft::id)
            .collect::<Vec<_>>()));
    }
    Ok(crate::digest(&serde_json::to_vec(&identity)?))
}

fn task_page_on(
    db: &Connection,
    project: &str,
    root: &str,
    page: &workspace_protocol::core::Page,
    binding: &str,
    pending: &[PendingBoardDraft],
    high: Version,
) -> CoreResult<ReadPage<TaskProjection>> {
    render_task_page(
        project,
        root,
        page,
        binding,
        pending,
        high,
        |after| {
            Ok(db
            .prepare("SELECT sequence,task_id FROM workspace_tasks WHERE project_id=? AND sequence>? ORDER BY sequence LIMIT ?")?
            .query_map(rusqlite::params![project, after, page.limit + 1], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?)
        },
        |id| listed_task(db, project, root, &id)?.ok_or(CoreError::Refused("snapshot_expired")),
    )
}

fn render_task_page<T>(
    project: &str,
    root: &str,
    page: &workspace_protocol::core::Page,
    binding: &str,
    pending: &[PendingBoardDraft],
    high: Version,
    rows_after: impl FnOnce(i64) -> CoreResult<Vec<(i64, T)>>,
    render: impl Fn(T) -> CoreResult<TaskProjection>,
) -> CoreResult<ReadPage<TaskProjection>> {
    let cursor = page.cursor.as_deref();
    let on_pending = cursor.is_some_and(|cursor| cursor.starts_with("nt3."));
    let (after, mut pending_offset) = if on_pending {
        let offset = parse_cursor(cursor, "nt3", binding)? as usize;
        if offset == 0 || offset >= pending.len() {
            return refuse("invalid_cursor");
        }
        (0, offset)
    } else {
        (parse_cursor(cursor, "nt2", binding)?, 0)
    };
    let rows = if on_pending {
        Vec::new()
    } else {
        rows_after(after)?
    };
    let row_count = rows.len();

    let limit = page.limit as usize;
    let mut items = Vec::new();
    let mut bytes = 0;
    let mut consumed = after;
    let mut add = |item: TaskProjection| -> CoreResult<bool> {
        let size = serde_json::to_vec(&item)?.len() + 1;
        if !items.is_empty() && bytes + size > 58_000 {
            return Ok(false);
        }
        bytes += size;
        items.push(item);
        Ok(true)
    };
    let mut materialized_count = 0;
    for (sequence, row) in rows.into_iter().take(limit) {
        if !add(render(row)?)? {
            break;
        }
        materialized_count += 1;
        consumed = sequence;
    }
    if row_count == materialized_count {
        let end = pending
            .len()
            .min(pending_offset + limit - materialized_count);
        while pending_offset < end {
            if !add(pending[pending_offset].card(project, root)?)? {
                break;
            }
            pending_offset += 1;
        }
    }
    let next_cursor = if row_count > materialized_count {
        Some(format!("nt2.{binding}.{consumed}"))
    } else if pending_offset < pending.len() {
        Some(if pending_offset == 0 {
            format!("nt2.{binding}.{consumed}")
        } else {
            format!("nt3.{binding}.{pending_offset}")
        })
    } else {
        None
    };
    Ok(ReadPage {
        items,
        next_cursor,
        high_watermark: high,
        tail_cursor: None,
        prev_cursor: None,
        decision_revision: None,
    })
}

fn listed_tasks_on(db: &Connection, project: &str, root: &str) -> CoreResult<Vec<TaskProjection>> {
    let sql = format!(
        "{} WHERE t.project_id=? ORDER BY t.sequence LIMIT 1000",
        task_card_columns(db)?
    );
    let mut query = db.prepare(&sql)?;
    let mut cards = Vec::new();
    for row in query.query_map([project], json_row)? {
        cards.push(task_card(Some(db), project, root, &row?, true, true)?);
    }
    Ok(cards)
}

fn task_card(
    db: Option<&Connection>,
    project: &str,
    root: &str,
    t: &Value,
    include_unconfirmed_close: bool,
    include_waits: bool,
) -> CoreResult<TaskProjection> {
    task_card_on(db, None, project, root, t, include_unconfirmed_close, include_waits)
}

pub(crate) fn task_card_on(
    db: Option<&Connection>,
    facts: Option<&FileCardFacts>,
    project: &str,
    root: &str,
    t: &Value,
    include_unconfirmed_close: bool,
    include_waits: bool,
) -> CoreResult<TaskProjection> {
    let id = field(t, "task_id").ok_or(CoreError::Refused("invalid_task"))?;
    let mut phase = "not_started";
    let mut state = "not_started";
    let mut runtime_state = None;
    let mut reason = None;
    let mut files_wait_context = None;
    let mut checkout_wait_work_continues = None;
    let mut orchestration_waits = Vec::new();
    let mut at = field(&t, "created_at").map(str::to_owned);
    let mut warnings = Vec::new();
    let mut route = None;
    let mut coordinator_resolution = None;
    let mut automatic_continuation = None;
    let mut draft_binding = None;
    if let Some(execution) = field(&t, "execution_id") {
        macro_rules! read {
            ($sql_db:ident => $sql:expr, $file_facts:ident => $file:expr) => {
                match (db, facts) {
                    (Some($sql_db), _) => $sql,
                    (None, Some($file_facts)) => $file,
                    (None, None) => return refuse("snapshot_expired"),
                }
            };
        }
        phase = "unknown";
        state = "unknown";
        if let Some(runtime) = field(t, "runtime_task_id") {
            let valid_binding =
                field(t, "session_root") == Some(root) && field(t, "session_task") == Some(runtime);
            let epoch = number(t, "owner_epoch");
            if valid_binding && epoch > 0 && epoch == number(t, "execution_epoch") {
                if let Some(session_id) = field(t, "acp_session_id") {
                    draft_binding = Some(workspace_protocol::read::DraftBinding {
                        runtime_task_id: runtime.to_owned(),
                        session_id: session_id.to_owned(),
                        owner_epoch: ver(epoch)?,
                    });
                }
            }
            if field(t, "runtime_row").is_some() {
                let r = t;
                let raw = field(r, "state").unwrap_or("");
                let mapped = lifecycle(raw);
                let valid = valid_binding
                    && field(r, "project_root") == Some(root)
                    && epoch == number(t, "execution_epoch")
                    && number(r, "revision") >= 0
                    && !(raw == "COMPLETED" && field(r, "blocker").is_some_and(|s| !s.is_empty()))
                    && field(t, "start_state") != Some("unknown");
                if valid {
                    (phase, state) = mapped;
                    if include_waits {
                        orchestration_waits =
                            read!(db => read_orchestration_waits(db, runtime, number(r, "revision"))?, facts => file_card_waits::project(facts, runtime, number(r, "revision"))?);
                    }
                    automatic_continuation = read!(db => crate::lifecycle::automatic::projection(db, runtime)?, facts => file_card_routes::automatic_continuation(facts, runtime));
                    if let Some(value) = automatic_continuation.as_mut() {
                        let review_stop = (matches!(raw, "WAITING_USER" | "BLOCKED" | "FAILED")
                            && field(r, "blocker") == Some("review_incomplete"))
                            || (matches!(
                                value["pause"]["kind"].as_str(),
                                Some("continuation_cap" | "owner_blocker")
                            ) && value["pause"]["reason"] == "review_incomplete");
                        if let Some(db) = db { automatic_facts(db, runtime, review_stop, value)?; }
                    }
                    if automatic_continuation
                        .as_ref()
                        .is_some_and(|v| v["pause"].is_object())
                    {
                        (phase, state) = ("paused", "paused");
                    }
                    // Close task commits the owner's cancellation at admission with this
                    // exact blocker; its finish receipt (and OWNER_TASK_RESOLVED) can still
                    // be refused while an engine exit is unconfirmed. The closed task is the
                    // owner's decision either way, never a run that is waiting for them.
                    // So is Finish chosen on the runtime's stop question (or "finish the
                    // task" given as its answer): `USER_FORCE_FINISHED` closes it as is.
                    if raw == "CANCELLED"
                        && (matches!(
                            field(r, "blocker"),
                            Some("owner_resolved_without_certification" | "user_force_finished")
                        ) || read!(db => crate::workspace::control::owner_resolution_current(db, runtime)?, facts => file_card_recovery::owner_resolution_current(facts, runtime)))
                    {
                        warnings.push("owner_resolved_without_certification".into());
                        if read!(db => row(db, "SELECT 1 FROM runtime_events v WHERE v.task_id=? AND v.type='OWNER_TASK_RESOLVED'
                            AND json_extract(v.payload_json,'$.disposition')='external'
                            AND v.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=v.task_id
                                AND type='TASK_REOPENED'),0) LIMIT 1", [runtime])?.is_some(), facts => file_owner_completed_externally(facts, runtime)) {
                            warnings.push("owner_completed_externally".into());
                        }
                    }
                } else {
                    warnings.push("contradictory_evidence".into());
                }
                if mapped.0 != "unknown" {
                    runtime_state = Some(raw.to_owned());
                }
                at = field(r, "updated_at").map(str::to_owned);
                if state != "unknown" {
                    reason = field(t, "wait_reason").map(str::to_owned);
                    // An answered task is open and idle: it waits for the owner's next message.
                    if raw == "WAITING_USER"
                        && field(r, "blocker") == Some(crate::lifecycle::reconciliation::ANSWERED)
                    {
                        reason = Some(crate::lifecycle::reconciliation::ANSWERED.to_owned());
                    }
                    if raw == "WAITING_USER"
                        && field(r, "blocker") == Some("owner_question_authoring_pending")
                        && read!(db => crate::lifecycle::question_routing::pending(db, runtime)?, facts => file_card_recovery::owner_question_authoring_pending(facts, runtime, number(r,"revision")))
                    {
                        warnings.push("owner_question_authoring_pending".into());
                    }
                    if let Some(pause) = automatic_continuation
                        .as_ref()
                        .and_then(|v| v["pause"]["reason"].as_str())
                    {
                        reason = Some(pause.to_owned());
                    }
                    if matches!(raw, "EXECUTING" | "REVIEWING")
                        && field(r, "blocker")
                            == Some(crate::lifecycle::automatic::RETRY_LIMIT_WAIT)
                    {
                        reason = Some(crate::lifecycle::automatic::RETRY_LIMIT_WAIT.into());
                    }
                    // A task found with no live attempt and no recorded wait says so and
                    // names who acts next, never a plain "Working".
                    if state != "paused" && !matches!(raw, "COMPLETED" | "FAILED" | "CANCELLED") {
                        if let Some(missing) = read!(db => crate::lifecycle::liveness::exposed(db, runtime)?, facts => file_card_recovery::exposed_liveness_facts(facts, runtime)) {
                            warnings.push("task_without_live_attempt".into());
                            if reason.is_none() {
                                reason = missing["text"].as_str().map(str::to_owned);
                            }
                        }
                    }
                    if reason.is_none()
                        && matches!(raw, "EXECUTING" | "PLANNING" | "RECONCILING")
                        && read!(db => crate::workspace::worktrees::assignments::consultation::waiting(db, runtime, number(r, "revision"))?.is_some(), facts => file_checkout_consultation(facts, runtime, number(r, "revision")).is_some())
                    {
                        reason = Some("checkout_consultation".to_owned());
                    }
                    if reason.is_none() && raw == "RECOVERING" {
                        reason = read!(db => native_recovery_reason(db, runtime, r)?, facts => file_card_recovery::native_recovery_reason_facts(facts, runtime, r));
                        if reason.is_none() {
                            if let Some(hold) = read!(db => native_exit_hold(db, runtime)?, facts => file_card_recovery::native_exit_hold_facts(facts, runtime)) {
                                warnings.push(hold.into());
                                // A replan cancelled a live worker and waits for its session to stop:
                                // the same hold, named for the owner with the worker's role.
                                if hold == "process_exit_pending" {
                                    if let Some(roles) = read!(db => cancelled_worker_stopping(db, runtime)?, facts => file_card_recovery::cancelled_worker_roles_facts(facts, runtime)) {
                                        warnings.push("cancelled_worker_stopping".into());
                                        reason = Some(format!("cancelled_worker_stopping:{roles}"));
                                    }
                                }
                            }
                        }
                    }
                    if raw == "PAUSED" {
                        if let Some((role, reference)) =
                            read!(db => crate::workspace::control::external_close_blocker(db, runtime)?, facts => file_external_close_blocker(facts, runtime))
                        {
                            warnings.push("external_close_waiting_for_exit".into());
                            reason =
                                Some(reference.map_or(role.clone(), |reference| {
                                    format!("{role} ({reference})")
                                }));
                        }
                    }
                    // A step queued behind a writer or the owner's Code edit
                    // waits visibly for the affected files; it is not stopped.
                    if matches!(raw, "EXECUTING" | "REVIEWING" | "VERIFYING")
                        || (raw == "RECOVERING"
                            && reason.as_deref() == Some("automatic_continuation_pending"))
                    {
                        if reason.is_none()
                            || reason.as_deref() == Some("automatic_continuation_pending")
                        {
                            if let Some((message, context, warning)) = read!(db => files_wait(db,project,runtime,field(r,"project_root").unwrap_or(""))?, facts => file_card_checkout::files_wait(facts, project, runtime, field(r,"project_root").unwrap_or(""))?) {
                                reason = Some(message);
                                files_wait_context = context;
                                checkout_wait_work_continues = Some(false);
                                if matches!(
                                    warning,
                                    "review_checkout_wait" | "verification_checkout_wait"
                                ) {
                                    warnings.push("waiting_for_files".into());
                                }
                                warnings.push(warning.into());
                            }
                        }
                        // A completed copy whose files wait for another task to finish
                        // writing them names that task and how many files wait.
                        if reason.is_none() && raw == "EXECUTING" {
                            if let Some((message, context)) =
                                read!(db => integration_wait(db, project, runtime)?, facts => file_card_checkout::integration_wait(facts, runtime)?)
                            {
                                reason = Some(message);
                                files_wait_context = context;
                                checkout_wait_work_continues = Some(false);
                                warnings.push("waiting_for_files".into());
                                warnings.push("waiting_for_integration".into());
                            }
                        }
                    }
                    if state == "running" {
                        let now = chrono::Utc::now().timestamp();
                        if let Some(wait) =
                            read!(db => crate::lifecycle::scheduling_watchdog::stale_wait(db, runtime, now)?, facts => file_card_checkout::stale_wait(facts, project, runtime, field(r,"project_root").unwrap_or(""), now)?)
                        {
                            let age = wait["wait_seconds"].as_i64().unwrap_or_default();
                            let duration = format!("{} min", age / 60);
                            if wait["kind"] == "write_lease" {
                                if let Some(message) = reason
                                    .as_mut()
                                    .filter(|_| checkout_wait_work_continues.is_some())
                                {
                                    message.push_str(&format!(" · {duration}"));
                                    warnings.push("stale_scheduling_wait".into());
                                }
                            } else if reason.is_none() {
                                let node = wait["blocker"]["node"].as_str().unwrap_or("?");
                                let producer = wait["blocker"]["producer"].as_str();
                                reason = Some(match producer {
                                    Some(producer) if wait["blocker"]["producer_status"] == "failed" => format!("Step “{node}” is waiting for step “{producer}”, which failed · {duration}"),
                                    Some(producer) => format!("Step “{node}” is waiting for step “{producer}”, which has no active worker · {duration}"),
                                    None => format!("Step “{node}” is waiting for a dependency with no assigned producer · {duration}"),
                                });
                                warnings.push("stale_scheduling_wait".into());
                            }
                        }
                    }
                    if state != "paused"
                        && valid
                        && matches!(
                            raw,
                            "PLANNING" | "EXECUTING" | "REVIEWING" | "VERIFYING" | "RECONCILING"
                        )
                    {
                        let resource_waits = read!(db => resource_waits(db, runtime)?, facts => file_card_resources::project_resource_waits(facts,runtime,raw,number(r,"revision"),epoch,file_card_recovery::starter_stopped(facts,runtime)));
                        let stale_wait = warnings
                            .iter()
                            .any(|warning| warning == "stale_scheduling_wait");
                        if checkout_wait_work_continues.is_some() || stale_wait {
                            let blocked = resource_waits
                                .iter()
                                .filter_map(|(_, assignment, _, _)| assignment.as_deref())
                                .collect::<Vec<_>>();
                            let continues = read!(db => !checkout_wait_workers(db,runtime,raw,number(r,"revision"),epoch,&blocked,stale_wait)?.is_empty(), facts => file_card_resources::checkout_work_continues(facts,runtime,raw,number(r,"revision"),epoch,&blocked,stale_wait));
                            if stale_wait {
                                let warning = if continues {
                                    "stale_wait_work_continues"
                                } else {
                                    "stale_wait_no_active_work"
                                };
                                warnings.push(warning.into());
                            }
                            if checkout_wait_work_continues.is_some() {
                                checkout_wait_work_continues = Some(continues);
                            }
                        }
                        if let Some((_, _, code, detail)) = resource_waits.into_iter().next() {
                            let (warning, message) = read!(db => resource_notice(db, runtime, &code)?, facts => resource_notice_for_language(&code, file_card_resources::russian(facts, runtime)));
                            warnings.push(warning.into());
                            if reason.is_none() {
                                reason = Some(detail.unwrap_or_else(|| message.into()));
                            }
                        }
                    }
                    if state != "paused" {
                        if let Some(wait) = read!(db => provider_route_wait(db, runtime)?, facts => file_card_resources::provider_route_wait(facts, runtime)?) {
                            warnings.push("waiting_for_provider_capacity".into());
                            if reason.is_none() {
                                reason = Some(wait.into());
                            }
                        }
                    }
                    if matches!(raw, "EXECUTING" | "REVIEWING") {
                        if read!(db => worker_capacity_wait(db, runtime)?, facts => file_card_resources::worker_capacity_wait(facts, runtime)) {
                            warnings.push("waiting_for_engine_capacity".into());
                            if reason.is_none() {
                                reason = Some(read!(db => engine_capacity_notice(db, runtime)?, facts => file_card_resources::engine_capacity_notice(facts, runtime)).into());
                            }
                        }
                        if state == "running"
                            && !read!(db => execution_activity_confirmed(db,runtime,raw,number(r,"revision"),epoch)?, _facts => t["file_activity_confirmed"] == true)
                        {
                            warnings.push("execution_activity_unconfirmed".into());
                            warnings.push(
                                read!(db => unconfirmed_activity_waiter(db,runtime,raw,number(r,"revision"))?, _facts => field(t,"file_activity_waiter").unwrap_or("activity_waiting_for_coordinator_turn"))
                                .into(),
                            );
                        }
                    }
                }
            } else if valid_binding
                && epoch >= number(t, "execution_epoch")
                && matches!(field(t, "start_state"), Some("claimed" | "dispatched"))
                && field(t, "project_root") == Some(root)
            {
                (phase, state) = ("planning", "starting");
                if read!(db => row(db,"SELECT task_id FROM task_stopped WHERE task_id=?", [runtime])?.is_some(), facts => file_card_recovery::starter_stopped(facts, runtime)) {
                    (phase,state)=("stopped","stopped");
                } else if let Some(notice)=read!(db => row(db,"SELECT payload_json FROM task_events WHERE task_id=? AND event_type='progress' AND assignment_ref IS NULL AND json_valid(payload_json) AND json_extract(payload_json,'$.message_key') IN ('engine_retry.launch','engine_retry.gave_up','engine_retry.recovered') ORDER BY id DESC LIMIT 1", [runtime])?, facts => facts.rows("task_events", runtime).next_back().cloned()) {
                    let value: Value=serde_json::from_str(field(&notice,"payload_json").unwrap_or("{}"))?;
                    match field(&value,"message_key") {
                        Some("engine_retry.launch") => warnings.push("engine_launch_retrying".into()),
                        Some("engine_retry.gave_up") => { (phase,state)=("blocked","blocked"); warnings.push("engine_launch_failed".into()); },
                        _ => (),
                    }
                    if !warnings.is_empty() { reason=field(&value,"note").map(|s|s.chars().take(1000).collect()); }
                }
            }
            route = read!(db => fallback_route(db, runtime)?.or(observed_route(db, runtime)?), facts => file_card_routes::route(facts,runtime));
            coordinator_resolution = read!(db => coordinator_resolution_of(db, runtime)?, facts => file_card_routes::coordinator_resolution(facts, runtime));
        }
        if state == "unknown" && warnings.is_empty() {
            warnings.push("contradictory_evidence".into());
        }
        if let Some(closed_at) = if include_unconfirmed_close {
            read!(db => unconfirmed_close_at(db, project, root, id, execution)?, facts => file_unconfirmed_close_at(facts, project, id, execution, field(t,"runtime_task_id")))
        } else {
            None
        } {
            // Close the card, not a process we cannot safely identify.
            (phase, state) = ("unknown", "unknown");
            runtime_state = None;
            reason = None;
            files_wait_context = None;
            checkout_wait_work_continues = None;
            at = Some(closed_at);
            route = None;
            coordinator_resolution = None;
            automatic_continuation = None;
            warnings = vec![CONTRADICTORY_EVIDENCE.into(), CLOSED_UNCONFIRMED.into()];
        }
    }
    if let Some(continues) = checkout_wait_work_continues {
        warnings.push(
            if continues {
                CHECKOUT_WAIT_WORK_CONTINUES
            } else {
                CHECKOUT_WAIT_NO_ACTIVE_WORK
            }
            .into(),
        );
    }
    let mut result = TaskProjection {
        task_id: id.into(),
        planning_sprint_id: field(t, "planning_sprint_id").map(str::to_owned),
        description: field(t, "description").unwrap_or("").into(),
        title: None,
        title_availability: "not_connected".into(),
        version: ver(number(t, "version"))?,
        execution_id: field(t, "execution_id").map(str::to_owned),
        draft_binding,
        phase: phase.into(),
        runtime_state,
        execution_state: state.into(),
        wait_reason: reason,
        orchestration_waits,
        files_wait: files_wait_context,
        last_confirmed_at: at,
        coordinator_route: route,
        coordinator_resolution,
        automatic_continuation,
        warnings,
        description_availability: None,
        description_preview: None,
    };
    use crate::store::owner_commands::{CARD_BYTES as TASK_ROW_BYTES, PREVIEW_BYTES};
    if t["file_description_truncated"] == true
        || result.description.len() > TASK_ROW_BYTES
        || serde_json::to_vec(&result)?.len() > TASK_ROW_BYTES
    {
        let mut end = result.description.len().min(PREVIEW_BYTES);
        while !result.description.is_char_boundary(end) {
            end -= 1;
        }
        let preview = result.description[..end].to_owned();
        // Keep the editable field empty for clients that do not know about detail hydration.
        result.description = String::new();
        result.description_availability = Some("unavailable".into());
        result
            .warnings
            .push("description_unavailable:page_limit".into());
        if !preview.is_empty() {
            result.description_preview = Some(preview);
            if serde_json::to_vec(&result)?.len() > TASK_ROW_BYTES {
                result.description_preview = None;
            }
        }
    }
    Ok(result)
}
/// The project's tasks whose runtime record is the owner's close as is (Finish on the
/// runtime's stop question, or a Close task whose saved disposition was not written),
/// with when the runtime last confirmed it in milliseconds. It is the same rule the task
/// projection applies (`owner_resolved_without_certification` on a bound, consistent
/// CANCELLED record), so the owner's records and the board can never disagree.
pub fn owner_closed(
    db: &Connection,
    project: &str,
    root: &str,
) -> CoreResult<Vec<(String, Option<i64>, bool)>> {
    owner_closed_scoped(db, project, root, None)
}

pub fn owner_closed_scoped(
    db: &Connection,
    project: &str,
    root: &str,
    scope: Option<&str>,
) -> CoreResult<Vec<(String, Option<i64>, bool)>> {
    let filter = if scope.is_some() {
        "AND t.task_id IN (SELECT value FROM json_each(?2))"
    } else {
        "AND ?2 IS NULL"
    };
    let mut query = db.prepare(&format!(
        "SELECT t.task_id FROM workspace_tasks t
         JOIN workspace_executions e ON e.execution_id=t.execution_id AND e.task_id=t.task_id
         JOIN runtime_tasks r ON r.task_id=e.runtime_task_id
         WHERE t.project_id=? AND r.state='CANCELLED' {filter} ORDER BY t.sequence LIMIT 10001",
    ))?;
    let ids = query
        .query_map((project, scope), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if ids.len() > 10000 {
        return Err(CoreError::Refused("machine_reply_too_large"));
    }
    let mut out = Vec::new();
    for id in ids {
        let Some(t) = task(db, project, root, &id)? else {
            continue;
        };
        if t.phase == "stopped"
            && t.runtime_state.as_deref() == Some("CANCELLED")
            && t.warnings
                .iter()
                .any(|w| w == "owner_resolved_without_certification")
            && !t.warnings.iter().any(|w| w == "contradictory_evidence")
        {
            let at = t
                .last_confirmed_at
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp_millis());
            out.push((
                id,
                at,
                t.warnings
                    .iter()
                    .any(|warning| warning == "owner_completed_externally"),
            ));
        }
    }
    Ok(out)
}
/// Resource waits are observational. Reject old owners, replaced claims and
/// stopped tasks even if a process died before recording the end of its wait.
type ResourceWait = (Option<String>, Option<String>, String, Option<String>);

/// A resource wait is shown only once it has lasted this long and is still open: a launch that waits for a fresh
/// sample for a fraction of a second never flashes a "waiting" state, and an ended wait is never shown.
const RESOURCE_WAIT_MIN_SECS: f64 = 2.0;

fn resource_waits(db: &Connection, task: &str) -> CoreResult<Vec<ResourceWait>> {
    let mut statement = db.prepare(
        "SELECT n.node_id, n.assignment_ref, json_extract(e.payload_json,'$.reason') AS reason,
           CASE WHEN json_extract(e.payload_json,'$.reason') IN
               ('memory_reserve','memory_psi','memory_hard_limit','memory_recovering','command_launch_cycle')
             AND json_type(e.payload_json,'$.detail')='text'
             AND length(json_extract(e.payload_json,'$.detail'))<=256
             THEN json_extract(e.payload_json,'$.detail') END AS detail
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         JOIN task_owners o ON o.task_id=t.task_id AND o.epoch=json_extract(e.payload_json,'$.owner_epoch')
         LEFT JOIN runtime_nodes n ON n.task_id=e.task_id AND n.revision=t.revision
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref') AND n.status='running'
         WHERE e.task_id=?1 AND e.type='NATIVE_RESOURCE_WAITING'
           AND t.revision=json_extract(e.payload_json,'$.revision')
           AND t.state IN ('PLANNING','EXECUTING','REVIEWING','VERIFYING','RECONCILING')
           AND (json_extract(e.payload_json,'$.assignment_ref') IS NULL OR n.assignment_ref IS NOT NULL)
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=e.task_id)
           AND (julianday('now')-julianday(e.created_at))*86400.0>=?2
           AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
               AND x.type='NATIVE_RESOURCE_WAIT_ENDED'
               AND json_extract(x.payload_json,'$.wait_id')=json_extract(e.payload_json,'$.wait_id'))
           AND reason IN ('memory_critical','memory_headroom','heavy_command_slot','engine_start_slot','cpu_busy',
               'memory_reserve','memory_psi','memory_hard_limit','memory_recovering','command_launch_cycle',
               'service_upgrade_hold')
         ORDER BY reason LIKE 'memory_%' DESC, e.id DESC LIMIT 32",
    )?;
    let rows = statement.query_map((task, RESOURCE_WAIT_MIN_SECS), |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn resource_notice(
    db: &Connection,
    task: &str,
    code: &str,
) -> CoreResult<(&'static str, &'static str)> {
    let ru = crate::lifecycle::domain::task_language_tx(db, task)? == "ru";
    Ok(resource_notice_for_language(code, ru))
}

fn resource_notice_for_language(code:&str, ru:bool) -> (&'static str, &'static str) {
    match (code, ru) {
        ("cpu_busy", false) => ("waiting_for_cpu", "Waiting for CPU usage to fall below 80%"),
        ("cpu_busy", true) => (
            "waiting_for_cpu",
            "Ожидаем снижения общей нагрузки на процессор ниже 80%",
        ),
        ("heavy_command_slot", false) => (
            "waiting_for_heavy_command_slot",
            "Waiting for another heavy command to finish",
        ),
        ("heavy_command_slot", true) => (
            "waiting_for_heavy_command_slot",
            "Ожидаем завершения другой ресурсоёмкой команды",
        ),
        ("command_launch_cycle", false) => (
            "waiting_for_command_launch",
            "Waiting for a fresh memory sample",
        ),
        ("command_launch_cycle", true) => (
            "waiting_for_command_launch",
            "Ожидаем свежих показателей памяти",
        ),
        ("engine_start_slot", false) => (
            "waiting_for_engine_start_slot",
            "Waiting for another engine to start",
        ),
        ("engine_start_slot", true) => (
            "waiting_for_engine_start_slot",
            "Ожидаем запуска другого движка",
        ),
        ("service_upgrade_hold", false) => (
            "waiting_for_service_upgrade",
            "Waiting for the Cortex update to finish",
        ),
        ("service_upgrade_hold", true) => (
            "waiting_for_service_upgrade",
            "Ожидаем завершения обновления Cortex",
        ),
        (_, false) => ("waiting_for_memory", "Waiting for memory"),
        (_, true) => ("waiting_for_memory", "Ожидаем освобождения памяти"),
    }
}

/// Observational only: an active native claim is waiting for its exact route.
pub fn provider_route_wait(db: &Connection, task: &str) -> CoreResult<Option<&'static str>> {
    let wait = row(db,
        "SELECT json_extract(e.payload_json,'$.reason') AS reason
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=? AND e.type='NATIVE_PROVIDER_ROUTE_WAITING'
         AND EXISTS(SELECT 1 FROM task_owners o WHERE o.task_id=t.task_id
           AND o.epoch=json_extract(e.payload_json,'$.owner_epoch'))
         AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=e.task_id)
         AND ((json_extract(e.payload_json,'$.assignment_ref') IS NULL AND t.state IN ('PLANNING','RECONCILING'))
         OR EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=t.task_id AND n.revision=t.revision
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref') AND n.status='running'
           AND n.result_json IS NULL AND ((t.state='EXECUTING' AND n.stage='execution')
           OR (t.state='REVIEWING' AND n.stage='review'))))
         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
           AND x.type='NATIVE_PROVIDER_ROUTE_WAIT_ENDED'
           AND json_extract(x.payload_json,'$.wait_id')=json_extract(e.payload_json,'$.wait_id'))
         ORDER BY e.id DESC LIMIT 1", [task])?;
    let Some(reason) = wait.as_ref().and_then(|value| field(value, "reason")) else {
        return Ok(None);
    };
    let ru = crate::lifecycle::domain::task_language_tx(db, task)? == "ru";
    Ok(match (reason, ru) {
        ("provider_rate_limited", false) => Some("Waiting for the provider's rate limit to reset"),
        ("provider_rate_limited", true) => {
            Some("Ожидаем сброса ограничения частоты запросов у провайдера")
        }
        ("provider_quota_limited", false) => {
            Some("Waiting for the provider's usage quota to reset")
        }
        ("provider_quota_limited", true) => Some("Ожидаем сброса квоты использования у провайдера"),
        _ => None,
    })
}

fn engine_capacity_notice(db: &Connection, task: &str) -> CoreResult<&'static str> {
    Ok(
        if crate::lifecycle::domain::task_language_tx(db, task)? == "ru" {
            "Ожидаем свободного места для подключения к движку"
        } else {
            "Waiting for an engine connection slot"
        },
    )
}

/// Observational only: the current claim of the active stage has an engine
/// capacity wait that has not ended (admission ends it in the reserving
/// transaction). This never changes task state or worker authority.
pub fn worker_capacity_wait(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         JOIN runtime_events e ON e.task_id=n.task_id AND e.type='NATIVE_WORKER_CAPACITY_WAITING'
            AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE n.task_id=?1 AND n.revision=t.revision AND n.status='running' AND n.result_json IS NULL
         AND ((t.state='EXECUTING' AND n.stage='execution') OR (t.state='REVIEWING' AND n.stage='review'))
         AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=n.task_id)
         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=n.task_id AND x.id>e.id
            AND x.type='NATIVE_WORKER_CAPACITY_WAIT_ENDED' AND json_extract(x.payload_json,'$.assignment_ref')=n.assignment_ref))",
        [task],
        |r| r.get(0),
    )?)
}

/// Whom an unconfirmed execution waits on: a running node whose worker session is not
/// bound yet waits for the runtime to start that worker; with no running node the
/// coordinator's next turn is owed.
fn unconfirmed_activity_waiter(
    db: &Connection,
    task: &str,
    state: &str,
    revision: i64,
) -> CoreResult<&'static str> {
    let node: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=?1 AND n.revision=?2
           AND n.status='running' AND n.result_json IS NULL
           AND ((?3='EXECUTING' AND n.stage IN ('execution','outcome_review'))
                OR (?3='REVIEWING' AND n.stage='review'))
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=n.task_id))",
        (task, revision, state),
        |r| r.get(0),
    )?;
    Ok(if node {
        "activity_waiting_for_worker_session"
    } else {
        "activity_waiting_for_coordinator_turn"
    })
}

/// An executing phase can survive an interrupted driver without a live
/// executor. Confirm a bound assignment or a current privileged turn. Host
/// verification has its own lifecycle and does not require either channel.
fn execution_activity_confirmed(
    db: &Connection,
    task: &str,
    state: &str,
    revision: i64,
    epoch: i64,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p
         JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.task_id=p.task_id
           AND c.attempt_id=p.attempt_id AND c.owner_epoch=p.owner_epoch
         WHERE p.task_id=?1 AND p.owner_epoch=?2 AND p.step='ready' AND p.status='ready'
           AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?3)
           AND (c.role='outcome-provider' OR (p.engine_session_ref<>'' AND (
               c.role='coordinator' OR (c.role='worker' AND EXISTS(
                   SELECT 1 FROM runtime_nodes n WHERE n.task_id=p.task_id AND n.revision=?4
                     AND n.assignment_ref=p.idempotency_key AND n.assignment_ref=c.assignment_id
                     AND n.role=p.role_id AND n.status='running' AND n.result_json IS NULL
                     AND ((?5='EXECUTING' AND n.stage IN ('execution','outcome_review'))
                          OR (?5='REVIEWING' AND n.stage='review')))))))
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=p.task_id))",
        (task, epoch, crate::now(), revision, state),
        |r| r.get(0),
    )?)
}

/// A claim alone can still be queued for launch, and a bound worker can
/// itself have an open runtime wait. Read both facts in the card snapshot.
fn checkout_wait_workers(
    db: &Connection,
    task: &str,
    state: &str,
    revision: i64,
    epoch: i64,
    blocked: &[&str],
    require_delivery: bool,
) -> CoreResult<BTreeSet<String>> {
    let mut stmt = db.prepare(
        "SELECT n.assignment_ref FROM runtime_nodes n
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.task_id=n.task_id
           AND c.assignment_id=n.assignment_ref AND c.attempt_id=p.attempt_id
         WHERE n.task_id=?1 AND n.revision=?2 AND n.status='running' AND n.result_json IS NULL
           AND ((?3='EXECUTING' AND n.stage IN ('execution','outcome_review'))
                OR (?3='REVIEWING' AND n.stage='review'))
           AND p.step='ready' AND p.status='ready' AND p.role_id=n.role
           AND p.engine_session_ref<>'' AND p.owner_epoch=?4
           AND c.owner_epoch=?4 AND c.role='worker' AND c.revoked_at IS NULL
           AND (c.expires_at IS NULL OR c.expires_at>?5)
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=n.task_id)
           AND n.assignment_ref NOT IN (SELECT value FROM json_each(?6))
           AND (NOT ?7 OR EXISTS (SELECT 1 FROM runtime_events delivery
               WHERE delivery.task_id=n.task_id AND delivery.type='NATIVE_ATTEMPT_DELIVERY'
                 AND json_extract(delivery.payload_json,'$.attempt')=p.attempt_id
                 AND NOT EXISTS (SELECT 1 FROM runtime_events settled
                    WHERE settled.task_id=n.task_id AND settled.type='NATIVE_TURN_SETTLED'
                      AND json_extract(settled.payload_json,'$.channel_id')=p.channel_id
                      AND settled.id>delivery.id)))
           AND NOT EXISTS(
               SELECT 1 FROM runtime_events w WHERE w.task_id=n.task_id AND w.type='WORKER_WAIT_CHANGED'
                 AND json_extract(w.payload_json,'$.assignment_ref')=n.assignment_ref
                 AND json_extract(w.payload_json,'$.channel_id')=c.channel_id
                 AND json_extract(w.payload_json,'$.status') IN ('open','ready','resuming','checkpoint','parked')
                 AND NOT (json_extract(w.payload_json,'$.status')='resuming' AND EXISTS (
                     SELECT 1 FROM runtime_events resumed WHERE resumed.task_id=n.task_id
                       AND resumed.type='NATIVE_ATTEMPT_DELIVERY' AND resumed.id>w.id
                       AND json_extract(resumed.payload_json,'$.attempt')=p.attempt_id))
                 AND NOT EXISTS(SELECT 1 FROM runtime_events later
                     WHERE later.task_id=w.task_id AND later.type=w.type AND later.id>w.id
                       AND json_extract(later.payload_json,'$.wait_id')=json_extract(w.payload_json,'$.wait_id')))")?;
    let rows = stmt.query_map(
        (
            task,
            revision,
            state,
            epoch,
            crate::now(),
            serde_json::to_string(blocked)?,
            require_delivery,
        ),
        |r| r.get(0),
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Workers with an unsettled delivery on the current owner channel during a dependency wait.
pub fn dependency_wait_workers(
    db: &Connection,
    task: &str,
    state: &str,
    revision: i64,
) -> CoreResult<BTreeSet<String>> {
    let epoch = db
        .query_row(
            "SELECT epoch FROM task_owners WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    let Some(epoch) = epoch else {
        return Ok(BTreeSet::new());
    };
    let waits = resource_waits(db, task)?;
    let blocked = waits
        .iter()
        .filter_map(|(_, assignment, _, _)| assignment.as_deref())
        .collect::<Vec<_>>();
    checkout_wait_workers(db, task, state, revision, epoch, &blocked, true)
}

/// The recorded wait of a ready step for another unfinished task's files, as one
/// sentence naming that task and the files, while no later plan, owner message or
/// claimed step has ended it.
fn files_wait(
    db: &Connection,
    project: &str,
    runtime: &str,
    root: &str,
) -> CoreResult<Option<(String, Option<FilesWait>, &'static str)>> {
    // A historical wait can survive a policy change or the end of its writer.
    // In review, only a live checkout conflict can still justify showing it.
    let (state, worker_named_review): (String, bool) = db.query_row(
        "SELECT t.state, t.state='EXECUTING' AND EXISTS(SELECT 1 FROM runtime_nodes n
           WHERE n.task_id=t.task_id AND n.revision=t.revision AND n.node_id='review'
             AND n.stage='execution' AND n.status='pending')
         FROM runtime_tasks t WHERE t.task_id=?",
        [runtime],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let checkout_stage = |node: Option<&str>| node == Some("review") && !worker_named_review;
    let review_holder = if matches!(state.as_str(), "REVIEWING" | "VERIFYING") {
        let Some(wait) = crate::scheduler::policy::review_writer_tx(db, runtime)? else {
            return Ok(None);
        };
        wait["holder_task"].as_str().map(str::to_owned)
    } else {
        None
    };
    // Each driver poll records a single blocker. Select its latest notice
    // before inspecting the holder, so a superseded wait cannot reappear.
    let open_wait: Option<(i64, bool)> = db.query_row(
        "SELECT id,coalesce(json_extract(payload_json,'$.reason')='owner_file_lease_held',0) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_WRITE_CONFLICT_WAITING'
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
             ('PLAN_ACCEPTED','USER_STEERING','USER_ANSWER_RECEIVED','ASSIGNMENT_CREATED','NATIVE_WRITE_CONFLICT_WAIT_ENDED')),0)
         ORDER BY id DESC LIMIT 1",
        [runtime],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((open_wait, recorded_owner_wait)) = open_wait else {
        return Ok(None);
    };
    if recorded_owner_wait {
        // The event establishes that the step waited; it is not evidence that
        // the lease is still active. Recheck its current scope and deadline.
        if let Some(wait) = crate::scheduler::policy::write_conflict(db, runtime)?
            .filter(|w| w["reason"] == "owner_file_lease_held")
        {
            let ru = crate::lifecycle::domain::task_language_tx(db, runtime)? == "ru";
            let message = match (wait["paths"][0].as_str(), ru) {
                (Some(path), true) => {
                    format!("Ожидаем, пока вы закончите редактировать {path} в Code")
                }
                (Some(path), false) => format!("Waiting for you to finish editing {path} in Code"),
                (None, true) => "Ожидаем, пока вы освободите файл в Code".into(),
                (None, false) => "Waiting for you to release the file in Code".into(),
            };
            return Ok(Some(checkout_wait_notice(
                message,
                None,
                checkout_stage(wait["node"].as_str()),
                &state,
                ru,
            )));
        }
    }
    let Some(w) = row(
        db,
        "SELECT json_extract(e.payload_json,'$.paths') AS paths,
            json_extract(e.payload_json,'$.node') AS waiting_node,
            json_extract(e.payload_json,'$.sprint_settlement') AS sprint_settlement,
            json_extract(e.payload_json,'$.holder_node') AS holder_node,
            json_extract(e.payload_json,'$.holder_assignment') AS holder_assignment,
            h.task_id AS runtime_holder,
            (SELECT d.task_id FROM workspace_tasks d JOIN workspace_executions x USING(task_id)
             WHERE x.runtime_task_id=h.task_id AND d.project_id=?2 AND d.execution_id=x.execution_id) AS workspace_holder,
            coalesce((SELECT d.description FROM workspace_tasks d JOIN workspace_executions x USING(task_id) WHERE x.runtime_task_id=h.task_id),h.goal) AS title
         FROM runtime_events e JOIN runtime_tasks h ON h.task_id=json_extract(e.payload_json,'$.holder_task')
         WHERE e.id=?1 AND (h.state NOT IN ('COMPLETED','CANCELLED','FAILED') OR json_extract(e.payload_json,'$.sprint_settlement')=1)
         AND (?3 IS NULL OR (h.task_id=?3 AND json_extract(e.payload_json,'$.node')='review'))",
        (open_wait, project, review_holder),
    )?
    else {
        return Ok(None);
    };
    let holder_node = field(&w, "holder_node");
    let mut sprint_queue = false;
    let mut paths_json = field(&w, "paths").unwrap_or("[]").to_owned();
    if holder_node.is_some()
        || !w["sprint_settlement"].is_null()
        || field(&w, "waiting_node") == Some("review")
    {
        // Review-entry conflicts may name only the task. Recheck that entry
        // barrier and its paths even if the holder has other work left.
        let Some(current) = crate::scheduler::policy::write_conflict(db, runtime)? else {
            return Ok(None);
        };
        if current["holder_task"].as_str() != field(&w, "runtime_holder")
            || current["node"].as_str() != field(&w, "waiting_node")
            || holder_node.is_some() && current["holder_node"].as_str() != holder_node
            || field(&w, "holder_assignment")
                .is_some_and(|id| current["holder_assignment"].as_str() != Some(id))
        {
            return Ok(None);
        }
        sprint_queue = current["sprint_settlement"] == true;
        paths_json = current["paths"].to_string();
    }
    let ru = crate::lifecycle::domain::task_language_tx(db, runtime)? == "ru";
    render_file_wait(&w, sprint_queue, &paths_json, root, &state, ru, checkout_stage(field(&w, "waiting_node")))
}

fn render_file_wait(
    w: &Value,
    sprint_queue: bool,
    paths_json: &str,
    root: &str,
    state: &str,
    ru: bool,
    review: bool,
) -> CoreResult<Option<(String, Option<FilesWait>, &'static str)>> {
    let first = field(w, "title")
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let title: String = if first.chars().count() > 60 {
        format!("{}…", first.chars().take(60).collect::<String>())
    } else {
        first.to_owned()
    };
    if sprint_queue {
        let message = if ru {
            format!("Ожидаем задачу «{title}» в очереди спринта")
        } else {
            format!("Waiting for the task “{title}” in the sprint queue")
        };
        let context = field(w, "workspace_holder").map(|holder| FilesWait {
            holder_task_id: holder.into(),
            release_target: "the shared sprint checkout".into(),
            paths: Vec::new(),
        });
        return Ok(Some((message, context, "waiting_for_sprint_turn")));
    }
    let paths: Vec<String> = serde_json::from_str::<Value>(paths_json)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .map(|p| {
            p.strip_prefix(root)
                .map(|s| s.trim_start_matches('/'))
                .unwrap_or(p)
                .to_owned()
        })
        .collect();
    let whole_checkout = paths.iter().any(String::is_empty);
    let shown = paths.len().min(3);
    let files = paths[..shown].join(", ");
    let more = paths.len() - shown;
    // Workspace inserts this fragment into its own English sentence.
    let release_target = if whole_checkout {
        "the shared project folder".into()
    } else if files.is_empty() {
        "the files this step needs".into()
    } else if more > 0 {
        format!("{files} and {more} more")
    } else {
        files.clone()
    };
    let node = field(w, "holder_node").filter(|s| !s.is_empty());
    let message = if ru {
        let target = if whole_checkout {
            "общую папку проекта".into()
        } else if files.is_empty() {
            "файлы, нужные на этом шаге".into()
        } else if more > 0 {
            format!("{files} и ещё {more}")
        } else {
            files
        };
        let detail = node.map_or_else(String::new, |node| format!(" (шаг {node})"));
        format!("Ожидаем, пока задача «{title}» освободит {target}{detail}")
    } else {
        let detail = node.map_or_else(String::new, |node| format!(" (step {node})"));
        format!("Waiting for the task “{title}” to release {release_target}{detail}")
    };
    let context = field(w, "workspace_holder").map(|holder| FilesWait {
        holder_task_id: holder.into(),
        release_target: node.map_or(release_target.clone(), |node| {
            format!("{release_target} (step {node})")
        }),
        paths,
    });
    Ok(Some(checkout_wait_notice(
        message,
        context,
        review,
        state,
        ru,
    )))
}

/// The notice of a completed copy whose transfer waits for another task (or the
/// owner's Code edit) to finish writing some of its files. Only the files that wait are
/// counted; the copy's other files are already in the checkout.
fn integration_wait(
    db: &Connection,
    project: &str,
    runtime: &str,
) -> CoreResult<Option<(String, Option<FilesWait>)>> {
    let Some(wait) =
        crate::workspace::worktrees::assignments::busy_transfer::named_wait(db, runtime)?
    else {
        return Ok(None);
    };
    let entries = wait["waiting_on"].as_array().cloned().unwrap_or_default();
    let paths_of = |entry: &Value| -> Vec<String> {
        entry["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let files = |count: usize| {
        if count == 1 {
            "1 file".to_owned()
        } else {
            format!("{count} files")
        }
    };
    let task_entry = entries.iter().find(|entry| {
        entry["holder_task"]
            .as_str()
            .is_some_and(|holder| holder != "owner" && holder != runtime)
    });
    let Some(entry) = task_entry else {
        let count = entries
            .iter()
            .filter(|entry| entry["holder_task"] == "owner")
            .map(|entry| paths_of(entry).len())
            .sum::<usize>();
        if count == 0 {
            return Ok(None);
        }
        return Ok(Some((
            format!("Waiting for you to finish editing {} in Code", files(count)),
            None,
        )));
    };
    let holder = entry["holder_task"].as_str().unwrap_or_default();
    let paths = paths_of(entry);
    let Some(w) = row(
        db,
        "SELECT (SELECT d.task_id FROM workspace_tasks d JOIN workspace_executions x USING(task_id)
                 WHERE x.runtime_task_id=?1 AND d.project_id=?2 AND d.execution_id=x.execution_id) AS workspace_holder,
                coalesce((SELECT d.description FROM workspace_tasks d JOIN workspace_executions x USING(task_id)
                 WHERE x.runtime_task_id=?1),(SELECT goal FROM runtime_tasks WHERE task_id=?1)) AS title",
        (holder, project),
    )?
    else {
        return Ok(None);
    };
    let first = field(&w, "title")
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let title: String = if first.chars().count() > 60 {
        format!("{}…", first.chars().take(60).collect::<String>())
    } else {
        first.to_owned()
    };
    let release_target = files(paths.len());
    let message = format!("Waiting for «{title}» to finish writing {release_target}");
    let context = field(&w, "workspace_holder").map(|holder| FilesWait {
        holder_task_id: holder.into(),
        release_target,
        paths,
    });
    Ok(Some((message, context)))
}

fn checkout_wait_notice(
    message: String,
    context: Option<FilesWait>,
    review: bool,
    state: &str,
    ru: bool,
) -> (String, Option<FilesWait>, &'static str) {
    if !review {
        return (message, context, "waiting_for_files");
    }
    let (stage, warning) = match (state == "VERIFYING", ru) {
        (true, true) => (
            "Проверка результата ожидает доступа к рабочей копии.",
            "verification_checkout_wait",
        ),
        (true, false) => (
            "Verification is waiting for checkout access.",
            "verification_checkout_wait",
        ),
        (false, true) => (
            "Независимое ревью ожидает доступа к рабочей копии.",
            "review_checkout_wait",
        ),
        (false, false) => (
            "Independent review is waiting for checkout access.",
            "review_checkout_wait",
        ),
    };
    (format!("{stage} {message}"), context, warning)
}
/// Native hosts never write task_orchestration. A recovery with a recorded
/// blocker states its reason; one whose owned processes all settled is an
/// ended turn waiting for the owner. Anything else stays unconfirmed.
fn native_recovery_reason(db: &Connection, runtime: &str, r: &Value) -> CoreResult<Option<String>> {
    let native = row(
        db,
        "SELECT 1 AS native FROM runtime_events WHERE task_id=? AND type IN ('TASK_CREATED','NATIVE_TASK_ADOPTED')
         AND json_extract(payload_json,'$.execution_host')='rust' LIMIT 1",
        [runtime],
    )?
    .is_some();
    if !native {
        return Ok(None);
    }
    if let Some(blocker) = field(r, "blocker").filter(|b| !b.is_empty()) {
        return Ok(Some(blocker.chars().take(1000).collect()));
    }
    let live = row(
        db,
        "SELECT 1 AS live WHERE EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND status!='terminated')
         OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=?1 AND state!='released')",
        [runtime],
    )?
    .is_some();
    Ok((!live).then(|| "turn_interrupted".to_owned()))
}
/// Why a native recovery without a recorded reason is still not an ended turn: some
/// owned process of the task is not confirmed gone. The task stays unconfirmed; this
/// only names which of two observable cases holds, so the owner is never left without
/// a way out:
///
/// - `process_exit_pending`: a session is still being stopped (its provisioning or
///   reservation is still live). Its shutdown observation settles it, and the settled
///   reservation republishes the task, so the runtime decides by itself.
/// - `process_exit_unconfirmed`: every remaining row is this host's own recorded
///   unconfirmed exit (`ambiguous`). The running service re-checks it on its
///   scheduler passes with startup recovery's process evidence, and a settlement
///   republishes the task. While that evidence stays inconclusive only the owner can
///   end the task (Close as is, which replays nothing).
fn native_exit_hold(db: &Connection, runtime: &str) -> CoreResult<Option<&'static str>> {
    let native = row(
        db,
        "SELECT 1 AS native FROM runtime_events WHERE task_id=? AND type IN ('TASK_CREATED','NATIVE_TASK_ADOPTED')
         AND json_extract(payload_json,'$.execution_host')='rust' LIMIT 1",
        [runtime],
    )?
    .is_some();
    if !native {
        return Ok(None);
    }
    let Some(held) = row(
        db,
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND status NOT IN ('terminated','ambiguous'))
            OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=?1 AND state NOT IN ('released','ambiguous')) AS live,
         EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND status!='terminated')
            OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=?1 AND state!='released') AS held",
        [runtime],
    )?
    else {
        return Ok(None);
    };
    Ok(
        match (number(&held, "held") != 0, number(&held, "live") != 0) {
            (false, _) => None,
            (true, true) => Some("process_exit_pending"),
            (true, false) => Some("process_exit_unconfirmed"),
        },
    )
}
/// The roles (comma-separated, `worker-` dropped) of the workers a replan cancelled whose
/// sessions are still being stopped: the newest `LIVE_ASSIGNMENTS_CANCELLED` for replanning
/// that no `LIVE_CANCELLATIONS_SETTLED` covers yet, with a provisioning or reservation of one
/// of its assignments still live. Presentation only: the hold itself stays
/// `process_exit_pending`, and the runtime settles it by itself.
fn cancelled_worker_stopping(db: &Connection, runtime: &str) -> CoreResult<Option<String>> {
    let Some(cancel) = row(
        db,
        "SELECT payload_json FROM runtime_events c WHERE c.task_id=?1 AND c.type='LIVE_ASSIGNMENTS_CANCELLED'
            AND json_valid(c.payload_json) AND json_extract(c.payload_json,'$.reason')='replanning'
            AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=?1 AND s.type='LIVE_CANCELLATIONS_SETTLED'
                AND s.id>c.id AND coalesce(json_extract(s.payload_json,'$.through'),s.id)>=c.id)
         ORDER BY c.id DESC LIMIT 1",
        [runtime],
    )?
    else {
        return Ok(None);
    };
    let roles = row(
        db,
        "SELECT group_concat(role, ',') AS roles FROM (SELECT DISTINCT
            CASE WHEN p.role_id LIKE 'worker-%' THEN substr(p.role_id, 8) ELSE p.role_id END AS role
         FROM json_each(?2, '$.assignment_refs') j
         JOIN delegation_provisioning p ON p.task_id=?1 AND p.idempotency_key=j.value
         WHERE p.status NOT IN ('terminated','ambiguous')
            OR EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.task_id=?1 AND r.assignment_ref=j.value
                AND r.state NOT IN ('released','ambiguous'))
         ORDER BY role)",
        rusqlite::params![runtime, field(&cancel, "payload_json").unwrap_or("{}")],
    )?;
    Ok(roles
        .as_ref()
        .and_then(|r| field(r, "roles"))
        .filter(|r| !r.is_empty())
        .map(|r| r.chars().take(200).collect()))
}
/// Owner-facing facts beside the automatic continuation projection, from recorded events
/// only; nothing here decides or holds anything:
/// - `spentOn`: the stop reasons of the continuations counted against the current budget
///   (since the owner last renewed it, or the task was reopened), most frequent first.
/// - `reviewDeadEnd`: a repeated tool-unavailable review dead end that still stops the task.
///   Resumption retires the displayed decision without resetting the escalation history.
fn automatic_facts(
    db: &Connection,
    runtime: &str,
    review_stop: bool,
    value: &mut Value,
) -> CoreResult<()> {
    let since: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
         AND type IN ('AUTOMATIC_CAP_RENEWED','TASK_REOPENED')",
        [runtime],
        |r| r.get(0),
    )?;
    let spent = db
        .prepare(
            "SELECT json_extract(payload_json,'$.reason'),count(*) FROM runtime_events
             WHERE task_id=? AND type='AUTOMATIC_CONTINUATION' AND id>? AND json_valid(payload_json)
             AND json_type(payload_json,'$.reason')='text' GROUP BY 1 ORDER BY 2 DESC,min(id) LIMIT 8",
        )?
        .query_map((runtime, since), |r| {
            Ok(json!({"reason":r.get::<_, String>(0)?,"count":r.get::<_, i64>(1)?}))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if !spent.is_empty() {
        value["spentOn"] = json!(spent);
    }
    if !review_stop {
        return Ok(());
    }

    // Only the latest unresolved decision is actionable. A later stop with the
    // same reason must not revive it unless another review dead end was routed.
    let current_dead_end: bool = db.query_row(
        "WITH latest_dead_end AS (
            SELECT id FROM runtime_events WHERE task_id=?1
              AND type='REVIEW_DEAD_END_ROUTED' AND json_valid(payload_json)
            ORDER BY id DESC LIMIT 1
         )
         SELECT EXISTS(SELECT 1 FROM latest_dead_end d WHERE NOT EXISTS(
            SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>d.id AND (
                e.type IN (
                    'AUTOMATIC_CAP_RENEWED','USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED',
                    'AUTOMATIC_RESUMED','OWNER_TASK_RESUMED','PLAN_ACCEPTED','ASSIGNMENT_CREATED',
                    'REVIEW_STARTED','VERIFICATION_STARTED','NATIVE_TASK_CONTINUED',
                    'NATIVE_COORDINATOR_CONTINUED','NATIVE_RECOVERY_RESUMED'
                ) OR (e.type='TASK_STATE_CHANGED' AND json_valid(e.payload_json)
                    AND json_extract(e.payload_json,'$.state') IN (
                        'PLANNING','PLAN_READY','EXECUTING','REVIEWING','VERIFYING',
                        'RECONCILING','ANSWER_READY'
                    ))
            )
         ))",
        [runtime],
        |r| r.get(0),
    )?;
    if current_dead_end {
        if let Some((item, count)) =
            crate::lifecycle::automatic::repeated_review_dead_end(db, runtime)?
        {
            value["reviewDeadEnd"] = json!({"item":item,"count":count});
        }
    }
    Ok(())
}
/// The route a task actually runs on after its stored choice stopped being allowed
/// (`NATIVE_ROUTE_FALLBACK`), unless the owner chose again since.
fn fallback_route(
    db: &Connection,
    runtime: &str,
) -> CoreResult<Option<workspace_protocol::read::RouteLabel>> {
    let Some(r) = row(db, "SELECT payload_json,id FROM runtime_events WHERE task_id=?1 AND type='NATIVE_ROUTE_FALLBACK' \
        AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_TASK_SETTINGS' \
        AND json_extract(payload_json,'$.settings.model') IS NOT NULL AND json_extract(payload_json,'$.settings.model')!=''),0) \
        ORDER BY id DESC LIMIT 1", [runtime])? else { return Ok(None) };
    let payload: Value =
        serde_json::from_str(field(&r, "payload_json").unwrap_or("{}")).unwrap_or(json!({}));
    let Some(model) = payload["to"]["model"].as_str().filter(|m| !m.is_empty()) else {
        return Ok(None);
    };
    let effort = match payload["to"]["parameters"]["thought_level"]
        .as_str()
        .unwrap_or("")
    {
        "engine_default" | "" => String::new(),
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra high".into(),
        "minimal" => "Minimal".into(),
        "max" => "Max".into(),
        "none" => "None".into(),
        s => s.replace('_', " "),
    };
    Ok(Some(workspace_protocol::read::RouteLabel {
        model: model.to_owned(),
        effort,
    }))
}
/// The Auto mode of a task and the route the policy resolved for it: the
/// settings' `coordinator` object and the `resolution` of the latest coordinator
/// pin. Display only (never authority), bounded, and absent for a manual task.
fn coordinator_resolution_of(db: &Connection, runtime: &str) -> CoreResult<Option<Value>> {
    let settings = row(
        db,
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_TASK_SETTINGS' ORDER BY id DESC LIMIT 1",
        [runtime],
    )?;
    let settings: Value = settings
        .as_ref()
        .and_then(|s| field(s, "payload_json"))
        .and_then(|p| serde_json::from_str(p).ok())
        .unwrap_or(Value::Null);
    let mode = &settings["settings"]["coordinator"];
    if mode["mode"] != "auto" {
        return Ok(None);
    }
    let pin = row(
        db,
        "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_COORDINATOR_ROUTE' ORDER BY id DESC LIMIT 1",
        [runtime],
    )?;
    let pin_id = pin.as_ref().map_or(0, |p| number(p, "id"));
    let pin: Value = pin
        .as_ref()
        .and_then(|s| field(s, "payload_json"))
        .and_then(|p| serde_json::from_str(p).ok())
        .unwrap_or(Value::Null);
    let mut out = json!({
        "mode": "auto",
        "strategy": mode["strategy"],
        "adaptiveEscalation": mode["adaptiveEscalation"],
    });
    // The route the task runs on now: the latest runtime escalation when it is
    // newer than the pin, with the escalation history (oldest first, bounded).
    let history = auto_escalations(db, runtime)?;
    let mut resolution = pin["resolution"].clone();
    if let Some((id, latest)) = history.last() {
        if *id > pin_id && latest["pin"]["resolution"].is_object() {
            resolution = latest["pin"]["resolution"].clone();
        }
    }
    if resolution.is_object() && resolution.to_string().len() <= 4096 {
        out["resolution"] = resolution;
    }
    if !history.is_empty() {
        let label = |side: &Value| json!({"model":side["model"],"effort":side["effort"]});
        out["escalations"] = Value::Array(
            history
                .iter()
                .map(|(_, e)| {
                    json!({
                        "kind": e["kind"],
                        "trigger": e["trigger"],
                        "requestedBy": e["requested_by"],
                        "reason": e["reason"].as_str().map(|r| r.chars().take(240).collect::<String>()),
                        "from": label(&e["from"]),
                        "to": label(&e["to"]),
                    })
                })
                .collect(),
        );
    }
    Ok(Some(out))
}
/// The runtime escalations of an Auto task that still apply (no later settings
/// event left Auto mode), oldest first, at most the six newest.
fn auto_escalations(db: &Connection, runtime: &str) -> CoreResult<Vec<(i64, Value)>> {
    let mut statement = db.prepare(
        "SELECT e.id,e.payload_json FROM runtime_events e
         WHERE e.task_id=?1 AND e.type='NATIVE_COORDINATOR_ESCALATED'
           AND json_extract(e.payload_json,'$.auto')=1
           AND NOT EXISTS (SELECT 1 FROM runtime_events s
                WHERE s.task_id=?1 AND s.type='NATIVE_TASK_SETTINGS' AND s.id>e.id
                  AND coalesce(json_extract(s.payload_json,'$.settings.coordinator.mode'),'')<>'auto')
         ORDER BY e.id DESC LIMIT 6",
    )?;
    let rows = statement.query_map([runtime], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for item in rows {
        let (id, raw) = item?;
        out.push((id, serde_json::from_str(&raw).unwrap_or(Value::Null)));
    }
    out.reverse();
    Ok(out)
}
fn observed_route(
    db: &Connection,
    runtime: &str,
) -> CoreResult<Option<workspace_protocol::read::RouteLabel>> {
    let Some(c)=row(db,"SELECT c.id,c.revision,c.confirmation_evidence_ref,c.route_engine,c.route_connection_id,c.parameters,x.route_model FROM configuration_revisions c JOIN configuration_route_extras x ON x.revision_id=c.id AND x.task_id=c.task_id WHERE c.task_id=? AND c.state='active' AND c.confirmation_evidence_ref IS NOT NULL ORDER BY c.revision DESC LIMIT 1", [runtime])? else {return Ok(None);};
    if field(&c, "confirmation_evidence_ref").is_none_or(str::is_empty) {
        return Ok(None);
    }
    if row(db,"SELECT 1 FROM configuration_revisions WHERE task_id=? AND revision>? AND state IN ('pending_next_use','indeterminate') LIMIT 1", rusqlite::params![runtime,number(&c,"revision")])?.is_some() {return Ok(None);}
    let current = row(
        db,
        "SELECT coordinator_attempt_ref FROM task_orchestration WHERE task_id=?",
        [runtime],
    )?;
    let audit = if let Some(attempt) = current
        .as_ref()
        .and_then(|v| field(v, "coordinator_attempt_ref"))
        .filter(|s| !s.is_empty())
    {
        let a=row(db,"SELECT model,engine,connection_id,config_revision_id,decision_detail_json FROM attempt_route_audit WHERE task_id=? AND attempt_id=? ORDER BY recorded_at DESC,rowid DESC LIMIT 1", [runtime,attempt])?;
        if !a.as_ref().is_some_and(|a| {
            field(a, "model") == field(&c, "route_model")
                && field(a, "engine") == field(&c, "route_engine")
                && field(a, "connection_id") == field(&c, "route_connection_id")
                && field(a, "config_revision_id") == field(&c, "id")
        }) {
            return Ok(None);
        }
        a
    } else {
        row(db,"SELECT decision_detail_json FROM attempt_route_audit WHERE task_id=? AND role='coordinator' AND config_revision_id=? AND model=? ORDER BY recorded_at DESC,rowid DESC LIMIT 1", [runtime,field(&c,"id").unwrap_or(""),field(&c,"route_model").unwrap_or("")])?
    };
    let Some(model) = field(&c, "route_model").filter(|s| !s.is_empty() && *s != "unknown") else {
        return Ok(None);
    };
    let detail: Value = serde_json::from_str(
        audit
            .as_ref()
            .and_then(|a| field(a, "decision_detail_json"))
            .unwrap_or("{}"),
    )
    .unwrap_or(json!({}));
    let parameters: Value =
        serde_json::from_str(field(&c, "parameters").unwrap_or("{}")).unwrap_or(json!({}));
    let effort = ["effort", "reasoning_effort", "thought_level"]
        .iter()
        .find_map(|k| field(&parameters, k).filter(|s| !s.is_empty()))
        .unwrap_or("");
    let effort = match effort {
        "engine_default" => "".into(),
        "low" => "Low".into(),
        "medium" => "Medium".into(),
        "high" => "High".into(),
        "xhigh" => "Extra high".into(),
        "minimal" => "Minimal".into(),
        "max" => "Max".into(),
        "none" => "None".into(),
        s => s.replace('_', " "),
    };
    Ok(Some(workspace_protocol::read::RouteLabel {
        model: field(&detail, "model_name")
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or(format!("{model} (alias)")),
        effort,
    }))
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDeltaScope {
    task_id: String,
    history: bool,
    history_reset: bool,
    card: bool,
    decisions: bool,
    result: bool,
}

struct Model {
    stream: EventStream,
    versions: BTreeMap<String, Version>,
    /// Last published activity-warning bit per task. History-only runtime
    /// invalidations normally need no board refresh, but a history event can
    /// also close/open the activity warning; retain that bit so the delta
    /// cannot leave a stale card behind.
    activity_warning: BTreeMap<String, bool>,
    project_version: Version,
    history_heads: Vec<workspace_protocol::read::HistoryHead>,
    task_changes: Vec<TaskDeltaScope>,
}
pub struct ProjectionReader {
    store: Store,
    project: String,
    actor: String,
    model: Mutex<Model>,
    // History shares the disk projection, but neither the publisher's SQLite
    // connection nor the mutex it holds while computing a batch.
    history_store: Mutex<Option<Store>>,
    published: Mutex<(String, Version)>,
}

/// Read the board and its service-owned presentation fields against the same
/// database snapshot, pinned to a published stream boundary. The owner-facing
/// service opens this read connection separately from its live delta reader.
pub fn board_snapshot<T>(
    store: &Store,
    project: &str,
    actor: &str,
    generation: String,
    watermark: Version,
    product: impl FnOnce(&Connection, &[PendingBoardDraft]) -> CoreResult<T>,
) -> CoreResult<(ReadReply, T)> {
    board_snapshot_at(
        store,
        project,
        actor,
        |_| Ok((generation, watermark)),
        product,
    )
}

fn board_snapshot_at<T>(
    store: &Store,
    project: &str,
    actor: &str,
    boundary: impl FnOnce(&Connection) -> CoreResult<(String, Version)>,
    product: impl FnOnce(&Connection, &[PendingBoardDraft]) -> CoreResult<T>,
) -> CoreResult<(ReadReply, T)> {
    let root = store.key().checkout_root().to_string_lossy();
    let _pin = crate::store::owner_commands::pin(store)?;
    let (generation, watermark, version, items, product) = store.read(|db| {
        let project_row = project_row(db, project, actor, &root)?;
        let (generation, watermark) = boundary(db)?;
        let (high, _) = position(db, project)?;
        if high != watermark {
            return refuse("snapshot_expired");
        }
        let pending = pending_board_drafts(db, project, actor, &root)?;
        let items = board_tasks_on(db, project, &root, &pending)?;
        let product = product(db, &pending)?;
        Ok((
            generation,
            watermark,
            ver(number(&project_row, "version"))?,
            items,
            product,
        ))
    })?;
    let reply = ReadReply {
        protocol: Protocol::default(),
        generation,
        project_id: project.to_owned(),
        version,
        high_watermark: watermark,
        data: QueryReply::Board(ReadPage {
            items,
            next_cursor: None,
            high_watermark: watermark,
            tail_cursor: None,
            prev_cursor: None,
            decision_revision: None,
        }),
    };
    reply.validate().map_err(CoreError::Refused)?;
    Ok((reply, product))
}

pub struct HistoryFollowRead {
    pub generation: String,
    pub through: Version,
    pub page: workspace_protocol::read::ReadPage<workspace_protocol::read::HistoryRow>,
    pub decisions: Option<Value>,
}

/// Product-only reads have no stream cursor. Pin the saved-product identity
/// against the committed head before decoding the card and product facts.
pub fn file_product_board(
    store: &Store,
    project: &str,
    actor: &str,
    pinned: impl Fn() -> CoreResult<()>,
) -> CoreResult<Option<(Vec<Value>, Vec<PendingBoardDraft>, FileCardFacts)>> {
    let pin = crate::store::owner_commands::pin(store)?;
    let board = store.file_product_board_rows(project, actor, pin.is_some(), &pinned)?;
    if board
        .as_ref()
        .is_some_and(|board| board.rows.len() + board.pending.len() > BOARD_TASK_LIMIT as usize)
    {
        return refuse("board_too_large");
    }
    Ok(board.map(|board| (board.rows, board.pending, board.facts)))
}

impl ProjectionReader {
    /// Publish a delta through exactly the board's read snapshot. Release
    /// the stream before assembling cards and product data on that snapshot.
    pub fn board_snapshot<T>(
        &self,
        store: &Store,
        product: impl FnOnce(&Connection, &[PendingBoardDraft]) -> CoreResult<T>,
    ) -> CoreResult<(ReadReply, T)> {
        if self.store.key() != store.key()
            || self.store.key().checkout_root() != store.key().checkout_root()
            || self.store.key().database() != store.key().database()
        {
            return refuse("project_storage_mismatch");
        }
        let mut model = self
            .model
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        board_snapshot_at(
            store,
            &self.project,
            &self.actor,
            move |db| {
                self.poll_model_at(&mut model, Some(db))?;
                let position = (
                    model.stream.generation().to_owned(),
                    model.stream.high_watermark(),
                );
                drop(model);
                Ok(position)
            },
            product,
        )
    }

    fn draft_board_reply(
        &self,
        rows: &[Value],
        pending: &[PendingBoardDraft],
        version: i64,
        high: i64,
        generation: String,
        watermark: Version,
        facts: Option<&FileCardFacts>,
    ) -> CoreResult<ReadReply> {
        let high = ver(high)?;
        if high != watermark {
            return refuse("snapshot_expired");
        }
        let root = self.store.key().checkout_root().to_str().unwrap_or("");
        if rows.len() + pending.len() > BOARD_TASK_LIMIT as usize {
            return refuse("board_too_large");
        }
        let mut items = rows
            .iter()
            .map(|row| task_card_on(None, facts, &self.project, root, row, true, true))
            .collect::<CoreResult<Vec<_>>>()?;
        for draft in pending {
            items.push(draft.card(&self.project, root)?);
        }
        let reply = ReadReply {
            protocol: Protocol::default(),
            generation,
            project_id: self.project.clone(),
            version: ver(version)?,
            high_watermark: high,
            data: QueryReply::Board(ReadPage {
                items,
                next_cursor: None,
                high_watermark: high,
                tail_cursor: None,
                prev_cursor: None,
                decision_revision: None,
            }),
        };
        reply.validate().map_err(CoreError::Refused)?;
        Ok(reply)
    }

    pub fn draft_board_snapshot<T>(
        &self,
        key: crate::ProjectKey,
        product: impl FnOnce(&[Value], &[PendingBoardDraft]) -> CoreResult<Option<T>>,
    ) -> CoreResult<Option<(ReadReply, T)>> {
        if key.checkout_root() != self.store.key().checkout_root() {
            return refuse("project_storage_mismatch");
        }
        self.store.live_location(key)?;
        let mut model = self
            .model
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pin = crate::store::owner_commands::pin(&self.store)?;
        let Some(board) =
            self.store
                .file_draft_board_rows(&self.project, &self.actor, pin.is_some())?
        else {
            return Ok(None);
        };
        drop(pin);
        self.poll_model(&mut model)?;
        let reply = self.draft_board_reply(
            &board.rows,
            &board.pending,
            board.version,
            board.high_watermark,
            model.stream.generation().to_owned(),
            model.stream.high_watermark(),
            None,
        )?;
        drop(model);
        Ok(product(&board.rows, &board.pending)?.map(|p| (reply, p)))
    }

    pub fn file_board_snapshot<T>(
        &self,
        key: crate::ProjectKey,
        product: impl FnOnce(&[Value], &[PendingBoardDraft], &FileCardFacts) -> CoreResult<Option<T>>,
    ) -> CoreResult<Option<(ReadReply, T)>> {
        if key.checkout_root() != self.store.key().checkout_root() {
            return refuse("project_storage_mismatch");
        }
        self.store.live_location(key)?;
        let mut model = self.model.lock().map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pin = crate::store::owner_commands::pin(&self.store)?;
        let Some(board) = self.store.file_board_with_notifications(&self.project, &self.actor, model.stream.high_watermark().get(), pin.is_some(), true)? else {
            return Ok(None);
        };
        drop(pin);
        self.poll_model_on(&mut model, None, Some(&board))?;
        let reply = self.draft_board_reply(
            &board.rows, &board.pending, board.version, board.high_watermark,
            model.stream.generation().to_owned(), model.stream.high_watermark(), Some(&board.facts),
        )?;
        drop(model);
        Ok(product(&board.rows, &board.pending, &board.facts)?.map(|value| (reply, value)))
    }


    pub fn stream_position(&self) -> CoreResult<(String, Version)> {
        let model = self
            .model
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        Ok((
            model.stream.generation().into(),
            model.stream.high_watermark(),
        ))
    }

    fn history_read<T>(
        &self,
        read: impl FnOnce(&rusqlite::Transaction<'_>, String, Version, Version) -> CoreResult<T>,
    ) -> CoreResult<T> {
        let mut history = self
            .history_store
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        if history.is_none() {
            let store =
                Store::open_waiting(self.store.key().clone(), crate::OpenMode::LiveReadOnly)?;
            if !self.store.same_database(&store) {
                return refuse("storage_replaced");
            }
            *history = Some(store);
        }
        let (generation, published) = self
            .published
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .clone();
        history.as_ref().unwrap().read_transaction(|db| {
            let root = self.store.key().checkout_root().to_string_lossy();
            let project = project_row(db, &self.project, &self.actor, &root)?;
            let (through, floor) = position(db, &self.project)?;
            if published < floor || published > through {
                return refuse("history_reset");
            }
            // A commit still waiting for the poller is covered by this page.
            // Leave publication to the existing stream so no other consumer
            // misses its invalidation.
            read(db, generation, through, ver(number(&project, "version"))?)
        })
    }

    fn file_history_read<T>(
        &self,
        read: impl FnOnce(&crate::store::FileHistory<'_>, String, Version, Version) -> CoreResult<T>,
    ) -> CoreResult<Option<T>> {
        let (generation, published) = self
            .published
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .clone();
        self.store.with_file_history(|file| {
            let (version, through, floor) = file.position(&self.project, &self.actor)?;
            let through = ver(through)?;
            if published < ver(floor)? || published > through {
                return refuse("history_reset");
            }
            read(file, generation, through, ver(version)?)
        })
    }

    fn file_history_query(&self, query: &CoreQuery) -> CoreResult<Option<ReadReply>> {
        self.file_history_read(|file, generation, high_watermark, version| {
            use history::FilePage;
            let (selector, style) = match query {
                CoreQuery::HistoryStep(target) => {
                    let reply = ReadReply {
                        protocol: Protocol::default(),
                        generation,
                        project_id: self.project.clone(),
                        version,
                        high_watermark,
                        data: QueryReply::History(history::file_step(file, &self.project, target)?),
                    };
                    reply.validate().map_err(CoreError::Refused)?;
                    return Ok(reply);
                }
                CoreQuery::History(p) => (p, FilePage::Forward(false)),
                CoreQuery::HistoryPageCompact(p) => (p, FilePage::Forward(true)),
                CoreQuery::HistoryEarlier(p) => (p, FilePage::Earlier),
                CoreQuery::HistoryTail(p) => (p, FilePage::Tail(false)),
                CoreQuery::HistoryTailCompact(p) => (p, FilePage::Tail(true)),
                _ => return refuse("unsupported_operation"),
            };
            let decisions = || {
                let bound = file.binding(&self.project, &selector.target)?;
                if bound.exact && file.control_bound(&bound) {
                    file.control.view(
                        bound.runtime,
                        &self.project,
                        bound.execution,
                        bound.session,
                        bound.execution_version,
                        bound.owner_epoch,
                        |at| file.legacy_position(bound.session, at),
                    )
                } else {
                    Ok((None, Vec::new()))
                }
            };
            let page = if matches!(style, FilePage::Tail(_)) {
                let (revision, breaks) = decisions()?;
                let mut page = history::file_page(file, &self.project, selector, style, &breaks)?;
                page.decision_revision = revision;
                page
            } else {
                let mut page = history::file_page(file, &self.project, selector, style, &[])?;
                page.decision_revision = decisions()?.0;
                page
            };
            let reply = ReadReply {
                protocol: Protocol::default(),
                generation,
                project_id: self.project.clone(),
                version,
                high_watermark,
                data: QueryReply::History(page),
            };
            reply.validate().map_err(CoreError::Refused)?;
            Ok(reply)
        })
    }

    /// Read one committed page without advancing or waiting for the board stream.
    pub fn history_query(&self, query: CoreQuery) -> CoreResult<ReadReply> {
        query.validate_body().map_err(CoreError::Refused)?;
        if let Some(reply) = self.file_history_query(&query)? {
            return Ok(reply);
        }
        self.history_read(|db, generation, high_watermark, version| {
            let reply = ReadReply {
                protocol: Protocol::default(),
                generation,
                project_id: self.project.clone(),
                version,
                high_watermark,
                data: self.history_data(db, query)?,
            };
            reply.validate().map_err(CoreError::Refused)?;
            Ok(reply)
        })
    }

    fn history_data(
        &self,
        db: &rusqlite::Transaction<'_>,
        query: CoreQuery,
    ) -> CoreResult<QueryReply> {
        Ok(match query {
            CoreQuery::HistoryStep(t) => QueryReply::History(history::step(db, &self.project, &t)?),
            op @ (CoreQuery::History(_)
            | CoreQuery::HistoryEarlier(_)
            | CoreQuery::HistoryTail(_)
            | CoreQuery::HistoryPageCompact(_)
            | CoreQuery::HistoryTailCompact(_)) => {
                let root = self
                    .store
                    .key()
                    .checkout_root()
                    .to_string_lossy()
                    .into_owned();
                let compact_tail = matches!(op, CoreQuery::HistoryTailCompact(_));
                let (mut page, target, revision) = match op {
                    CoreQuery::History(p) => {
                        (history::page(db, &self.project, &p)?, p.target, None)
                    }
                    CoreQuery::HistoryPageCompact(p) => (
                        history::page_with(db, &self.project, &p, true)?,
                        p.target,
                        None,
                    ),
                    CoreQuery::HistoryEarlier(p) => {
                        (history::earlier(db, &self.project, &p)?, p.target, None)
                    }
                    CoreQuery::HistoryTail(p) | CoreQuery::HistoryTailCompact(p) => {
                        let compact = compact_tail;
                        let (revision, breaks) = crate::workspace::control::history_decision_view(
                            db,
                            &root,
                            &self.project,
                            &self.actor,
                            &p.target,
                        )?;
                        (
                            history::tail_with(db, &self.project, &p, &breaks, compact)?,
                            p.target,
                            Some(revision),
                        )
                    }
                    _ => unreachable!(),
                };
                page.decision_revision = match revision {
                    Some(revision) => revision,
                    None => crate::workspace::control::history_decision_revision(
                        db,
                        &root,
                        &self.project,
                        &self.actor,
                        &target,
                    )?,
                };
                QueryReply::History(page)
            }
            _ => return refuse("unsupported_operation"),
        })
    }

    pub fn follow_history(
        &self,
        request: &workspace_protocol::read::HistoryFollowRequest,
        previous_decision: Option<&str>,
    ) -> CoreResult<HistoryFollowRead> {
        request.validate().map_err(CoreError::Refused)?;
        if request.project_id != self.project {
            return refuse("invalid_project");
        }
        if let Some(reply) = self.file_history_read(|file, generation, through, _| {
            if request.generation.as_ref().is_some_and(|expected| expected != &generation) {
                return refuse("history_reset");
            }
            let bound = match file.binding(&self.project, &request.task_id) {
                Ok(bound) if bound.exact && bound.execution == request.execution_id => bound,
                Ok(_) | Err(CoreError::Refused("not_found")) => {
                    return refuse("native_execution_binding_invalid");
                }
                Err(error) => return Err(error),
            };
            let selector = workspace_protocol::core::Page {
                target: request.task_id.clone(),
                cursor: request.cursor.clone(),
                limit: request.limit,
            };
            let style = if selector.cursor.is_some() {
                history::FilePage::Forward(false)
            } else {
                history::FilePage::Earlier
            };
            let mut page = history::file_page(file, &self.project, &selector, style, &[])?;
            if page.next_cursor.is_some() || page.tail_cursor.is_none() {
                return refuse("history_follow_backlog");
            }
            if !file.control_bound(&bound) {
                return refuse("native_execution_binding_invalid");
            }
            let (revision, decisions) = file.control.follow(
                bound.runtime,
                &self.project,
                bound.execution,
                bound.session,
                bound.execution_version,
                bound.owner_epoch,
                through,
                previous_decision,
                |at| file.legacy_position(bound.session, at),
            )?;
            page.decision_revision = Some(revision);
            let value = serde_json::to_value(&page)?;
            workspace_protocol::validate("HistoryPage", &value)
                .map_err(|_| CoreError::Refused("invalid_history_page"))?;
            Ok(HistoryFollowRead { generation, through, page, decisions })
        })? {
            return Ok(reply);
        }
        let root = self.store.key().checkout_root().to_string_lossy();
        self.history_read(|db, generation, through, _| {
            if request
                .generation
                .as_ref()
                .is_some_and(|expected| expected != &generation)
            {
                return refuse("history_reset");
            }
            let exact = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_tasks
                  WHERE project_id=? AND task_id=? AND execution_id=?)",
                (&self.project, &request.task_id, &request.execution_id),
                |row| row.get::<_, bool>(0),
            )?;
            if !exact {
                return refuse("native_execution_binding_invalid");
            }
            let selector = workspace_protocol::core::Page {
                target: request.task_id.clone(),
                cursor: request.cursor.clone(),
                limit: request.limit,
            };
            let mut page = if selector.cursor.is_some() {
                history::page(db, &self.project, &selector)?
            } else {
                history::earlier(db, &self.project, &selector)?
            };
            if page.next_cursor.is_some() || page.tail_cursor.is_none() {
                return refuse("history_follow_backlog");
            }
            let (revision, decisions) = crate::workspace::control::history_follow_decisions(
                db,
                &root,
                &self.project,
                &self.actor,
                &request.task_id,
                &request.execution_id,
                through,
                previous_decision,
            )?;
            page.decision_revision = Some(revision);
            let value = serde_json::to_value(&page)?;
            workspace_protocol::validate("HistoryPage", &value)
                .map_err(|_| CoreError::Refused("invalid_history_page"))?;
            Ok(HistoryFollowRead {
                generation,
                through,
                page,
                decisions,
            })
        })
    }
    pub fn new(store: Store, project: String, actor: String) -> CoreResult<Self> {
        let (high, versions) =
            if let Some((high, entries)) = store.file_project_versions(&project, &actor)? {
                let versions = entries
                    .into_iter()
                    .map(|(id, version)| Ok((id, ver(version)?)))
                    .collect::<CoreResult<_>>()?;
                (ver(high)?, versions)
            } else {
                store.read(|db| {
                    project_row(
                        db,
                        &project,
                        &actor,
                        store.key().checkout_root().to_str().unwrap_or(""),
                    )?;
                    let (high, _) = position(db, &project)?;
                    let versions = db
                        .prepare("SELECT task_id,version FROM workspace_tasks WHERE project_id=?")?
                        .query_map([&project], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()?
                        .into_iter()
                        .map(|(id, v)| Ok((id, ver(v)?)))
                        .collect::<CoreResult<_>>()?;
                    Ok((high, versions))
                })?
            };
        let stream = EventStream::new(
            StreamKey::Project {
                project_id: project.clone(),
            },
            high,
        );
        Ok(Self {
            store,
            project,
            actor,
            history_store: Mutex::new(None),
            published: Mutex::new((stream.generation().to_owned(), high)),
            model: Mutex::new(Model {
                stream,
                versions,
                activity_warning: BTreeMap::new(),
                project_version: ver(0)?,
                history_heads: Vec::new(),
                task_changes: Vec::new(),
            }),
        })
    }
    pub fn query(&self, query: CoreQuery) -> CoreResult<ReadReply> {
        query.validate_body().map_err(CoreError::Refused)?;
        if matches!(query, CoreQuery::History(_) | CoreQuery::HistoryEarlier(_)
            | CoreQuery::HistoryTail(_) | CoreQuery::HistoryPageCompact(_)
            | CoreQuery::HistoryTailCompact(_) | CoreQuery::HistoryStep(_))
        {
            if let Some(reply) = self.file_history_query(&query)? {
                return Ok(reply);
            }
        }
        // Serialize stream publication and snapshot creation: neither can race past the other's watermark.
        let mut model = self
            .model
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        let pin = if matches!(
            query,
            CoreQuery::TasksBoard(_)
                | CoreQuery::TasksPage(_)
                | CoreQuery::ProjectSnapshot(_)
                | CoreQuery::TaskGet(_)
                | CoreQuery::TaskState(_)
                | CoreQuery::TaskDescription(_)
        ) {
            crate::store::owner_commands::pin(&self.store)?
        } else {
            None
        };
        if let CoreQuery::TasksBoard(target) = &query {
            if target.id != self.project {
                return refuse("invalid_project");
            }
                if let Some(board) =
                    self.store
                        .file_board_with_notifications(&self.project, &self.actor, model.stream.high_watermark().get(), pin.is_some(), false)?
                {
                    self.poll_model_on(&mut model, None, Some(&board))?;
                    return self.draft_board_reply(
                        &board.rows,
                        &board.pending,
                        board.version,
                        board.high_watermark,
                        model.stream.generation().to_owned(),
                        model.stream.high_watermark(),
                        Some(&board.facts),
                    );
                }
        }
        self.poll_model(&mut model)?;
        let generation = model.stream.generation().to_owned();
        if let CoreQuery::TaskDescription(target) = &query {
            if let Some((project_version, high, version, description)) = self
                .store
                .file_task_description(&self.project, &self.actor, &target.id, pin.is_some())?
            {
                let high = ver(high)?;
                if high != model.stream.high_watermark() {
                    return refuse("snapshot_expired");
                }
                let reply = ReadReply {
                    protocol: Protocol::default(),
                    generation,
                    project_id: self.project.clone(),
                    version: ver(project_version)?,
                    high_watermark: high,
                    data: QueryReply::TaskDescription(TaskDescription {
                        task_id: target.id.clone(),
                        version: ver(version)?,
                        description,
                    }),
                };
                reply.validate().map_err(CoreError::Refused)?;
                return Ok(reply);
            }
        }
        if let CoreQuery::TaskGet(target) | CoreQuery::TaskState(target) = &query {
            if let Some(board) = self.store.file_task_detail_rows(
                &self.project,
                &self.actor,
                &target.id,
                pin.is_some(),
            )? {
                let high = ver(board.high_watermark)?;
                if high != model.stream.high_watermark() {
                    return refuse("snapshot_expired");
                }
                let root = self.store.key().checkout_root().to_str().unwrap_or("");
                let item = match (board.rows.as_slice(), board.pending.as_slice()) {
                    ([row], []) => task_card_on(None, Some(&board.facts), &self.project, root, row, true, true)?,
                    ([], [draft]) => draft.card(&self.project, root)?,
                    ([], []) => return refuse("not_found"),
                    _ => return refuse("snapshot_expired"),
                };
                let reply = ReadReply {
                    protocol: Protocol::default(),
                    generation,
                    project_id: self.project.clone(),
                    version: ver(board.version)?,
                    high_watermark: high,
                    data: if matches!(query, CoreQuery::TaskGet(_)) {
                        QueryReply::Task(item)
                    } else {
                        QueryReply::State(item)
                    },
                };
                reply.validate().map_err(CoreError::Refused)?;
                return Ok(reply);
            }
        }
        if let CoreQuery::ProjectSnapshot(page) | CoreQuery::TasksPage(page) = &query {
            if page.target != self.project {
                return refuse("invalid_project");
            }
            // Only choose a scan range here. render_task_page validates the
            // cursor against the exact generation, watermark and pending set.
            let (after, limit) = match page.cursor.as_deref().and_then(|cursor| cursor.split_once('.')) {
                Some(("nt3", _)) => (0, 0),
                Some(("nt2", suffix)) => (
                    suffix.split_once('.').and_then(|(_, sequence)| sequence.parse::<i64>().ok())
                        .filter(|sequence| *sequence >= 0).unwrap_or_default(),
                    usize::from(page.limit) + 1,
                ),
                _ => (0, usize::from(page.limit) + 1),
            };
            if let Some(board) = self.store.file_project_task_page(
                &self.project, &self.actor, after, limit, pin.is_some(),
            )? {
                    let high = ver(board.high_watermark)?;
                    if high != model.stream.high_watermark() {
                        return refuse("snapshot_expired");
                    }
                    let version = ver(board.version)?;
                    let root = self.store.key().checkout_root().to_str().unwrap_or("");
                    let binding = task_page_binding(
                        &generation,
                        &self.project,
                        version,
                        high,
                        page.limit,
                        &board.pending,
                    )?;
                    let result = render_task_page(
                        &self.project,
                        root,
                        page,
                        &binding,
                        &board.pending,
                        high,
                        |after| {
                            Ok(board
                                .sequences
                                .iter()
                                .copied()
                                .zip(&board.rows)
                                .skip_while(|(sequence, _)| *sequence <= after)
                                .take(usize::from(page.limit) + 1)
                                .collect())
                        },
                        |row| task_card_on(None, Some(&board.facts), &self.project, root, row, true, true),
                    )?;
                    let reply = ReadReply {
                        protocol: Protocol::default(),
                        generation,
                        project_id: self.project.clone(),
                        version,
                        high_watermark: high,
                        data: QueryReply::Tasks(result),
                    };
                    reply.validate().map_err(CoreError::Refused)?;
                    return Ok(reply);
            }
        }
        self.store.read_transaction(|db| {
            let p=project_row(db,&self.project,&self.actor,self.store.key().checkout_root().to_str().unwrap_or(""))?;
            let (high,_)=position(db,&self.project)?;
            if high!=model.stream.high_watermark() {return refuse("snapshot_expired");}
            let version=ver(number(&p,"version"))?;
            let data=match query {
                CoreQuery::TasksBoard(target)=>{
                    if target.id!=self.project {return refuse("invalid_project");}
                    let root = self.store.key().checkout_root().to_str().unwrap_or("");
                    let pending = pending_board_drafts(db, &self.project, &self.actor, root)?;
                    let items = board_tasks_on(db, &self.project, root, &pending)?;
                    QueryReply::Board(ReadPage {items,next_cursor:None,high_watermark:high,tail_cursor:None,prev_cursor:None,decision_revision:None})
                },
                CoreQuery::ProjectSnapshot(page)|CoreQuery::TasksPage(page)=>{
                    if page.target!=self.project {return refuse("invalid_project");}
                    let root = self.store.key().checkout_root().to_str().unwrap_or("");
                    let pending = pending_board_drafts(db, &self.project, &self.actor, root)?;
                    let binding = task_page_binding(&generation, &self.project, version, high, page.limit, &pending)?;
                    QueryReply::Tasks(task_page_on(db, &self.project, root, &page, &binding, &pending, high)?)
                },
                CoreQuery::TaskGet(t) => {
                    let root = self.store.key().checkout_root().to_str().unwrap_or("");
                    QueryReply::Task(owner_task_detail_on(db, &self.project, &self.actor, root, &t.id)?)
                },
                CoreQuery::TaskDescription(t) => {
                    let materialized = db.query_row(
                        "SELECT description, version FROM workspace_tasks WHERE project_id=? AND task_id=?",
                        (&self.project, &t.id),
                        |row| Ok((row.get(0)?, row.get::<_, i64>(1)?)),
                    ).optional()?;
                    let (description, version) = match materialized {
                        Some(task) => task,
                        None => {
                            let root = self.store.key().checkout_root().to_str().unwrap_or("");
                            let pending = pending_board_drafts(db, &self.project, &self.actor, root)?;
                            let draft = pending.iter().find(|draft| draft.id() == t.id)
                                .ok_or(CoreError::Refused("not_found"))?;
                            (draft.full_description()?, 1)
                        }
                    };
                    QueryReply::TaskDescription(TaskDescription { task_id: t.id, version: ver(version)?, description })
                },
                CoreQuery::TaskState(t) => {
                    let root = self.store.key().checkout_root().to_str().unwrap_or("");
                    QueryReply::State(owner_task_detail_on(db, &self.project, &self.actor, root, &t.id)?)
                },
                history => self.history_data(db, history)?,
            };
            let reply=ReadReply {protocol:Protocol::default(),generation,project_id:self.project.clone(),version,high_watermark:high,data};
            reply.validate().map_err(CoreError::Refused)?; Ok(reply)
        })
    }
    pub fn subscribe(&self, generation: &str, after: Version) -> CoreResult<Subscription> {
        let mut model = self
            .model
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        Ok(model.stream.subscribe(generation, after))
    }
    pub fn poll(&self) -> CoreResult<()> {
        let mut model = self
            .model
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?;
        self.poll_model(&mut model)
    }
    /// Only the latest batch can carry the optional metadata captured in its
    /// own SQLite snapshot. A queued older batch falls back to ordinary reads.
    pub fn history_heads(
        &self,
        generation: &str,
        through: Version,
    ) -> Vec<workspace_protocol::read::HistoryHead> {
        self.model
            .lock()
            .ok()
            .filter(|model| {
                model.stream.generation() == generation && model.stream.high_watermark() == through
            })
            .map(|model| model.history_heads.clone())
            .unwrap_or_default()
    }
    pub fn task_changes(&self, generation: &str, through: Version) -> Vec<TaskDeltaScope> {
        self.model
            .lock()
            .ok()
            .filter(|model| {
                model.stream.generation() == generation && model.stream.high_watermark() == through
            })
            .map(|model| model.task_changes.clone())
            .unwrap_or_default()
    }

    fn poll_model(&self, model: &mut Model) -> CoreResult<()> {
        self.poll_model_at(model, None)
    }

    fn poll_model_at(&self, model: &mut Model, snapshot: Option<&Connection>) -> CoreResult<()> {
        self.poll_model_on(model, snapshot, None)
    }

    fn poll_model_on(
        &self,
        model: &mut Model,
        snapshot: Option<&Connection>,
        anchored: Option<&crate::store::FileBoardRows>,
    ) -> CoreResult<()> {
        let after = model.stream.high_watermark();
        // An unchanged committed window needs no task/detail lookup. A
        // changed window still needs all entities from the same snapshot.
        let current = match (snapshot, anchored) {
            (Some(_), _) | (_, Some(_)) => None,
            (None, None) => match self
                .store
                .file_notifications(&self.project, &self.actor, after.get())?
            {
                Some((high, _)) if high == after.get() => return Ok(()),
                Some(_) => self
                    .store
                    .file_board_delta(&self.project, &self.actor, after.get())?,
                None => None,
            },
        };
        let file_board = anchored.or(current.as_ref());
        #[cfg(feature = "test-observations")]
        let mut timings =
            crate::test_observations::observing(Some(self.store.key().checkout_root()))
                .then(Vec::new);
        let read = |db: Option<&Connection>| -> CoreResult<_> {
            let (high, entries) = if let Some(db) = db {
                project_row(
                    db,
                    &self.project,
                    &self.actor,
                    self.store.key().checkout_root().to_str().unwrap_or(""),
                )?;
                let (high, floor) = position(db, &self.project)?;
                if after < floor || after > high {
                    return refuse("resync_required");
                }
                if high == after {
                    return Ok((high, Vec::new(), Vec::new(), Vec::new(), Vec::new()));
                }
                let entries=db.prepare("SELECT sequence,entity_id,kind FROM workspace_outbox WHERE project_id=? AND sequence>? ORDER BY sequence LIMIT 10001")?
                .query_map(rusqlite::params![self.project,after.get()],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?
                .collect::<Result<Vec<_>,_>>()?;
                (high, entries)
            } else {
                let board = file_board
                    .as_ref()
                    .ok_or(CoreError::Refused("snapshot_expired"))?;
                (ver(board.high_watermark)?, board.notifications.clone())
            };
            if high == after {
                return Ok((high, Vec::new(), Vec::new(), Vec::new(), Vec::new()));
            }
            if entries.len() > 10000
                || entries.first().map(|r| r.0) != Some(after.get() + 1)
                || entries.last().map(|r| r.0) != Some(high.get())
                || entries.windows(2).any(|w| w[1].0 != w[0].0 + 1)
            {
                return refuse("resync_required");
            }
            // The writer appends a task row immediately before its paired execution
            // row. Any legacy or explicit task row conservatively refreshes details.
            let mut scopes = BTreeMap::new();
            for (index, (_, id, kind)) in entries.iter().enumerate() {
                if kind != "task" {
                    continue;
                }
                let pair = entries.get(index + 1).map(|row| row.2.as_str());
                let history_only =
                    matches!(pair, Some("execution_history" | "execution_history_reset"));
                let history_reset = pair == Some("execution_history_reset");
                scopes
                    .entry(id.clone())
                    .and_modify(|(only, reset): &mut (bool, bool)| {
                        *only &= history_only;
                        *reset |= history_reset;
                    })
                    .or_insert((history_only, history_reset));
            }
            let mut changes = Vec::new();
            let mut task_changes = Vec::new();
            let mut activity_warning_updates = Vec::new();
            for (id, (history_only, history_reset)) in scopes {
                #[cfg(feature = "test-observations")]
                let started = timings.as_ref().map(|_| std::time::Instant::now());
                let base_version = model.versions.get(&id).copied().unwrap_or(ver(0)?);
                let root = self.store.key().checkout_root().to_str().unwrap_or("");
                let current = if let Some(db) = db {
                    listed_task(db, &self.project, root, &id)?
                } else {
                    file_board.as_ref().and_then(|board| {
                        board.rows.iter()
                            .find(|row| field(row, "task_id") == Some(id.as_str()))
                            .map(|row| task_card_on(None, Some(&board.facts), &self.project, root, row, true, true))
                    }).transpose()?
                };
                let (new_version, operation) = match current {
                    Some(t) if t.version > base_version => (
                        t.version,
                        DeltaOperation::Upsert(PublicEntity::TaskProjection(t)),
                    ),
                    Some(_) => continue,
                    None => (
                        ver(base_version
                            .get()
                            .checked_add(1)
                            .ok_or(CoreError::Refused("resync_required"))?)?,
                        DeltaOperation::Remove,
                    ),
                };
                let result = matches!(&operation, DeltaOperation::Upsert(PublicEntity::TaskProjection(task)) if task.phase == "result");
                let activity_warning = matches!(
                    &operation,
                    DeltaOperation::Upsert(PublicEntity::TaskProjection(task))
                        if task.warnings.iter().any(|warning| warning == "execution_activity_unconfirmed")
                );
                let warning_changed = model
                    .activity_warning
                    .get(&id)
                    .is_some_and(|previous| *previous != activity_warning);
                task_changes.push(TaskDeltaScope {
                    task_id: id.clone(),
                    history: true,
                    history_reset,
                    card: !history_only || warning_changed,
                    decisions: !history_only,
                    result: !history_only && result,
                });
                activity_warning_updates.push((id.clone(), activity_warning));
                changes.push(EntityChange {
                    kind: EntityKind::Task,
                    id,
                    base_version,
                    new_version,
                    operation,
                });
                #[cfg(feature = "test-observations")]
                if let (Some(timings), Some(started)) = (&mut timings, started) {
                    timings.push(started.elapsed());
                }
            }
            if changes.is_empty() {
                #[cfg(feature = "test-observations")]
                let started = timings.as_ref().map(|_| std::time::Instant::now());
                changes.push(EntityChange {
                    kind: EntityKind::Project,
                    id: self.project.clone(),
                    base_version: model.project_version,
                    new_version: high,
                    operation: DeltaOperation::Invalidate,
                });
                #[cfg(feature = "test-observations")]
                if let (Some(timings), Some(started)) = (&mut timings, started) {
                    timings.push(started.elapsed());
                }
            }
            let head_ids = changes
                .iter()
                .filter_map(|change| match &change.operation {
                    DeltaOperation::Upsert(PublicEntity::TaskProjection(task))
                        if task.execution_id.is_some() && task.phase != "unknown" =>
                    {
                        Some(change.id.as_str())
                    }
                    _ => None,
                })
                .take(workspace_protocol::read::HISTORY_HEAD_LIMIT + 1)
                .collect::<Vec<_>>();
            // A missing optimization hint never prevents the durable delta
            // or changes what it authorizes.
            let history_heads = match self.store.file_history_heads(
                &self.project,
                &self.actor,
                high.get(),
                &head_ids,
            ) {
                Ok(Some(heads)) => heads,
                Ok(None) => db
                    .map(|db| {
                        history::heads(
                            db,
                            &self.project,
                            self.store.key().checkout_root().to_str().unwrap_or(""),
                            &head_ids,
                        )
                        .unwrap_or_default()
                    })
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            Ok((
                high,
                changes,
                history_heads,
                task_changes,
                activity_warning_updates,
            ))
        };
        #[cfg(feature = "test-observations")]
        let mut read = read;
        let (high, changes, history_heads, task_changes, activity_warning_updates) = match snapshot
        {
            Some(db) => read(Some(db))?,
            None if file_board.is_some() => read(None)?,
            None => self.store.read(|db| read(Some(db)))?,
        };
        if high == after {
            return Ok(());
        }
        let batch = DeltaBatch {
            generation: model.stream.generation().into(),
            stream_key: StreamKey::Project {
                project_id: self.project.clone(),
            },
            from_sequence: ver(after.get() + 1)?,
            through_sequence: high,
            changes,
        };
        model.stream.publish(batch.clone())?;
        self.published
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .1 = high;
        model.history_heads = history_heads;
        model.task_changes = task_changes;
        for (task, warning) in activity_warning_updates {
            model.activity_warning.insert(task, warning);
        }
        #[cfg(feature = "test-observations")]
        if let Some(timings) = timings {
            use crate::test_observations::{record, Batch, Change, Observation};
            record(Observation::Projection {
                batch: Batch {
                    project: self.project.clone(),
                    generation: batch.generation.clone(),
                    from: batch.from_sequence.get(),
                    through: batch.through_sequence.get(),
                },
                depth: (high.get() - after.get()) as usize,
                changes: batch
                    .changes
                    .iter()
                    .zip(timings)
                    .map(|(change, duration)| {
                        let kind = if change.kind == EntityKind::Task {
                            "task"
                        } else {
                            "project"
                        };
                        (
                            Change {
                                kind: kind.into(),
                                id: change.id.clone(),
                                version: change.new_version.get(),
                            },
                            duration,
                        )
                    })
                    .collect(),
            });
        }
        for c in batch.changes {
            if c.kind == EntityKind::Task {
                model.versions.insert(c.id, c.new_version);
            } else if c.kind == EntityKind::Project {
                model.project_version = c.new_version;
            }
        }
        Ok(())
    }
    pub fn drain(subscription: &Subscription) -> Vec<StreamFrame> {
        std::iter::from_fn(|| subscription.next()).collect()
    }
}
impl crate::ports::CoreMachinePort for ProjectionReader {
    fn query(&self, q: CoreQuery) -> CoreResult<ReadReply> {
        self.query(q)
    }
    fn command(&self, _: CoreCommand) -> CoreResult<workspace_protocol::core::MutationReceipt> {
        refuse("read_only_provider")
    }
}
fn project_row(db: &Connection, project: &str, actor: &str, root: &str) -> CoreResult<Value> {
    let p = row(
        db,
        "SELECT * FROM workspace_projects WHERE project_id=?",
        [project],
    )?
    .ok_or(CoreError::Refused("project_inactive"))?;
    if field(&p, "project_root") != Some(root) || field(&p, "activated_by") != Some(actor) {
        return refuse("unauthorized");
    }
    Ok(p)
}
fn position(db: &Connection, project: &str) -> CoreResult<(Version, Version)> {
    let p = row(
        db,
        "SELECT high_watermark,retained_floor FROM workspace_outbox_state WHERE project_id=?",
        [project],
    )?;
    Ok(match p {
        Some(p) => (
            ver(number(&p, "high_watermark"))?,
            ver(number(&p, "retained_floor"))?,
        ),
        None => (ver(0)?, ver(0)?),
    })
}
pub(super) fn parse_cursor(cursor: Option<&str>, prefix: &str, binding: &str) -> CoreResult<i64> {
    let Some(cursor) = cursor else {
        return Ok(0);
    };
    let fields: Vec<_> = cursor.split('.').collect();
    if fields.len() != 3 || fields[0] != prefix || fields[1] != binding {
        return refuse("snapshot_expired");
    }
    let value = fields[2]
        .parse::<i64>()
        .map_err(|_| CoreError::Refused("invalid_cursor"))?;
    if value < 0 || value.to_string() != fields[2] {
        return refuse("invalid_cursor");
    }
    Ok(value)
}
mod code_mode;
mod file_card_facts;
pub(crate) mod file_card_routes;
mod file_card_waits;
mod file_card_recovery;
mod file_card_owner;
use file_card_owner::{file_checkout_consultation, file_external_close_blocker, file_owner_completed_externally};
pub use file_card_owner::file_unconfirmed_close_at;
mod file_card_resources;
mod file_card_checkout;
pub use file_card_facts::FileCardFacts;
mod history;
pub use code_mode::{
    argv_text as command_argv_text, calls as code_mode_calls, is_script as is_code_mode_update,
};
/// Extract literal calls only from an actual retained Code Mode wrapper.
/// Ordinary tools carrying a `code` argument are never treated as scripts.
pub fn code_mode_calls_for_update(update: &serde_json::Value) -> Vec<serde_json::Value> {
    if !code_mode::is_script(update) {
        return Vec::new();
    }
    let mut calls = code_mode::script_code(update)
        .map(|code| code_mode::parse_script(&code))
        .unwrap_or_default();
    // Older wrappers only have script hints. New OpenCode gateway reads have
    // separate display rows, including paths the script computed at runtime.
    if update["cortexProjectReadRows"] == true {
        calls.retain(|call| call["tool"] != "project_read" || call.get("server").is_some());
    }
    calls
}
pub use history::{
    is_legacy_language_notice, retained_command_text, tool_step, tool_step_from,
    WORKSPACE_REPLY_PREFIX,
};

#[cfg(test)]
mod latency_diagnostic {
    use super::*;
    #[test]
    #[ignore = "explicit read-only measurement of an authorized database copy"]
    fn copied_store_board_and_eager_history() {
        let path = std::env::var("CORTEX_BENCH_COPY").expect("authorized copy path required");
        let db =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.pragma_update(None, "query_only", "ON").unwrap();
        let (project, root): (String, String) = db
            .query_row(
                "SELECT project_id,project_root FROM workspace_projects LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let ids = db
            .prepare("SELECT task_id FROM workspace_tasks WHERE project_id=? ORDER BY sequence")
            .unwrap()
            .query_map([&project], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let start = std::time::Instant::now();
        let items = ids
            .iter()
            .map(|id| task(&db, &project, &root, id).unwrap().unwrap())
            .collect::<Vec<_>>();
        let board = start.elapsed();
        let bytes = serde_json::to_vec(&items).unwrap().len();
        let mut pages = 0;
        let mut rows = 0;
        for t in items.iter().filter(|t| t.execution_id.is_some()) {
            let mut cursor = None;
            loop {
                let p = history::page(
                    &db,
                    &project,
                    &workspace_protocol::core::Page {
                        target: t.task_id.clone(),
                        cursor,
                        limit: 100,
                    },
                )
                .unwrap();
                pages += 1;
                rows += p.items.len();
                cursor = p.next_cursor;
                if cursor.is_none() {
                    break;
                }
                assert!(pages < 10000);
            }
        }
        eprintln!("copied_store tasks={} bytes={} board_ms={:.3} eager_board_plus_history_ms={:.3} history_pages={} visible_history_rows={}",
            items.len(),bytes,board.as_secs_f64()*1000.,start.elapsed().as_secs_f64()*1000.,pages,rows);
    }

    /// Walks every task's conversation from its end with `history.tail` (the read a conversation view makes), pages of 100
    /// shown rows, and prints per-task page counts, rows, serialized bytes and the slowest page. Read-only; needs a copy.
    #[test]
    #[ignore = "explicit read-only measurement of an authorized database copy"]
    fn copied_store_tail_walk() {
        let path = std::env::var("CORTEX_BENCH_COPY").expect("authorized copy path required");
        let db =
            Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.pragma_update(None, "query_only", "ON").unwrap();
        let (project, root): (String, String) = db
            .query_row(
                "SELECT project_id,project_root FROM workspace_projects LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let ids = db
            .prepare("SELECT task_id FROM workspace_tasks WHERE project_id=? ORDER BY sequence")
            .unwrap()
            .query_map([&project], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let limit: u16 = std::env::var("CORTEX_BENCH_LIMIT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(100);
        // CORTEX_BENCH_COMPACT=1 reads the pages of `history.tailCompact` instead of `history.tail`.
        let compact = std::env::var("CORTEX_BENCH_COMPACT").is_ok_and(|v| v == "1");
        // CORTEX_BENCH_TASK=<task id> walks that task only.
        let only = std::env::var("CORTEX_BENCH_TASK").ok();
        for id in ids {
            if only.as_ref().is_some_and(|only| *only != id) {
                continue;
            }
            let Some(t) = task(&db, &project, &root, &id).unwrap() else {
                continue;
            };
            if t.execution_id.is_none() {
                continue;
            }
            let (mut cursor, mut pages, mut rows, mut bytes) = (None, 0usize, 0usize, 0usize);
            let mut kinds = std::collections::BTreeMap::<String, (usize, usize, usize)>::new();
            let (mut slowest, mut first) = (0f64, 0f64);
            let all = std::time::Instant::now();
            loop {
                let at = std::time::Instant::now();
                let page = match history::tail_with(
                    &db,
                    &project,
                    &workspace_protocol::core::Page {
                        target: id.clone(),
                        cursor: cursor.clone(),
                        limit,
                    },
                    &[],
                    compact,
                ) {
                    Ok(page) => page,
                    Err(error) => {
                        eprintln!("tail_walk task={id} error={error:?}");
                        break;
                    }
                };
                let ms = at.elapsed().as_secs_f64() * 1000.;
                if pages == 0 {
                    first = ms;
                }
                slowest = slowest.max(ms);
                pages += 1;
                rows += page.items.len();
                bytes += serde_json::to_vec(&page.items).unwrap().len();
                for item in &page.items {
                    let entry = kinds
                        .entry(item.kind.clone())
                        .or_insert((0usize, 0usize, 0usize));
                    entry.0 += 1;
                    let n = item.text.as_deref().map_or(0, str::len);
                    entry.1 += n;
                    entry.2 = entry.2.max(n);
                }
                cursor = page.prev_cursor.clone();
                if cursor.is_none() || pages >= 4000 {
                    break;
                }
            }
            if rows > 300 {
                eprintln!("tail_walk task={id} pages={pages} rows={rows} bytes={bytes} first_ms={first:.1} slowest_ms={slowest:.1} total_ms={:.0} kinds(count,text_bytes,max_text)={kinds:?}", all.elapsed().as_secs_f64() * 1000.);
            }
        }
    }
}
#[cfg(test)]
mod pending_draft_tests {
    use super::*;
    use workspace_protocol::core::Page;

    #[test]
    fn pending_drafts_are_paged_once_and_bound_to_the_snapshot() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE workspace_tasks (sequence INTEGER, task_id TEXT, project_id TEXT)",
        )
        .unwrap();
        let pending: Vec<_> = (1..=3)
            .map(|n| PendingBoardDraft::for_test(format!("wt_{n:032x}"), format!("Draft {n}")))
            .collect();
        let mut selector = Page {
            target: "project".into(),
            cursor: None,
            limit: 1,
        };
        let high = Version::new(0).unwrap();
        let mut seen = Vec::new();
        for draft in &pending {
            let page =
                task_page_on(&db, "project", "/", &selector, "binding", &pending, high).unwrap();
            assert_eq!(page.items.len(), 1);
            let task = &page.items[0];
            assert_eq!(task.task_id, draft.id());
            assert_eq!(task.version.get(), 1);
            assert_eq!(task.execution_state, "not_started");
            assert!(seen.iter().all(|id| id != &task.task_id));
            seen.push(task.task_id.clone());
            assert_eq!(page.high_watermark, high);
            selector.cursor = page.next_cursor;
            if selector.cursor.is_some() {
                let err = task_page_on(&db, "project", "/", &selector, "changed", &pending, high)
                    .unwrap_err();
                assert_eq!(err.code(), "snapshot_expired");
            }
        }
        assert!(selector.cursor.is_none());
    }
}

#[cfg(test)]
mod files_wait_tests {
    use crate::{lifecycle, store::Store};
    use serde_json::json;
    #[test]
    fn projected_capacity_notices_follow_the_task_language() {
        let root = std::env::temp_dir().join(format!("capacity-language-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        lifecycle::TaskMachine::new(&store)
            .create("t", "g", "o")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
            for (language, engine, rate, quota) in [
                (
                    "en", "Waiting for an engine connection slot",
                    "Waiting for the provider's rate limit to reset", "Waiting for the provider's usage quota to reset",
                ),
                (
                    "ru", "Ожидаем свободного места для подключения к движку",
                    "Ожидаем сброса ограничения частоты запросов у провайдера", "Ожидаем сброса квоты использования у провайдера",
                ),
            ] {
                lifecycle::event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":language}}))?;
                assert_eq!(super::engine_capacity_notice(db, "t")?, engine);
                for (code, expected) in [("provider_rate_limited", rate), ("provider_quota_limited", quota)] {
                    lifecycle::event_tx(db, "t", "NATIVE_PROVIDER_ROUTE_WAITING",
                        json!({"reason":code,"owner_epoch":1,"wait_id":format!("{language}:{code}")}))?;
                    assert_eq!(super::provider_route_wait(db, "t")?, Some(expected));
                }
            }
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn auto_mode_and_its_resolved_route_are_projected_separately_and_survive_a_new_pin() {
        let root = std::env::temp_dir().join(format!("auto-projection-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        lifecycle::TaskMachine::new(&store)
            .create("t", "Work", "owner")
            .unwrap();
        store
            .write(|db| {
                // A manual task (and one with legacy four-key settings) projects nothing.
                assert_eq!(super::coordinator_resolution_of(db, "t")?, None);
                lifecycle::event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{
                    "model":"m","effort":"","mode":"auto","language":"en"},"activation":"initial"}))?;
                assert_eq!(super::coordinator_resolution_of(db, "t")?, None);
                // Auto mode with no resolved route yet: only the mode.
                lifecycle::event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{
                    "model":"m","effort":"","mode":"auto","language":"en",
                    "coordinator":{"mode":"auto","strategy":"quality","adaptiveEscalation":false}},
                    "activation":"initial"}))?;
                let shown = super::coordinator_resolution_of(db, "t")?.unwrap();
                assert_eq!(shown, json!({"mode":"auto","strategy":"quality","adaptiveEscalation":false}));
                // The provisional pin, then the final one: the latest resolution is shown.
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ROUTE", json!({"route_id":"xr_a",
                    "parameters":{},"resolution":{"source":"auto_provisional"}}))?;
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ROUTE", json!({"route_id":"xr_b",
                    "parameters":{"thought_level":"high"},
                    "resolution":{"source":"auto","selection":{"model":"sol","effort":"high"}}}))?;
                let shown = super::coordinator_resolution_of(db, "t")?.unwrap();
                assert_eq!(shown["resolution"]["source"], "auto");
                assert_eq!(shown["resolution"]["selection"]["model"], "sol");
                assert_eq!(shown["strategy"], "quality");
                assert!(shown.get("escalations").is_none());
                // A runtime escalation newer than the pin becomes the shown route, with its
                // history; one made before a switch to manual no longer shows.
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ESCALATED", json!({"auto":true,
                    "kind":"effort","trigger":"request","requested_by":"coordinator",
                    "reason":"Wider than described.",
                    "from":{"model":"sol","effort":"high"},"to":{"model":"sol","effort":"xhigh"},
                    "pin":{"route_id":"xr_b","parameters":{"thought_level":"xhigh"},
                        "resolution":{"source":"escalation","selection":{"model":"sol","effort":"xhigh"}}}}))?;
                // An ordinary degenerate-turn move has no `auto` mark and is not part of it.
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ESCALATED",
                    json!({"pin":{"route_id":"xr_x"},"reason":"native_turn_degenerate"}))?;
                let shown = super::coordinator_resolution_of(db, "t")?.unwrap();
                assert_eq!(shown["resolution"]["source"], "escalation");
                assert_eq!(shown["resolution"]["selection"]["effort"], "xhigh");
                assert_eq!(shown["escalations"].as_array().unwrap().len(), 1);
                assert_eq!(shown["escalations"][0]["kind"], "effort");
                assert_eq!(shown["escalations"][0]["requestedBy"], "coordinator");
                assert_eq!(shown["escalations"][0]["from"]["effort"], "high");
                assert_eq!(shown["escalations"][0]["to"]["effort"], "xhigh");
                // A new classification pin after the escalation shows again.
                lifecycle::event_tx(db, "t", "NATIVE_COORDINATOR_ROUTE", json!({"route_id":"xr_c",
                    "parameters":{},"resolution":{"source":"auto","selection":{"model":"opus"}}}))?;
                let shown = super::coordinator_resolution_of(db, "t")?.unwrap();
                assert_eq!(shown["resolution"]["selection"]["model"], "opus");
                // Switching the task back to manual settings removes it.
                lifecycle::event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{
                    "model":"m","effort":"","mode":"auto","language":"en",
                    "coordinator":{"mode":"manual","strategy":"balanced","adaptiveEscalation":true}},
                    "activation":"next_use"}))?;
                assert_eq!(super::coordinator_resolution_of(db, "t")?, None);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovering_file_wait_projection_clears_and_can_open_again() {
        let root = std::env::temp_dir().join(format!("recovering-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        let machine = lifecycle::TaskMachine::new(&store);
        machine.create("t", "Work", "owner").unwrap();
        machine.create("h", "Holding", "owner").unwrap();
        let base = root.to_str().unwrap();
        store.write(|db| {
            db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)", [base])?;
            db.execute("INSERT INTO acp_host_sessions VALUES ('s',?,'t','{}','{}','[]','now',NULL)", [base])?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES ('card','p','Work','e','now')", [])?;
            db.execute("INSERT INTO workspace_executions VALUES ('e','card','t','s',1,1,'now')", [])?;
            db.execute("UPDATE runtime_tasks SET state='RECOVERING',blocker='automatic_continuation_pending',revision=1 WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "NATIVE_TASK_ADOPTED", json!({"execution_host":"rust"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='h'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','pending',NULL,NULL)", [])?;
            let waiting = |db: &rusqlite::Connection| lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING", json!({"node":"n","holder_task":"h","paths":["a.rs"]}));
            waiting(db)?;
            let read = |db: &rusqlite::Connection| super::task(db, "p", base, "card").map(|v| v.unwrap());
            assert!(read(db)?.warnings.iter().any(|w| w == "waiting_for_files"));
            assert!(super::read_orchestration_waits(db, "t", 1)?.iter().any(|w| w.reason == "file_scope"));
            lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAIT_ENDED", json!({}))?;
            assert!(!read(db)?.warnings.iter().any(|w| w == "waiting_for_files"));
            assert!(!super::read_orchestration_waits(db, "t", 1)?.iter().any(|w| w.reason == "file_scope"));
            waiting(db)?;
            assert!(read(db)?.warnings.iter().any(|w| w == "waiting_for_files"));
            db.execute("UPDATE runtime_tasks SET blocker='turn_interrupted' WHERE task_id='t'", [])?;
            assert!(!read(db)?.warnings.iter().any(|w| w == "waiting_for_files"));
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A step queued behind another unfinished task's files reads as waiting for that
    /// task by name, until the holder finishes or this task claims a step.
    #[test]
    fn a_step_queued_behind_another_tasks_files_names_the_holder() {
        let root = std::env::temp_dir().join(format!("files-wait-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        let machine = lifecycle::TaskMachine::new(&store);
        machine.create("t", "g", "o").unwrap();
        machine
            .create("h", "Format all tests\nwith the new style", "o")
            .unwrap();
        let base = root.to_string_lossy().into_owned();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
                lifecycle::event_tx(db, "t", "ASSIGNMENT_CREATED", json!({}))?;
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_WRITE_CONFLICT_WAITING",
                    json!({"node":"reset","holder_task":"h","paths":[format!("{base}/test/a.js")]}),
                )?;
                let fallback = super::files_wait(db, "p", "t", &base)?.unwrap();
                assert_eq!(
                    fallback.0,
                    "Waiting for the task “Format all tests” to release test/a.js",
                );
                assert!(fallback.1.is_none());
                db.execute("INSERT INTO task_language VALUES ('t','ru')", [])?;
                assert_eq!(
                    super::files_wait(db, "p", "t", &base)?.unwrap().0,
                    "Ожидаем, пока задача «Format all tests» освободит test/a.js",
                );
                db.execute("UPDATE task_language SET language='en' WHERE task_id='t'", [])?;
                db.execute(
                    "INSERT INTO workspace_projects VALUES ('p',?1,'owner','now',1)",
                    [&base],
                )?;
                db.execute(
                    "INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                     VALUES ('holder-card','p','Description differs from title','holder-run','now')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO workspace_executions VALUES ('holder-run','holder-card','h','s',1,1,'now')",
                    [],
                )?;
                let (message, context, _) = super::files_wait(db, "p", "t", &base)?.unwrap();
                assert_eq!(
                    message,
                    "Waiting for the task “Description differs from title” to release test/a.js",
                );
                assert_eq!(
                    context,
                    Some(super::FilesWait {
                        holder_task_id: "holder-card".into(),
                        release_target: "test/a.js".into(),
                        paths: vec!["test/a.js".into()],
                    }),
                );
                assert!(super::files_wait(db, "other", "t", &base)?.unwrap().1.is_none());
                for (paths, english, russian) in [
                    (
                        ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"].as_slice(),
                        "a.rs, b.rs, c.rs and 2 more",
                        "a.rs, b.rs, c.rs и ещё 2",
                    ),
                    (&[], "the files this step needs", "файлы, нужные на этом шаге"),
                ] {
                    lifecycle::event_tx(
                        db,
                        "t",
                        "NATIVE_WRITE_CONFLICT_WAITING",
                        json!({"node":"reset","holder_task":"h","paths":paths}),
                    )?;
                    for (language, expected_message) in [
                        (
                            "ru",
                            format!("Ожидаем, пока задача «Description differs from title» освободит {russian}"),
                        ),
                        (
                            "en",
                            format!("Waiting for the task “Description differs from title” to release {english}"),
                        ),
                    ] {
                        db.execute("UPDATE task_language SET language=?1 WHERE task_id='t'", [language])?;
                        let (message, context, _) = super::files_wait(db, "p", "t", &base)?.unwrap();
                        assert_eq!(message, expected_message);
                        assert_eq!(context.unwrap().release_target, english);
                    }
                }
                // A newer notice replaces the older writer, even if the new
                // owner lease has already expired and the old task is live.
                lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING",
                    json!({"node":"reset","reason":"owner_file_lease_held","paths":["a.rs"]}))?;
                assert_eq!(super::files_wait(db, "p", "t", &base)?, None);
                lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING",
                    json!({"node":"reset","holder_task":"h","paths":["a.rs"]}))?;
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='h'",
                    [],
                )?;
                assert_eq!(super::files_wait(db, "p", "t", &base)?, None);
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='h'",
                    [],
                )?;
                lifecycle::event_tx(db, "t", "ASSIGNMENT_CREATED", json!({}))?;
                assert_eq!(super::files_wait(db, "p", "t", &base)?, None);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_sprint_plan_review_does_not_project_a_stale_writer_wait() {
        let root = std::env::temp_dir().join(format!("plan-review-wait-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        let machine = lifecycle::TaskMachine::new(&store);
        machine.create("t", "Plan", "o").unwrap();
        machine.create("h", "Write docs", "o").unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='t'", [])?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='h'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_plan_review_1','worker-code-reviewer','Review','[]','[\"**\"]','review','pending',NULL,NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('h',1,'write','worker-backend-dev','Write','[]','[\"docs/\"]','execution','running','writer',NULL)", [])?;
            lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING",
                json!({"node":"review","holder_task":"h","paths":[root]}))?;
            assert_eq!(super::files_wait(db, "p", "t", root.to_str().unwrap())?, None);

            // A change review also ignores the wait while the writer's scope is disjoint.
            db.execute("UPDATE runtime_nodes SET node_id='_review_1' WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"src/lib.rs"}))?;
            assert_eq!(super::files_wait(db, "p", "t", root.to_str().unwrap())?, None);

            // Once the review includes a file in that scope, the live wait is visible.
            lifecycle::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"docs/guide.md"}))?;
            let (message, _, warning) = super::files_wait(db, "p", "t", root.to_str().unwrap())?.unwrap();
            assert_eq!(warning, "review_checkout_wait");
            assert!(message.contains("docs/guide.md"), "{message}");
            // Returning to execution without a review-entry conflict clears the
            // displayed whole-folder wait even before the next driver poll.
            db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
            assert_eq!(super::files_wait(db, "p", "t", root.to_str().unwrap())?, None);

            db.execute("UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'", [])?;
            let verification = crate::scheduler::policy::write_conflict(db, "t")?.unwrap();
            lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING", verification)?;
            let (message, _, warning) = super::files_wait(db, "p", "t", root.to_str().unwrap())?.unwrap();
            assert_eq!(warning, "verification_checkout_wait");
            assert!(message.contains("shared project folder"), "{message}");
            lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAIT_ENDED", json!({}))?;
            assert_eq!(super::files_wait(db, "p", "t", root.to_str().unwrap())?, None);

            // A plan can also name an ordinary execution node "review".
            db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'review','worker-backend-dev','Edit','[]',json_array('docs/guide.md'),'execution','pending',NULL,NULL)", [])?;
            let execution = crate::scheduler::policy::write_conflict(db, "t")?.unwrap();
            lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING", execution)?;
            let (_, _, warning) = super::files_wait(db, "p", "t", root.to_str().unwrap())?.unwrap();
            assert_eq!(warning, "waiting_for_files");
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_owner_file_wait_is_named_only_while_the_lease_is_live() {
        use crate::store::owner_file_leases as leases;
        let root = std::env::temp_dir().join(format!("owner-file-wait-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        lifecycle::TaskMachine::new(&store)
            .create("t", "g", "o")
            .unwrap();
        let checkout = leases::Checkout::identify(&root).unwrap();
        let path = leases::RelativePath::new("file.txt").unwrap();
        let epoch = leases::EditorEpoch::new();
        let editor = leases::Editor {
            epoch: &epoch,
            session: "fixture-owner",
        };
        store.write(|db| {
            leases::activate_editor_tx(db, &epoch)?;
            let token = leases::acquire_tx(db, editor, &checkout, &path)?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'write','worker-backend-dev','Write','[]','[\"file.txt\"]','execution','pending',NULL,NULL)", [])?;
            lifecycle::event_tx(db, "t", "NATIVE_WRITE_CONFLICT_WAITING",
                json!({"node":"write","reason":"owner_file_lease_held","paths":["file.txt"]}))?;
            let root = root.to_str().unwrap();
            let wait = super::files_wait(db, "p", "t", root)?.unwrap();
            assert_eq!(wait.0, "Waiting for you to finish editing file.txt in Code");
            assert!(wait.1.is_none());
            db.execute("INSERT INTO task_language VALUES ('t','ru')", [])?;
            assert_eq!(
                super::files_wait(db, "p", "t", root)?.unwrap().0,
                "Ожидаем, пока вы закончите редактировать file.txt в Code",
            );
            leases::release_tx(db, editor, &checkout, &path, token.expose())?;
            assert_eq!(super::files_wait(db, "p", "t", root)?, None);
            leases::acquire_tx(db, editor, &checkout, &path)?;
            db.execute("UPDATE code_owner_file_leases SET expires_at=0", [])?;
            assert_eq!(super::files_wait(db, "p", "t", root)?, None);
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A claimed worker waiting for an engine connection slot reads as waiting only
    /// while its latest wait is open, its claim is current and the stage is active;
    /// a later wait of the same claim is visible again.
    #[test]
    fn a_worker_waiting_for_an_engine_slot_is_visible_only_while_its_wait_is_open() {
        let root = std::env::temp_dir().join(format!("capacity-wait-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        lifecycle::TaskMachine::new(&store)
            .create("t", "g", "o")
            .unwrap();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','running','a1',NULL)", [])?;
                let wait = |db: &rusqlite::Connection| super::worker_capacity_wait(db, "t");
                assert!(!wait(db)?);
                let event = |db: &rusqlite::Connection, kind: &str, assignment: &str| {
                    lifecycle::event_tx(db, "t", kind, json!({"assignment_ref":assignment}))
                };
                event(db, "NATIVE_WORKER_CAPACITY_WAITING", "a1")?;
                assert!(wait(db)?);
                // Another claim's end does not close this one.
                event(db, "NATIVE_WORKER_CAPACITY_WAIT_ENDED", "a0")?;
                assert!(wait(db)?);
                db.execute("UPDATE runtime_tasks SET state='PAUSED'", [])?;
                assert!(!wait(db)?);
                db.execute("UPDATE runtime_tasks SET state='EXECUTING'", [])?;
                event(db, "NATIVE_WORKER_CAPACITY_WAIT_ENDED", "a1")?;
                assert!(!wait(db)?);
                event(db, "NATIVE_WORKER_CAPACITY_WAITING", "a1")?;
                assert!(wait(db)?);
                // A replaced claim (new assignment) no longer reads as waiting.
                db.execute("UPDATE runtime_nodes SET assignment_ref='a2'", [])?;
                assert!(!wait(db)?);
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod fallback_route_tests {
    use super::*;

    #[test]
    fn the_effective_route_after_a_fallback_replaces_the_stale_choice_until_the_owner_chooses_again(
    ) {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id TEXT,type TEXT,payload_json TEXT);").unwrap();
        let add = |kind: &str, payload: Value| {
            db.execute(
                "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t',?,?)",
                [kind, &payload.to_string()],
            )
            .unwrap();
        };
        add(
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"model":"xr_removed","effort":"high"}}),
        );
        assert_eq!(fallback_route(&db, "t").unwrap(), None);
        add(
            "NATIVE_ROUTE_FALLBACK",
            json!({"to":{"model":"Opus","parameters":{"thought_level":"high"}}}),
        );
        let label = fallback_route(&db, "t").unwrap().unwrap();
        assert_eq!(
            (label.model.as_str(), label.effort.as_str()),
            ("Opus", "High")
        );
        add(
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"model":"xr_new","effort":"low"}}),
        );
        assert_eq!(fallback_route(&db, "t").unwrap(), None);
    }
}

#[cfg(test)]
mod orchestration_wait_tests {
    use super::*;

    #[test]
    fn assignment_waits_keep_node_scope_and_external_recheck_after_restart() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT,type TEXT,payload_json TEXT,actor TEXT,created_at TEXT DEFAULT '2000-01-01T00:00:00+00:00');
             CREATE TABLE assignment_worktrees(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,owner_epoch INTEGER,state TEXT,plan_json TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT,idempotency_key TEXT,channel_id TEXT);
             CREATE TABLE runtime_nodes(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,status TEXT,stage TEXT,scope_json TEXT,result_json TEXT,dependencies_json TEXT DEFAULT '[]');
             CREATE TABLE runtime_tasks(task_id TEXT,revision INTEGER,state TEXT);
             CREATE TABLE task_owners(task_id TEXT,epoch INTEGER);
             CREATE TABLE task_stopped(task_id TEXT);
             CREATE TABLE pending_questions(id TEXT,task_id TEXT,assignment_ref TEXT,dedup_key TEXT,status TEXT);
             CREATE TABLE runtime_requests(task_id TEXT,actor TEXT,request_key TEXT,operation TEXT,result_json TEXT);
             INSERT INTO runtime_tasks VALUES ('t',2,'EXECUTING');
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status,dependencies_json) VALUES ('t',2,'a','asg-a','running','[]');
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status,dependencies_json) VALUES ('t',2,'b','asg-b','running','[]');
             INSERT INTO runtime_events(task_id,type,payload_json) VALUES
               ('t','PLAN_ACCEPTED','{\"revision\":2}'),
               ('t','NATIVE_WORKER_CAPACITY_WAITING','{\"node\":\"a\",\"assignment_ref\":\"asg-a\"}'),
               ('t','EXTERNAL_WAIT_STARTED','{\"id\":\"ew-1\",\"node\":\"b\",\"revision\":2,\"next_check_at\":4102444800}');",
        ).unwrap();
        let waits = read_orchestration_waits(&db, "t", 2).unwrap();
        assert_eq!(waits.len(), 2);
        assert_eq!(waits[0].node.as_deref(), Some("a"));
        assert_eq!(waits[0].resume_when, "engine_slot_released");
        assert_eq!(waits[1].node.as_deref(), Some("b"));
        assert_eq!(waits[1].resume_when, "external_recheck");
        assert!(waits[1]
            .recheck_at
            .as_deref()
            .is_some_and(|at| at.starts_with("2100-01-01")));
    }

    #[test]
    fn host_memory_admission_waits_match_the_current_owner_and_assignment() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT,type TEXT,payload_json TEXT,actor TEXT,created_at TEXT DEFAULT '2000-01-01T00:00:00+00:00');
             CREATE TABLE assignment_worktrees(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,owner_epoch INTEGER,state TEXT,plan_json TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT,idempotency_key TEXT,channel_id TEXT);
             CREATE TABLE runtime_nodes(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,status TEXT,stage TEXT,scope_json TEXT,result_json TEXT);
             CREATE TABLE runtime_tasks(task_id TEXT,revision INTEGER,state TEXT);
             CREATE TABLE task_owners(task_id TEXT,epoch INTEGER);
             CREATE TABLE task_stopped(task_id TEXT);
             INSERT INTO runtime_tasks VALUES ('t',2,'EXECUTING');
             INSERT INTO task_owners VALUES ('t',7);
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status) VALUES ('t',2,'compile','a','running');
             INSERT INTO runtime_events(task_id,type,payload_json) VALUES
              ('t','NATIVE_RESOURCE_WAITING','{\"wait_id\":\"w\",\"revision\":2,\"owner_epoch\":7,\"assignment_ref\":\"a\",\"reason\":\"memory_critical\"}'),
              ('t','NATIVE_RESOURCE_WAITING','{\"wait_id\":\"other\",\"revision\":2,\"owner_epoch\":6,\"assignment_ref\":null,\"reason\":\"memory_headroom\"}');",
        ).unwrap();
        assert_eq!(
            resource_waits(&db, "t").unwrap(),
            [(
                Some("compile".into()),
                Some("a".into()),
                "memory_critical".into(),
                None,
            )]
        );
        let detail = "Memory at destination cgroup: 900.0 MiB available, 1536.0 MiB reserve";
        let wait = serde_json::json!({"wait_id":"measured","revision":2,"owner_epoch":7,
            "assignment_ref":"a","reason":"memory_reserve","detail":detail});
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_RESOURCE_WAITING',?)",
            [wait.to_string()],
        ).unwrap();
        let waits = resource_waits(&db, "t").unwrap();
        assert_eq!(waits[0].2, "memory_reserve");
        assert_eq!(waits[0].3.as_deref(), Some(detail));
        db.execute(
            "DELETE FROM runtime_events WHERE json_extract(payload_json,'$.wait_id')='measured'",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO task_stopped VALUES ('t')", [])
            .unwrap();
        assert!(resource_waits(&db, "t").unwrap().is_empty());
        db.execute("DELETE FROM task_stopped", []).unwrap();
        db.execute("UPDATE runtime_nodes SET assignment_ref='replacement'", [])
            .unwrap();
        assert!(resource_waits(&db, "t").unwrap().is_empty());
        db.execute("UPDATE runtime_nodes SET assignment_ref='a'", [])
            .unwrap();
        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_RESOURCE_WAIT_ENDED','{\"wait_id\":\"w\"}')", []).unwrap();
        assert!(resource_waits(&db, "t").unwrap().is_empty());
        // A wait that opened a moment ago is not shown yet; once it has lasted two seconds and is still open, it is.
        let fresh = serde_json::json!({"wait_id":"fresh","revision":2,"owner_epoch":7,
            "assignment_ref":"a","reason":"command_launch_cycle"});
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json,created_at) VALUES ('t','NATIVE_RESOURCE_WAITING',?,strftime('%Y-%m-%dT%H:%M:%f+00:00','now'))",
            [fresh.to_string()],
        ).unwrap();
        assert!(resource_waits(&db, "t").unwrap().is_empty());
        db.execute(
            "UPDATE runtime_events SET created_at=strftime('%Y-%m-%dT%H:%M:%f+00:00','now','-3 seconds') WHERE json_extract(payload_json,'$.wait_id')='fresh'",
            [],
        ).unwrap();
        assert_eq!(
            resource_waits(&db, "t").unwrap()[0].2,
            "command_launch_cycle"
        );
        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_RESOURCE_WAIT_ENDED','{\"wait_id\":\"fresh\"}')", []).unwrap();
        assert!(resource_waits(&db, "t").unwrap().is_empty());
        // A start waiting out the package upgrade hold is shown like any other open wait.
        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_RESOURCE_WAITING','{\"wait_id\":\"hold\",\"revision\":2,\"owner_epoch\":7,\"assignment_ref\":\"a\",\"reason\":\"service_upgrade_hold\"}')", []).unwrap();
        assert_eq!(
            resource_waits(&db, "t").unwrap()[0].2,
            "service_upgrade_hold"
        );
        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_RESOURCE_WAIT_ENDED','{\"wait_id\":\"hold\"}')", []).unwrap();
        assert!(resource_waits(&db, "t").unwrap().is_empty());
    }

    /// The board and the task pages now carry the waits of every listed task. A task still planning (plan
    /// revision 0) with an open owner question must list none: its revision would be 0, which the wire schema
    /// refuses, and one refused task fails the read of the whole board.
    #[test]
    fn a_task_before_its_first_plan_revision_lists_no_waits() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT,type TEXT,payload_json TEXT,actor TEXT,created_at TEXT DEFAULT '2000-01-01T00:00:00+00:00');
             CREATE TABLE assignment_worktrees(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,owner_epoch INTEGER,state TEXT,plan_json TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT,idempotency_key TEXT,channel_id TEXT);
             CREATE TABLE runtime_nodes(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,status TEXT,stage TEXT,scope_json TEXT,result_json TEXT,dependencies_json TEXT DEFAULT '[]');
             CREATE TABLE runtime_tasks(task_id TEXT,revision INTEGER,state TEXT);
             CREATE TABLE task_owners(task_id TEXT,epoch INTEGER);
             CREATE TABLE task_stopped(task_id TEXT);
             CREATE TABLE pending_questions(id TEXT,task_id TEXT,assignment_ref TEXT,dedup_key TEXT,status TEXT);
             CREATE TABLE runtime_requests(task_id TEXT,actor TEXT,request_key TEXT,operation TEXT,result_json TEXT);
             INSERT INTO runtime_tasks VALUES ('t',0,'PLANNING');
             INSERT INTO pending_questions VALUES ('q','t',NULL,'k','open');",
        ).unwrap();
        assert!(read_orchestration_waits(&db, "t", 0).unwrap().is_empty());
        // The same question after the first plan revision is an ordinary owner wait.
        db.execute("UPDATE runtime_tasks SET revision=1 WHERE task_id='t'", [])
            .unwrap();
        let waits = read_orchestration_waits(&db, "t", 1).unwrap();
        assert_eq!(waits.len(), 1);
        assert_eq!(
            (waits[0].reason.as_str(), waits[0].next_actor.as_str()),
            ("owner_question", "owner")
        );
    }

    #[test]
    fn unscheduled_waits_have_no_recheck_time_and_disappear_when_resolved() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT,type TEXT,payload_json TEXT,actor TEXT,created_at TEXT DEFAULT '2000-01-01T00:00:00+00:00');
             CREATE TABLE assignment_worktrees(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,owner_epoch INTEGER,state TEXT,plan_json TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT,idempotency_key TEXT,channel_id TEXT);
             CREATE TABLE runtime_nodes(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,status TEXT,stage TEXT,scope_json TEXT,result_json TEXT,dependencies_json TEXT DEFAULT '[]');
             CREATE TABLE runtime_tasks(task_id TEXT,revision INTEGER,state TEXT);
             CREATE TABLE task_owners(task_id TEXT,epoch INTEGER);
             CREATE TABLE task_stopped(task_id TEXT);
             CREATE TABLE pending_questions(id TEXT,task_id TEXT,assignment_ref TEXT,dedup_key TEXT,status TEXT);
             CREATE TABLE runtime_requests(task_id TEXT,actor TEXT,request_key TEXT,operation TEXT,result_json TEXT);
             INSERT INTO runtime_tasks VALUES ('t',2,'EXECUTING');
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status,dependencies_json) VALUES ('t',2,'a','asg-a','running','[]');
             INSERT INTO runtime_events(task_id,type,payload_json) VALUES
               ('t','NATIVE_WORKER_CAPACITY_WAITING','{\"node\":\"a\",\"assignment_ref\":\"asg-a\"}');",
        ).unwrap();
        // A fresh read of the same rows is what a restarted service performs.
        for _ in 0..2 {
            let waits = read_orchestration_waits(&db, "t", 2).unwrap();
            assert_eq!(waits.len(), 1);
            assert_eq!(waits[0].reason, "engine_capacity");
            assert_eq!(waits[0].resume_when, "engine_slot_released");
            assert!(
                waits[0].recheck_at.is_none(),
                "no next-check time unless one is scheduled"
            );
        }
        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','NATIVE_WORKER_CAPACITY_WAIT_ENDED','{\"assignment_ref\":\"asg-a\"}')", []).unwrap();
        assert!(read_orchestration_waits(&db, "t", 2).unwrap().is_empty());
    }

    /// Waits are rebuilt from durable rows only. Close the store file and open it
    /// again (a real service restart, not a second read of one connection): the
    /// same branches are listed, and each one disappears only when its own
    /// durable end event is written.
    #[test]
    fn waits_are_rebuilt_from_a_reopened_store_file() {
        use crate::{lifecycle, OpenMode, ProjectKey, Store, StoreChannel};
        let root = std::env::temp_dir().join(format!("wait-restart-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let summary = |store: &Store| -> Vec<(String, String, String, bool)> {
            store
                .read(|db| {
                    Ok(read_orchestration_waits(db, "t", 1)?
                        .into_iter()
                        .map(|w| {
                            (
                                w.node.clone().unwrap_or_default(),
                                w.reason.clone(),
                                w.resume_when.clone(),
                                w.recheck_at.is_some(),
                            )
                        })
                        .collect())
                })
                .unwrap()
        };
        // The exact wire rows the Workspace UI receives. The UI test
        // (`orchestration-owner-view.test.tsx`) renders these same fixture rows as its
        // post-restart snapshot, so both sides are bound to one artifact.
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../tests/fixtures/orchestration-waits-after-restart.json"
        ))
        .unwrap();
        let wire = |store: &Store| -> serde_json::Value {
            store
                .read(|db| Ok(serde_json::to_value(read_orchestration_waits(db, "t", 1)?).unwrap()))
                .unwrap()
        };
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        lifecycle::TaskMachine::new(&store)
            .create("t", "g", "o")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            // A failed (handoff), B waits for A, C runs independently, D waits for an engine slot.
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'a','worker-explorer','A','[]','[\"a.txt\"]','execution','failed','asg-a',NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'b','worker-general','B','[\"a\"]','[\"b.txt\"]','execution','pending',NULL,NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'c','worker-general','C','[]','[\"c.txt\"]','execution','running','asg-c',NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'d','worker-general','D','[]','[\"d.txt\"]','execution','running','asg-d',NULL)", [])?;
            lifecycle::event_tx(db, "t", "HANDOFF_COORDINATOR_REQUIRED", json!({"revision":1,"node":"a","assignment_ref":"asg-a"}))?;
            lifecycle::event_tx(db, "t", "NATIVE_WORKER_CAPACITY_WAITING", json!({"node":"d","assignment_ref":"asg-d"}))?;
            Ok(())
        }).unwrap();
        let live = summary(&store);
        assert!(
            live.iter()
                .any(|w| w.0 == "a" && w.1 == "handoff" && w.2 == "coordinator_handoff"),
            "{live:?}"
        );
        assert!(
            live.iter().any(|w| w.0 == "b" && w.1 == "dependency:a"),
            "{live:?}"
        );
        assert!(
            live.iter()
                .any(|w| w.0 == "d" && w.1 == "engine_capacity" && !w.3),
            "{live:?}"
        );
        assert!(
            !live.iter().any(|w| w.0 == "c"),
            "the independent running node is never a wait: {live:?}"
        );
        drop(store);
        let reopened = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        assert_eq!(
            summary(&reopened),
            live,
            "a restart must not change or lose any wait"
        );
        assert_eq!(
            wire(&reopened),
            fixture["reopened"],
            "wire rows after the restart: {}",
            wire(&reopened)
        );
        // Each end event is durable: reopen again and the wait stays gone.
        reopened
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_WORKER_CAPACITY_WAIT_ENDED",
                    json!({"assignment_ref":"asg-d"}),
                )?;
                lifecycle::event_tx(
                    db,
                    "t",
                    "HANDOFF_COORDINATOR_FALLBACK",
                    json!({"revision":1,"node":"a","assignment_ref":"asg-a"}),
                )?;
                Ok(())
            })
            .unwrap();
        drop(reopened);
        let again = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let after = summary(&again);
        assert!(
            !after
                .iter()
                .any(|w| w.1 == "handoff" || w.1 == "engine_capacity"),
            "{after:?}"
        );
        assert!(
            after.iter().any(|w| w.0 == "b" && w.1 == "dependency:a"),
            "{after:?}"
        );
        assert_eq!(
            wire(&again),
            fixture["afterEnds"],
            "wire rows after the end events: {}",
            wire(&again)
        );
        again
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        drop(again);
        let last = Store::open(key, OpenMode::Initialize).unwrap();
        assert!(summary(&last).is_empty());
        drop(last);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn dependency_and_handoff_waits_name_blocked_branches_but_omit_ready_sibling() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY AUTOINCREMENT,task_id TEXT,type TEXT,payload_json TEXT,actor TEXT,created_at TEXT DEFAULT '2000-01-01T00:00:00+00:00');
             CREATE TABLE assignment_worktrees(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,owner_epoch INTEGER,state TEXT,plan_json TEXT);
             CREATE TABLE delegation_provisioning(task_id TEXT,idempotency_key TEXT,channel_id TEXT);
             CREATE TABLE runtime_nodes(task_id TEXT,revision INTEGER,node_id TEXT,assignment_ref TEXT,status TEXT,stage TEXT,scope_json TEXT,result_json TEXT,dependencies_json TEXT);
             CREATE TABLE runtime_tasks(task_id TEXT,revision INTEGER,state TEXT);
             CREATE TABLE task_owners(task_id TEXT,epoch INTEGER);
             CREATE TABLE task_stopped(task_id TEXT);
             CREATE TABLE pending_questions(id TEXT,task_id TEXT,assignment_ref TEXT,dedup_key TEXT,status TEXT);
             CREATE TABLE runtime_requests(task_id TEXT,actor TEXT,request_key TEXT,operation TEXT,result_json TEXT);
             INSERT INTO runtime_tasks VALUES ('t',3,'EXECUTING');
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status,dependencies_json) VALUES ('t',3,'a','asg-a','failed','[]');
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status,dependencies_json) VALUES ('t',3,'b',NULL,'pending','[\"a\"]');
             INSERT INTO runtime_nodes(task_id,revision,node_id,assignment_ref,status,dependencies_json) VALUES ('t',3,'c','asg-c','running','[]');
             INSERT INTO runtime_events(task_id,type,payload_json) VALUES
               ('t','HANDOFF_COORDINATOR_REQUIRED','{\"revision\":3,\"node\":\"a\",\"assignment_ref\":\"asg-a\"}');",
        ).unwrap();
        let waits = read_orchestration_waits(&db, "t", 3).unwrap();
        assert!(waits
            .iter()
            .any(|w| w.node.as_deref() == Some("a") && w.reason == "handoff"));
        assert!(waits
            .iter()
            .any(|w| w.node.as_deref() == Some("b") && w.reason == "dependency:a"));
        assert!(!waits.iter().any(|w| w.node.as_deref() == Some("c")));

        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','ASSIGNMENT_RETRIED','{\"revision\":3,\"node\":\"a\"}')", []).unwrap();
        let waits = read_orchestration_waits(&db, "t", 3).unwrap();
        assert!(!waits.iter().any(|w| w.reason == "handoff"));
        assert!(waits.iter().any(|w| w.reason == "dependency:a"));

        // A bounded coordinator fallback also settles only the handoff branch;
        // unrelated graph waits remain truthful until their predecessor settles.
        db.execute(
            "UPDATE runtime_nodes SET status='failed', assignment_ref='asg-a' WHERE node_id='a'",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES ('t','HANDOFF_COORDINATOR_REQUIRED','{\"revision\":3,\"node\":\"a\",\"assignment_ref\":\"asg-a\"}'), ('t','HANDOFF_COORDINATOR_FALLBACK','{\"revision\":3,\"node\":\"a\",\"assignment_ref\":\"asg-a\"}')", []).unwrap();
        let waits = read_orchestration_waits(&db, "t", 3).unwrap();
        assert!(!waits.iter().any(|w| w.reason == "handoff"));
        assert!(waits.iter().any(|w| w.reason == "dependency:a"));

        // Settlement clears every branch, including a dependency that never
        // became runnable.  This protects restart/replay from stale waits.
        db.execute(
            "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'",
            [],
        )
        .unwrap();
        assert!(read_orchestration_waits(&db, "t", 3).unwrap().is_empty());
    }
}
