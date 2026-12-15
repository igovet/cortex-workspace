//! Independent review of a completed execution outcome while siblings can run.
use super::{
    completion::EvidenceSnapshot,
    domain, event_tx,
    outcome_readiness::{self, Spec},
};
use crate::{CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub const STAGE: &str = "outcome_review";
const QUEUED: &str = "OUTCOME_REVIEW_QUEUED";

pub fn paths(
    db: &Connection,
    task: &str,
    spec: &Spec,
    execution_event: i64,
) -> CoreResult<Option<Vec<String>>> {
    Ok(path_source(db, task, spec, execution_event)?.map(|(_, paths)| paths))
}

pub(super) fn settled_producer(
    db: &Connection,
    task: &str,
    assignment: &str,
    attempt: Option<&str>,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations r
              ON r.task_id=p.task_id AND r.attempt_id=p.attempt_id
         JOIN trusted_channels c ON c.task_id=p.task_id AND c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id
         WHERE p.task_id=?1 AND p.idempotency_key=?2 AND p.attempt_id=?3 AND p.status='terminated'
           AND r.assignment_ref=?2 AND r.state='released' AND r.release_observation='process_exited'
           AND c.assignment_id=?2 AND c.revoked_at IS NOT NULL AND c.owner_epoch=p.owner_epoch
           AND NOT EXISTS(SELECT 1 FROM attempt_process_registry q WHERE q.task_id=p.task_id
               AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)
           AND NOT EXISTS(SELECT 1 FROM assignment_worktrees w WHERE w.task_id=?1
               AND w.assignment_ref=?2 AND w.state!='integrated'))",
        (task, assignment, attempt), |row| row.get(0),
    )?)
}

fn path_source(
    db: &Connection,
    task: &str,
    spec: &Spec,
    execution_event: i64,
) -> CoreResult<Option<(i64, Vec<String>)>> {
    let Some((event, execution)) = outcome_readiness::execution(db, task, spec)? else {
        return Ok(None);
    };
    let Some(assignment) = execution["assignment_ref"]
        .as_str()
        .filter(|_| event == execution_event)
    else {
        return Ok(None);
    };
    if !settled_producer(db, task, assignment, execution["attempt_id"].as_str())? {
        return Ok(None);
    }
    let Some(paths) = super::reconciliation::outcome_changes(db, task, assignment)? else {
        return Ok(None);
    };
    if !paths.is_empty() {
        return Ok(Some((event, paths)));
    }
    let (_, revision) = domain::task_tx(db, task)?;
    let Some(continuation) = super::review::evidence_continuation(db, task, revision, &spec.node)?
    else {
        return Ok(None);
    };
    let observed_unchanged: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN trusted_channels c ON c.task_id=e.task_id
           AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         WHERE e.task_id=? AND c.assignment_id=? AND e.actor='runtime'
           AND ((e.type='NATIVE_WRITER_TURN_CHANGES' AND
                 (json_extract(e.payload_json,'$.native_mutation')=0 OR
                  (json_extract(e.payload_json,'$.changed_paths_complete')=1
                   AND json_array_length(e.payload_json,'$.changed_paths')=0)))
                OR (e.type='NATIVE_TURN_SETTLED' AND json_extract(e.payload_json,'$.writer') IS NOT 1)))",
        (task, assignment), |row| row.get(0),
    )?;
    if !observed_unchanged {
        return Ok(None);
    }
    let previous: Option<(i64, String, String)> = db.query_row(
        "SELECT id,json_extract(payload_json,'$.attempt_id'),json_extract(payload_json,'$.assignment_ref')
         FROM runtime_events WHERE task_id=? AND actor='runtime' AND type='WORKER_COMPLETED'
         AND json_extract(payload_json,'$.assignment_ref')=? AND json_extract(payload_json,'$.result')=?
         ORDER BY id DESC LIMIT 1",
        (task, continuation["previous_assignment"].as_str(), continuation["previous_result"].to_string()),
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()?;
    let Some((source_event, attempt, source_assignment)) = previous else {
        return Ok(None);
    };
    if !settled_producer(db, task, &source_assignment, Some(&attempt))? {
        return Ok(None);
    }
    Ok(
        super::reconciliation::outcome_changes(db, task, &source_assignment)?
            .filter(|paths| !paths.is_empty())
            .map(|paths| (source_event, paths)),
    )
}

fn accepted_outcome(db: &Connection, task: &str, id: &str) -> CoreResult<Option<Value>> {
    let plan = super::plan::plan_in_force(db, task)?.unwrap_or(Value::Null);
    Ok(plan["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|outcome| outcome["id"] == id && outcome["statement"].is_string())
        .cloned())
}

pub fn queue_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(());
    }
    // New plans must opt in before a ready_action is accepted. An existing
    // action still requires its own review when the plan predates that field.
    // Ordinary node reviews check the optional policy separately.
    for spec in outcome_readiness::specs(db, task)? {
        let Some((execution_event, execution)) = outcome_readiness::execution(db, task, &spec)?
        else {
            continue;
        };
        let Some((source_event, paths)) = path_source(db, task, &spec, execution_event)? else {
            continue;
        };
        let Some(outcome) = accepted_outcome(db, task, &spec.id)? else {
            continue;
        };
        let reusable: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
                AND n.revision=?2 AND n.node_id=json_extract(e.payload_json,'$.node')
              WHERE e.task_id=?1 AND e.actor='runtime' AND e.type=?3
                AND json_extract(e.payload_json,'$.id')=?4
                AND coalesce(json_extract(e.payload_json,'$.source_event'),json_extract(e.payload_json,'$.execution_event'))=?5
                AND json_extract(e.payload_json,'$.producer_node')=?6
                AND json_extract(e.payload_json,'$.repository')=?7 AND json_extract(e.payload_json,'$.issue')=?8
                AND json_extract(e.payload_json,'$.checks')=?9 AND json_extract(e.payload_json,'$.outcome.statement')=?10
                AND n.status='completed' AND json_extract(n.result_json,'$.verdict')='APPROVE'
                AND json_extract(n.result_json,'$.review_independence.status')='independent')",
            (task, revision, QUEUED, &spec.id, source_event, &spec.node, &spec.repository, spec.issue as i64,
                json!(spec.checks).to_string(), outcome["statement"].as_str()), |row| row.get(0),
        )?;
        if reusable {
            continue;
        }
        let fingerprint = crate::digest(
            json!([
                revision,
                execution_event,
                spec.id,
                spec.repository,
                spec.issue,
                outcome["statement"],
                spec.checks
            ])
            .to_string()
            .as_bytes(),
        );
        let node = format!("_outcome_review_{}", &fingerprint[..24]);
        let objective = "Independently review this outcome against its exact goal, producer report and attributed changed files. Inspect the current file versions and disclose missing verification. End with a structured review verdict.";
        if db.execute(
            "INSERT OR IGNORE INTO runtime_nodes VALUES (?,?,?,'worker-code-reviewer',?,?,?,'outcome_review','pending',NULL,NULL)",
            (task, revision, &node, objective, json!([spec.node]).to_string(), json!(paths).to_string()),
        )? == 0 {
            continue;
        }
        event_tx(
            db,
            task,
            QUEUED,
            json!({
                "revision":revision,"node":node,"producer_node":spec.node,
                "execution_event":execution_event,"source_event":source_event,"execution_assignment":execution["assignment_ref"],
                "producer_report":execution["result"]["report_ref"],"outcome":outcome,"id":spec.id,
                "repository":spec.repository,"issue":spec.issue,"checks":spec.checks,"paths":paths
            }),
        )?;
        super::plan::record_node_routing_tx(
            db,
            task,
            &node,
            &json!({"work_kind":"review","complexity":"normal"}),
        )?;
    }
    // Pipelined review of accepted execution nodes while siblings still run.
    super::node_review::queue_tx(db, task)
}

pub fn queued(db: &Connection, task: &str, node: &str) -> CoreResult<Option<Value>> {
    if super::node_review::is_node_review(node) {
        return super::node_review::queued(db, task, node);
    }
    if !node.starts_with("_outcome_review_") {
        return Ok(None);
    }
    let raw: Option<String> = db.query_row(
        "SELECT e.payload_json FROM runtime_events e JOIN runtime_tasks t ON t.task_id=e.task_id
         WHERE e.task_id=? AND e.type=? AND e.actor='runtime'
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND json_extract(e.payload_json,'$.node')=? ORDER BY e.id DESC LIMIT 1",
        (task, QUEUED, node), |row| row.get(0),
    ).optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

pub fn scoped_assignment(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.stage='outcome_review')",
        (task, assignment), |row| row.get(0),
    )?)
}

pub(super) fn digest(paths: &[String], snapshot: &EvidenceSnapshot) -> CoreResult<String> {
    if paths.iter().any(|path| {
        !snapshot.task_files.get(path).is_some_and(|state| {
            state == "absent"
                || state
                    .strip_prefix("file:")
                    .and_then(|state| state.rsplit_once(':'))
                    .is_some_and(|(_, hash)| {
                        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
        })
    }) {
        return Err(CoreError::Refused("review_revision_unavailable"));
    }
    super::completion::task_files_digest(paths, snapshot)
}

pub fn approved(
    db: &Connection,
    task: &str,
    spec: &Spec,
    snapshot: &EvidenceSnapshot,
    execution_event: i64,
) -> CoreResult<Option<i64>> {
    let Some((source_event, paths)) = path_source(db, task, spec, execution_event)? else {
        return Ok(None);
    };
    let Ok(digest) = digest(&paths, snapshot) else {
        return Ok(None);
    };
    if crate::scheduler::policy::outcome_write_pending(db, task, &paths)? {
        return Ok(None);
    }
    let evidence = snapshot.checkout_evidence.as_ref().unwrap_or(&Value::Null);
    if !crate::workspace::worktrees::receipt_matches(db, task, evidence, true)? {
        return Ok(None);
    }
    let (_, revision) = domain::task_tx(db, task)?;
    let queued: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2 AND actor='runtime'
         AND json_extract(payload_json,'$.revision')=?3 AND json_extract(payload_json,'$.id')=?4
         AND coalesce(json_extract(payload_json,'$.source_event'),json_extract(payload_json,'$.execution_event'))=?5
           ORDER BY id DESC LIMIT 1",
        (task, QUEUED, revision, &spec.id, source_event), |row| row.get(0),
    ).optional()?;
    let Some(queued) = queued else {
        return Ok(None);
    };
    let queued: Value = serde_json::from_str(&queued)?;
    let Some(outcome) = accepted_outcome(db, task, &spec.id)? else {
        return Ok(None);
    };
    if queued["outcome"]["statement"] != outcome["statement"]
        || queued["paths"] != json!(paths)
        || queued["producer_node"] != spec.node
        || queued["checks"] != json!(spec.checks)
        || queued["issue"] != spec.issue
        || queued["repository"] != spec.repository
    {
        return Ok(None);
    }
    Ok(db.query_row(
        "SELECT done.id FROM runtime_nodes n
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN capacity_reservations cap ON cap.task_id=p.task_id AND cap.attempt_id=p.attempt_id
         JOIN runtime_events done ON done.task_id=n.task_id AND done.type='WORKER_COMPLETED' AND done.actor='runtime'
           AND json_extract(done.payload_json,'$.assignment_ref')=n.assignment_ref
           AND json_extract(done.payload_json,'$.attempt_id')=p.attempt_id
           AND json_extract(done.payload_json,'$.result.report_ref')=json_extract(n.result_json,'$.report_ref')
         JOIN runtime_events start ON start.task_id=n.task_id AND start.type='REVIEW_STARTED' AND start.actor='runtime'
           AND json_extract(start.payload_json,'$.assignment_ref')=n.assignment_ref AND start.id<done.id
           AND json_extract(start.payload_json,'$.revision_digest')=?4
         WHERE n.task_id=?1 AND n.revision=?2 AND n.node_id=?3 AND n.stage='outcome_review'
           AND n.status='completed' AND p.status='terminated' AND cap.state='released' AND cap.release_observation='process_exited'
           AND cap.assignment_ref=n.assignment_ref
           AND EXISTS(SELECT 1 FROM trusted_channels c WHERE c.task_id=p.task_id AND c.attempt_id=p.attempt_id
               AND c.channel_id=p.channel_id AND c.assignment_id=n.assignment_ref AND c.revoked_at IS NOT NULL)
           AND EXISTS(SELECT 1 FROM reports r JOIN editions e ON e.report_id=r.id
               WHERE r.task_id=n.task_id AND r.id=json_extract(n.result_json,'$.report_ref')
                 AND e.digest=json_extract(n.result_json,'$.report_digest')
                 AND e.sequence=(SELECT max(d.sequence) FROM editions d WHERE d.report_id=r.id))
           AND json_extract(n.result_json,'$.review_digest')=?4
           AND json_extract(n.result_json,'$.review_binding')='task_files'
           AND json_extract(n.result_json,'$.verdict')='APPROVE'
           AND json_extract(n.result_json,'$.review_independence.status')='independent'
           AND json_extract(n.result_json,'$.goal_coverage[0].delivered')=1
           AND json_extract(n.result_json,'$.goal_coverage[0].id')=?5
           AND NOT EXISTS(SELECT 1 FROM attempt_process_registry q WHERE q.task_id=p.task_id
               AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)
         ORDER BY done.id DESC LIMIT 1",
        (task, revision, queued["node"].as_str(), digest, &spec.id), |row| row.get(0),
    ).optional()?)
}

pub fn packet(
    db: &Connection,
    task: &str,
    node: &str,
    hashes: &std::collections::BTreeMap<String, String>,
) -> CoreResult<Option<Value>> {
    if super::node_review::is_node_review(node) {
        return super::node_review::packet(db, task, node, hashes);
    }
    let Some(queued) = queued(db, task, node)? else {
        return Ok(None);
    };
    let paths = queued["paths"]
        .as_array()
        .ok_or(CoreError::Refused("invalid_outcome_review"))?;
    let files = paths.iter().map(|path| {
        let path = path.as_str().ok_or(CoreError::Refused("invalid_outcome_review"))?;
        let mut file = json!({"path":path,"change":"modified","by":[queued["producer_node"]],"required":true});
        if let Some(hash) = hashes.get(path) {
            file["current_sha256"] = json!(hash);
        }
        Ok(file)
    }).collect::<CoreResult<Vec<_>>>()?;
    let baseline: Option<i64> = db.query_row(
        "SELECT max(id) FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'",
        [task],
        |row| row.get(0),
    )?;
    Ok(Some(json!({
        "outcome_review":queued,"goal":{"original":{"text":queued["outcome"]["statement"]},
          "outcomes":[queued["outcome"]],
          "guidance":"Judge the implementation of this outcome against its current files and producer report. Report the single scoped outcome in goal_coverage. The runtime verifies command evidence and authorizes the external action separately."},
        "changed_files":{"files":files,"total":paths.len(),"required":paths.len(),
          "complete":true,"attribution_complete":true},
        "change_boundary":{"baseline_event":baseline},
        "read_scope":paths,"read_scope_covers_change":true,"outside_read_scope":[],
        "review_binding":{"kind":"task_files","paths":paths},
        "verification_commands":queued["checks"],
        "outstanding_verification_commands":queued["checks"]
    })))
}

/// Replace a settled scoped approval whose literal inputs changed. Its old
/// report and review evidence stay in the event stream and cannot certify the
/// replacement assignment.
pub fn refresh_tx(
    db: &Transaction<'_>,
    task: &str,
    spec: &Spec,
    snapshot: &EvidenceSnapshot,
    execution_event: i64,
) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing || !outcome_readiness::specs(db, task)?.contains(spec) {
        return Ok(false);
    }
    let Some((source_event, paths)) = path_source(db, task, spec, execution_event)? else {
        return Ok(false);
    };
    let evidence = snapshot.checkout_evidence.as_ref().unwrap_or(&Value::Null);
    if !crate::workspace::worktrees::receipt_matches(db, task, evidence, true)? {
        return Ok(false);
    }
    let Ok(digest) = digest(&paths, snapshot) else {
        return Ok(false);
    };
    let Some(outcome) = accepted_outcome(db, task, &spec.id)? else {
        return Ok(false);
    };
    let old: Option<(String, String, String)> = db.query_row(
        "SELECT n.node_id,n.assignment_ref,n.result_json FROM runtime_events e
         JOIN runtime_nodes n ON n.task_id=e.task_id AND n.node_id=json_extract(e.payload_json,'$.node')
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN capacity_reservations cap ON cap.task_id=p.task_id AND cap.attempt_id=p.attempt_id
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type=?2 AND n.revision=?3 AND n.stage='outcome_review'
           AND json_extract(e.payload_json,'$.id')=?4 AND json_extract(e.payload_json,'$.source_event')=?5
           AND json_extract(e.payload_json,'$.producer_node')=?6
           AND json_extract(e.payload_json,'$.repository')=?7 AND json_extract(e.payload_json,'$.issue')=?8
           AND json_extract(e.payload_json,'$.checks')=?9 AND json_extract(e.payload_json,'$.paths')=?10
           AND n.status='completed' AND p.status='terminated' AND cap.state='released' AND cap.release_observation='process_exited'
           AND json_extract(n.result_json,'$.verdict')='APPROVE'
           AND json_extract(n.result_json,'$.review_digest')!=?11
           AND json_extract(e.payload_json,'$.outcome.statement')=?12
         ORDER BY e.id DESC LIMIT 1",
        (task, QUEUED, revision, &spec.id, source_event, &spec.node, &spec.repository, spec.issue as i64,
         json!(spec.checks).to_string(), json!(paths).to_string(), &digest, outcome["statement"].as_str()),
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional()?;
    let Some((node, assignment, result)) = old else {
        return Ok(false);
    };
    let result: Value = serde_json::from_str(&result)?;
    let changed = db.execute(
        "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL
         WHERE task_id=? AND revision=? AND node_id=? AND assignment_ref=? AND status='completed'",
        (task, revision, &node, &assignment),
    )?;
    if changed == 0 {
        return Ok(false);
    }
    event_tx(
        db,
        task,
        "OUTCOME_REVIEW_STALE",
        json!({
            "node":node,"revision":revision,"id":spec.id,"source_event":source_event,
            "previous_assignment":assignment,"previous_result":result,"current_digest":digest
        }),
    )?;
    event_tx(
        db,
        task,
        "ASSIGNMENT_RETRIED",
        json!({
            "node":node,"revision":revision,"previous_assignment":assignment,"reason":"outcome_review_drift"
        }),
    )?;
    Ok(true)
}
