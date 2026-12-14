//! Reuse an accepted execution report as input to a fresh review after a failed worker.
use crate::CoreResult;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const KEY: &str = "_retained_execution";

pub(super) struct Retained {
    pub result: String,
    pub source: Value,
}

pub(super) fn select(
    db: &Connection,
    task: &str,
    revision: i64,
    previous: &Value,
    next: &Value,
) -> CoreResult<BTreeMap<String, Retained>> {
    let mut retained = BTreeMap::new();
    // Runtime-owned output handoff and outcome actions bind the current assignment.
    // A report reused for ordinary repair must not stand in for that authority.
    if crate::deliverables::runtime_contract(db, task)?.is_some()
        || [next, previous].into_iter().any(|plan| {
            plan["private_handoff_review"].is_object()
                || plan["outcomes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|outcome| outcome["ready_action"].is_object())
        })
        || previous[super::CARRIED] != next[super::CARRIED]
    {
        return Ok(retained);
    }
    let eligible: bool = db.query_row(
        "WITH boundary AS (
           SELECT id,type,payload_json FROM runtime_events
           WHERE task_id=?1 AND actor='runtime'
             AND type IN ('RETURNED_TO_COORDINATOR','PLAN_ACCEPTED','TASK_REOPENED',
               'USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED',
               'REPLAN_REQUEST_ACCEPTED','TASK_OWNER_REACQUIRED','OUTCOME_EVIDENCE_INVALIDATED')
           ORDER BY id DESC LIMIT 1
         )
         SELECT EXISTS(SELECT 1 FROM boundary b JOIN runtime_nodes n ON n.task_id=?1
            AND n.revision=?2 AND n.status='failed' AND n.stage='execution'
            AND n.assignment_ref=json_extract(b.payload_json,'$.handoff.assignment_ref')
          WHERE b.type='RETURNED_TO_COORDINATOR'
            AND json_extract(b.payload_json,'$.reason')='worker_failed'
            AND NOT EXISTS(SELECT 1 FROM runtime_events input WHERE input.task_id=?1
                AND input.id>coalesce((SELECT max(p.id) FROM runtime_events p WHERE p.task_id=?1
                    AND p.type='PLAN_ACCEPTED' AND json_extract(p.payload_json,'$.revision')=?2),0)
                AND input.type IN ('TASK_REOPENED','USER_STEERING','USER_ANSWER_RECEIVED',
                    'WORKER_USER_ANSWER_RECEIVED','TASK_OWNER_REACQUIRED','OUTCOME_EVIDENCE_INVALIDATED')))",
        (task, revision),
        |row| row.get(0),
    )?;
    if !eligible {
        return Ok(retained);
    }
    let Some(nodes) = next["tasks"].as_array() else {
        return Ok(retained);
    };
    let prior = super::plan_nodes(previous)?;
    for node in nodes.iter().filter(|node| prior.contains(node)) {
        let Some(id) = node["id"].as_str().filter(|id| !id.starts_with('_')) else {
            continue;
        };
        if let Some(result) = source(db, task, revision, previous, id)? {
            retained.insert(id.to_owned(), result);
        }
    }
    // Dynamic links live in worker waits, not the submitted graph. Look up
    // each consumer's original execution revision, even after several repairs.
    let waits = super::super::waits::projection_tx(db, task)?;
    let links = waits
        .iter()
        .filter(|wait| wait["kind"] == "dependency" && wait["decision"] == "linked")
        .filter_map(|wait| {
            let consumer = wait["node_id"].as_str()?;
            let source = &retained.get(consumer)?.source;
            (wait["revision"] == source["revision"]).then_some((consumer, wait))
        })
        .collect::<Vec<_>>();
    // Prune both kinds of edge to a fixed point. A producer with the same
    // node id but a different completion event cannot supply the old input.
    loop {
        let count = retained.len();
        for &(consumer, wait) in &links {
            let producer = wait["producer"].as_str().and_then(|id| retained.get(id));
            if producer.is_none_or(|p| p.source["event"] != wait["producer_result"]["event_id"]) {
                retained.remove(consumer);
            }
        }
        let ids = retained.keys().cloned().collect::<BTreeSet<_>>();
        for node in nodes {
            if let Some(id) = node["id"].as_str() {
                if node["dependencies"].as_array().is_none_or(|deps| {
                    deps.iter()
                        .any(|dep| dep.as_str().is_none_or(|dep| !ids.contains(dep)))
                }) {
                    retained.remove(id);
                }
            }
        }
        if retained.len() == count {
            break;
        }
    }
    Ok(retained)
}

fn source(
    db: &Connection,
    task: &str,
    revision: i64,
    previous: &Value,
    node: &str,
) -> CoreResult<Option<Retained>> {
    let inherited = &previous[KEY][node];
    let source_revision = inherited["revision"].as_i64().unwrap_or(revision);
    let mut query = db.prepare(
        "SELECT original.assignment_ref, p.attempt_id, event.id, original.result_json, original.revision
           FROM runtime_nodes current
           JOIN runtime_nodes original ON original.task_id=current.task_id
             AND original.revision=CASE WHEN current.assignment_ref IS NULL THEN ?4 ELSE ?2 END
             AND original.node_id=current.node_id
             AND original.stage='execution' AND original.status='completed'
             AND original.result_json=current.result_json
           JOIN delegation_provisioning p ON p.task_id=original.task_id
             AND p.idempotency_key=original.assignment_ref
           JOIN task_owners o ON o.task_id=p.task_id AND o.epoch=p.owner_epoch
           JOIN runtime_events event ON event.task_id=original.task_id AND event.actor='runtime'
             AND event.type='WORKER_COMPLETED'
             AND json_extract(event.payload_json,'$.assignment_ref')=original.assignment_ref
             AND json_extract(event.payload_json,'$.attempt_id')=p.attempt_id
             AND json_extract(event.payload_json,'$.result')=original.result_json
           JOIN reports r ON r.task_id=original.task_id AND r.kind='report'
             AND r.id=json_extract(original.result_json,'$.report_ref')
           JOIN editions edition ON edition.report_id=r.id
             AND edition.sequence=(SELECT max(sequence) FROM editions WHERE report_id=r.id)
             AND edition.digest=json_extract(original.result_json,'$.report_digest')
           WHERE current.task_id=?1 AND current.revision=?2 AND current.node_id=?3
             AND current.stage='execution' AND current.status='completed'
             AND (current.assignment_ref=original.assignment_ref
                  OR (current.assignment_ref IS NULL AND event.id=?5))
             AND json_extract(original.result_json,'$.objective_status')='complete'
             AND json_type(original.result_json,'$.checks')='array'
             AND json_array_length(original.result_json,'$.checks')=0
             AND NOT EXISTS(SELECT 1 FROM assignment_worktrees w WHERE w.task_id=original.task_id
                   AND w.assignment_ref=original.assignment_ref AND w.state!='integrated')
           LIMIT 2",
    )?;
    let rows = query
        .query_map(
            (
                task,
                revision,
                node,
                source_revision,
                inherited["event"].as_i64(),
            ),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let [(assignment, attempt, event, result, source_revision)] = rows.as_slice() else {
        return Ok(None);
    };
    Ok(Some(Retained {
        result: result.clone(),
        source: json!({"revision":source_revision,"assignment":assignment,
            "attempt":attempt,"event":event}),
    }))
}

pub(crate) struct RetainedDependency {
    pub assignment: String,
    pub report: String,
    pub digest: String,
    pub event: i64,
}

/// Retained results have no current worker channel or attempt. Only the exact
/// historical report event may satisfy an ordinary dependency.
pub(crate) fn retained_dependency(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<RetainedDependency>> {
    let Some(plan) = super::plan_in_force(db, task)? else {
        return Ok(None);
    };
    if plan[KEY][node].is_null() || super::super::domain::task_tx(db, task)?.1 != revision {
        return Ok(None);
    }
    let Some(retained) = source(db, task, revision, &plan, node)? else {
        return Ok(None);
    };
    if retained.source != plan[KEY][node] {
        return Ok(None);
    }
    let result: Value = serde_json::from_str(&retained.result)?;
    Ok(Some(RetainedDependency {
        assignment: serde_json::from_value(retained.source["assignment"].clone())?,
        report: serde_json::from_value(result["report_ref"].clone())?,
        digest: serde_json::from_value(result["report_digest"].clone())?,
        event: serde_json::from_value(retained.source["event"].clone())?,
    }))
}
