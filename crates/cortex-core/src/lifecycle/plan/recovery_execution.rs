//! Retain exact execution results across internal plan revisions for fresh review.
use crate::CoreResult;
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const KEY: &str = "_retained_execution";

pub(super) struct Retained {
    pub result: String,
    pub source: Value,
}

// Bind each completed node to its declared files at the execution/review
// boundary. The host already took this complete manifest, outside the writer.
// Only identity digests, never the listing, are added to the event stream.
fn scoped_inputs(
    db: &Connection,
    task: &str,
    manifest: &BTreeMap<String, String>,
) -> CoreResult<BTreeMap<String, String>> {
    let Some(plan) = super::plan_in_force(db, task)? else {
        return Ok(BTreeMap::new());
    };
    // A literal scope needs only its sorted prefix. Hash each scope once,
    // including the path lengths so renames cannot reuse identical bytes.
    use sha2::{Digest, Sha256};
    let mut digests = BTreeMap::new();
    let mut inputs = BTreeMap::new();
    for node in super::plan_nodes(&plan)? {
        let Some(id) = node["id"].as_str().filter(|id| !id.starts_with('_')) else {
            continue;
        };
        let mut combined = Sha256::new();
        for scope in node["scope"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let hash = digests.entry(scope).or_insert_with(|| {
                let prefix = if scope == "." {
                    ""
                } else {
                    scope.split(['*', '?']).next().unwrap_or("")
                };
                let mut digest = Sha256::new();
                // A nested checkout can be one manifest entry whose digest
                // covers all descendants. Bind any such ancestor as well.
                for (offset, _) in prefix.match_indices('/') {
                    let parent = &prefix[..offset];
                    if let Some(identity) = manifest.get(parent) {
                        digest.update((parent.len() as u64).to_be_bytes());
                        digest.update(parent.as_bytes());
                        digest.update((identity.len() as u64).to_be_bytes());
                        digest.update(identity.as_bytes());
                    }
                }
                for (path, identity) in manifest.range(prefix.to_owned()..) {
                    if !path.starts_with(prefix) {
                        break;
                    }
                    if crate::scheduler::policy::scope_covers(scope, path) {
                        digest.update((path.len() as u64).to_be_bytes());
                        digest.update(path.as_bytes());
                        digest.update((identity.len() as u64).to_be_bytes());
                        digest.update(identity.as_bytes());
                    }
                }
                digest.finalize()
            });
            combined.update(&*hash);
        }
        inputs.insert(id.to_owned(), format!("{:x}", combined.finalize()));
    }
    Ok(inputs)
}

pub fn record_execution_inputs_tx(
    db: &Transaction<'_>,
    task: &str,
    manifest: Option<&BTreeMap<String, String>>,
) -> CoreResult<()> {
    let (_, revision) = super::domain::task_tx(db, task)?;
    let inputs = manifest
        .map(|files| scoped_inputs(db, task, files))
        .transpose()?;
    // A later incomplete capture must supersede an earlier complete one.
    super::event_tx(
        db,
        task,
        "EXECUTION_SCOPE_OBSERVED",
        json!({"revision":revision,"inputs":inputs}),
    )?;
    Ok(())
}

pub fn reopened_execution(db: &Connection, task: &str) -> CoreResult<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT r.id FROM runtime_tasks t JOIN runtime_events r ON r.task_id=t.task_id
         WHERE t.task_id=?1 AND t.revision>0 AND t.state='PLANNING'
           AND r.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1
                     AND type='TASK_REOPENED' AND actor='runtime')
           AND t.revision=json_extract(r.payload_json,'$.revision')",
            [task],
            |row| row.get(0),
        )
        .optional()?)
}

/// A host observation belongs only to the submission that requested it.
/// None inside this record means a capped, metadata-only or incomplete walk.
pub struct ReopenedManifest {
    pub event: i64,
    pub files: Option<BTreeMap<String, String>>,
}

#[derive(Default)]
pub(super) struct Comparison {
    pub(super) changes: BTreeMap<String, Value>,
    pub(super) unknown: BTreeSet<String>,
    reopen: Option<i64>,
    observed: Option<i64>,
}

impl Comparison {
    pub(super) fn record(&self, db: &Transaction<'_>, task: &str, revision: i64) -> CoreResult<()> {
        if let Some(reopen) = self.reopen {
            let kind = if self.changes.is_empty() {
                "REOPENED_EXECUTION_INPUTS_COMPARED"
            } else {
                "REOPENED_EXECUTION_INPUTS_CHANGED"
            };
            super::event_tx(
                db,
                task,
                kind,
                json!({"revision":revision,"reopen_event":reopen,"observation_event":self.observed,
                    "changes":self.changes,"unknown":self.unknown}),
            )?;
        }
        Ok(())
    }
}

/// Recompute against the latest exact reopen before admission. A committed
/// hold or an older reopen cannot supply the evidence for this submission.
pub(super) fn compare(
    db: &Connection,
    task: &str,
    manifest: Option<&ReopenedManifest>,
) -> CoreResult<Comparison> {
    let reopen = reopened_execution(db, task)?;
    if manifest.is_some_and(|m| Some(m.event) != reopen) {
        return crate::error::refuse("active_plan_changed");
    }
    let Some(event) = reopen else {
        return Ok(Comparison::default());
    };
    let (_, revision) = super::domain::task_tx(db, task)?;
    let observation: Option<(i64, Option<String>)> = db
        .query_row(
            "SELECT id,json_extract(payload_json,'$.inputs') FROM runtime_events
         WHERE task_id=? AND type='EXECUTION_SCOPE_OBSERVED' AND actor='runtime'
           AND id<? AND json_extract(payload_json,'$.revision')=? ORDER BY id DESC LIMIT 1",
            (task, event, revision),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let mut result = Comparison {
        reopen,
        observed: observation.as_ref().map(|r| r.0),
        ..Default::default()
    };
    let prior: BTreeMap<String, String> = observation
        .and_then(|r| r.1)
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default();
    let current = manifest
        .and_then(|m| m.files.as_ref())
        .map(|files| scoped_inputs(db, task, files))
        .transpose()?
        .unwrap_or_default();
    if let Some(plan) = super::plan_in_force(db, task)? {
        for node in super::plan_nodes(&plan)? {
            let Some(id) = node["id"].as_str().filter(|id| !id.starts_with('_')) else {
                continue;
            };
            match (prior.get(id), current.get(id)) {
                (Some(before), Some(after)) if before == after => (),
                (Some(before), Some(after)) => {
                    result
                        .changes
                        .insert(id.to_owned(), json!({"previous":before,"current":after}));
                }
                _ => {
                    result.unknown.insert(id.to_owned());
                }
            }
        }
    }
    Ok(result)
}

const GATES: [&str; 2] = [super::CONSULTATION, super::super::diagnosis::NODE];

/// Consultation and diagnosis gate the dispatches in their own revision.
/// Compare the coordinator's graph without those edges, keeping canonical
/// roles and all ordinary dependencies. source() authenticates the gates.
fn execution_nodes(plan: &Value) -> CoreResult<Vec<Value>> {
    let mut nodes = super::plan_nodes(plan)?.to_vec();
    nodes.retain(|node| !node["id"].as_str().is_some_and(|id| GATES.contains(&id)));
    for node in &mut nodes {
        if let Some(deps) = node["dependencies"].as_array_mut() {
            deps.retain(|dep| !dep.as_str().is_some_and(|id| GATES.contains(&id)));
        }
    }
    Ok(nodes)
}

/// Keep the predecessor identity even for a failed or superseded execution.
/// Only unclaimed nodes can be described as changed or cancelled. A successor
/// with the same local id has its own (revision, id) identity and assignment.
pub(super) fn changes(
    db: &Connection,
    task: &str,
    revision: i64,
    previous: &Value,
    next: &Value,
    retained: &BTreeMap<String, Retained>,
    inputs: &Comparison,
) -> CoreResult<Value> {
    let locked = super::locked_execution_nodes(db, task, revision)?;
    let prior = execution_nodes(previous)?;
    let current = execution_nodes(next)?;
    let mut changed = Vec::new();
    let mut added = Vec::new();
    let mut cancelled = Vec::new();
    let mut continued = Vec::new();
    for node in &current {
        let Some(id) = node["id"].as_str().filter(|id| !id.starts_with('_')) else {
            continue;
        };
        let Some(old) = prior.iter().find(|old| old["id"] == id) else {
            added.push(id);
            continue;
        };
        if !locked.contains(id) {
            if old != node {
                changed.push(id);
            }
            continue;
        }
        if retained.contains_key(id) {
            continue;
        }
        let status: String = db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, id),
            |row| row.get(0),
        )?;
        let fields = [old, node]
            .into_iter()
            .filter_map(Value::as_object)
            .flat_map(|o| o.keys())
            .filter(|field| old.get(*field) != node.get(*field))
            .collect::<BTreeSet<_>>();
        let reason = if !fields.is_empty() {
            "assignment_changed"
        } else if status != "completed" {
            "unfinished_execution"
        } else if inputs.changes.contains_key(id) {
            "execution_inputs_changed"
        } else if source(db, task, revision, previous, id)?.is_none() {
            "execution_evidence_unbound"
        } else if requires_current_assignment(db, task, previous, next)? {
            "current_assignment_required"
        } else {
            "dependency_changed"
        };
        continued.push(json!({"node":id, "source_revision":revision,
            "source_status":status, "reason":reason, "changed_fields":fields}));
    }
    for old in &prior {
        if let Some(id) = old["id"].as_str() {
            if !id.starts_with('_')
                && !locked.contains(id)
                && !current.iter().any(|n| n["id"] == id)
            {
                cancelled.push(id);
            }
        }
    }
    Ok(json!({"added":added, "changed":changed, "cancelled":cancelled, "continued":continued}))
}

/// A repeated completed node needs a verified comparison or a changed
/// assignment. Omitted nodes with unknown inputs are never auto-restored.
pub(super) fn require_comparable(
    db: &Connection,
    task: &str,
    revision: i64,
    previous: &Value,
    next: &Value,
    inputs: &Comparison,
) -> CoreResult<()> {
    if inputs.unknown.is_empty() || requires_current_assignment(db, task, previous, next)? {
        return Ok(());
    }
    let prior = execution_nodes(previous)?;
    for node in super::plan_nodes(next)? {
        let Some(id) = node["id"]
            .as_str()
            .filter(|id| inputs.unknown.contains(*id))
        else {
            continue;
        };
        if prior.contains(node) && source(db, task, revision, previous, id)?.is_some() {
            return crate::error::refuse("reopened_execution_inputs_unavailable");
        }
    }
    Ok(())
}

/// A coordinator can submit just the remaining graph, including edges to
/// completed producers. Restore only proven completions, never an omitted
/// pending step. Final admission repeats selection on the normalized graph.
pub(super) fn restore(
    db: &Connection,
    task: &str,
    previous: &Value,
    next: &mut Value,
    inputs: &Comparison,
) -> CoreResult<()> {
    let Some(submitted) = next["tasks"].as_array() else {
        return Ok(());
    };
    if submitted.is_empty() || submitted.len() >= super::MAX_NODES {
        return Ok(());
    }
    let prior = execution_nodes(previous)?;
    let omitted = prior
        .iter()
        .filter(|old| {
            !submitted.iter().any(|n| n["id"] == old["id"])
                && old["delivers"].as_array().into_iter().flatten().all(|id| {
                    next["outcomes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|o| o["id"] == *id && o["deferred"].is_null())
                        && !next[super::CARRIED]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|o| o["id"] == *id)
                })
        })
        .collect::<Vec<_>>();
    if omitted.is_empty() {
        return Ok(());
    }
    let mut candidates = next.clone();
    let nodes = candidates["tasks"].as_array_mut().unwrap();
    for node in nodes.iter_mut() {
        if let Some(role) = node["role"].as_str().and_then(|r| super::role(r).ok()) {
            node["role"] = json!(role);
        }
    }
    nodes.extend(omitted.iter().copied().cloned());
    let revision = super::domain::task_tx(db, task)?.1;
    let retained = select(db, task, revision, previous, &candidates, inputs)?;
    let mut restored = omitted
        .into_iter()
        .filter(|node| {
            node["id"]
                .as_str()
                .is_some_and(|id| retained.contains_key(id))
        })
        .collect::<Vec<_>>();
    // At the graph limit, keep historical rows outside the runnable graph
    // unless the new work actually depends on them.
    if submitted.len() + restored.len() > super::MAX_NODES {
        let mut required = BTreeSet::new();
        loop {
            let count = required.len();
            for node in submitted.iter().chain(restored.iter().copied()) {
                if submitted.contains(node)
                    || node["id"].as_str().is_some_and(|id| required.contains(id))
                {
                    required.extend(
                        node["dependencies"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str),
                    );
                }
            }
            if count == required.len() {
                break;
            }
        }
        restored.retain(|node| node["id"].as_str().is_some_and(|id| required.contains(id)));
    }
    next["tasks"]
        .as_array_mut()
        .unwrap()
        .extend(restored.into_iter().cloned());
    Ok(())
}

fn requires_current_assignment(
    db: &Connection,
    task: &str,
    previous: &Value,
    next: &Value,
) -> CoreResult<bool> {
    Ok(previous["deliverable"] == super::ANSWER
        || next["deliverable"] == super::ANSWER
        || crate::deliverables::runtime_contract(db, task)?.is_some()
        || [next, previous].into_iter().any(|plan| {
            plan["private_handoff_review"].is_object()
                || plan["outcomes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|outcome| outcome["ready_action"].is_object())
        }))
}

pub(super) fn select(
    db: &Connection,
    task: &str,
    revision: i64,
    previous: &Value,
    next: &Value,
    inputs: &Comparison,
) -> CoreResult<BTreeMap<String, Retained>> {
    let mut retained = BTreeMap::new();
    // Runtime-owned output handoff and outcome actions bind the current assignment.
    // A report reused for ordinary repair must not stand in for that authority.
    if requires_current_assignment(db, task, previous, next)? {
        return Ok(retained);
    }
    let Some(nodes) = next["tasks"].as_array() else {
        return Ok(retained);
    };
    let prior = execution_nodes(previous)?;
    for node in nodes.iter().filter(|node| prior.contains(node)) {
        let Some(id) = node["id"].as_str().filter(|id| !id.starts_with('_')) else {
            continue;
        };
        if inputs.changes.contains_key(id) || inputs.unknown.contains(id) {
            continue;
        }
        if let Some(result) = source(db, task, revision, previous, id)? {
            retained.insert(id.to_owned(), result);
        }
    }
    if retained.is_empty() {
        return Ok(retained);
    }
    // Dynamic links live in worker waits, not the submitted graph. Look up
    // each consumer's original execution revision, even after several repairs.
    // Project only dependency identities. A long-running task can have many
    // unrelated waits, including large external-command transcripts.
    let mut statement = db.prepare(
        "WITH latest AS (
           SELECT max(id) AS id FROM runtime_events
           WHERE task_id=?1 AND type='WORKER_WAIT_CHANGED'
           GROUP BY json_extract(payload_json,'$.wait_id')
         )
         SELECT DISTINCT json_extract(e.payload_json,'$.node_id'),
                json_extract(e.payload_json,'$.producer'),
                json_extract(e.payload_json,'$.producer_result.event_id')
         FROM latest JOIN runtime_events e USING(id)
         JOIN json_each(?2) source ON source.key=json_extract(e.payload_json,'$.node_id')
           AND json_extract(source.value,'$.revision')=json_extract(e.payload_json,'$.revision')
         WHERE json_extract(e.payload_json,'$.kind')='dependency'
           AND json_extract(e.payload_json,'$.decision')='linked'",
    )?;
    let sources = retained
        .iter()
        .map(|(node, result)| (node, &result.source))
        .collect::<BTreeMap<_, _>>();
    let links = statement
        .query_map((task, serde_json::to_string(&sources)?), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    // Prune both kinds of edge to a fixed point. A producer with the same
    // node id but a different completion event cannot supply the old input.
    loop {
        let count = retained.len();
        for (consumer, producer, event) in &links {
            let producer = producer.as_ref().and_then(|id| retained.get(id));
            if producer.is_none_or(|p| p.source["event"].as_i64() != *event) {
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
        "SELECT original.assignment_ref, p.attempt_id, event.id, original.result_json, original.revision,
                original.dependencies_json
           FROM runtime_nodes current
           JOIN runtime_nodes original ON original.task_id=current.task_id
             AND original.revision=CASE WHEN current.assignment_ref IS NULL THEN ?4 ELSE ?2 END
             AND original.node_id=current.node_id
             AND original.stage='execution' AND original.status='completed'
             AND original.result_json=current.result_json
           JOIN delegation_provisioning p ON p.task_id=original.task_id
             AND p.idempotency_key=original.assignment_ref
           JOIN trusted_channels c ON c.task_id=p.task_id AND c.channel_id=p.channel_id
             AND c.role='worker' AND c.attempt_id=p.attempt_id AND c.owner_epoch=p.owner_epoch
             AND (c.assignment_id IS NULL OR c.assignment_id=original.assignment_ref)
           JOIN task_owners o ON o.task_id=p.task_id AND o.epoch>=p.owner_epoch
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
             AND NOT EXISTS(SELECT 1 FROM json_each(original.result_json,'$.checks') c
                   WHERE json_extract(c.value,'$.replacement_review.status')='pending')
             AND NOT EXISTS(SELECT 1 FROM runtime_events invalid
                   WHERE invalid.task_id=original.task_id AND invalid.actor='runtime'
                     AND invalid.type='OUTCOME_EVIDENCE_INVALIDATED'
                     AND json_extract(invalid.payload_json,'$.execution_event')=event.id)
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
                    row.get::<_, String>(5)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let [(assignment, attempt, event, result, source_revision, deps)] = rows.as_slice() else {
        return Ok(None);
    };
    // Both gates are direct dependencies of the worker when present. Verify
    // the original revision on every reuse, even after several later plans.
    if !GATES.contains(&node) {
        let deps: Vec<String> = serde_json::from_str(deps)?;
        for gate in GATES {
            if deps.iter().any(|dep| dep == gate)
                && source(db, task, *source_revision, &Value::Null, gate)?.is_none()
            {
                return Ok(None);
            }
        }
    }
    let source = json!({"revision":source_revision,"assignment":assignment,
        "attempt":attempt,"event":event});
    if *source_revision != revision && source != *inherited {
        return Ok(None);
    }
    Ok(Some(Retained {
        result: result.clone(),
        source,
    }))
}

pub(crate) struct RetainedDependency {
    pub assignment: String,
    pub report: String,
    pub digest: String,
    pub event: i64,
}

pub(in crate::lifecycle) fn original_assignment(
    db: &Connection,
    task: &str,
    revision: i64,
    plan: &Value,
    node: &str,
) -> CoreResult<Option<String>> {
    let binding = &plan[KEY][node];
    if binding.is_null() {
        return Ok(None);
    }
    let retained = source(db, task, revision, plan, node)?
        .filter(|retained| retained.source == *binding)
        .ok_or(crate::CoreError::Refused(
            "completion_retained_execution_unbound",
        ))?;
    Ok(Some(serde_json::from_value(
        retained.source["assignment"].clone(),
    )?))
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
