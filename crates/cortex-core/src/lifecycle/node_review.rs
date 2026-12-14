//! Pipelined review: an independent review of one accepted execution node while
//! other nodes of the same plan are still being executed.
//!
//! A node review is an `outcome_review`-stage node (it runs in EXECUTING, claims a
//! worker slot like any worker, holds its reviewed paths against overlapping writers
//! and binds the digest of exactly the node's files). The final review of the task
//! stays mandatory: it is the integration review. Its packet lists the node
//! reviews whose bindings still hold (`node_reviews.retained`) as retained
//! evidence; the bytes those reviewers read completely count as already read
//! (`completion::reviewed_before`), so the final reviewer re-reads only files that
//! changed after their approval, files without an approved node review, and the
//! cross-node integration.
//!
//! A node review is queued only when it can run in parallel with execution: the
//! plan has another execution node that is not finished. The last node to finish,
//! and every node of a single-node plan, is covered by the final review alone, so
//! no work is reviewed twice back to back.
use super::transition::{
    reconcile_node_review, ReviewAssignment, ReviewCommand, ReviewEvent, ReviewSnapshot,
    ReviewStatus, Supersession,
};
use super::{completion, domain, event_tx, outcome_review};
use crate::{CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const PREFIX: &str = "_node_review_";
pub const QUEUED: &str = "NODE_REVIEW_QUEUED";
pub const SETTLED: &str = "NODE_REVIEW_SETTLED";
/// Node-local rejections re-executed per node and plan revision; beyond it the
/// findings stay with the final review.
pub const MAX_REEXECUTIONS: i64 = 2;
const MAX_LISTED: usize = 64;
const MAX_FINDINGS: usize = 20;
const MAX_TEXT: usize = 2000;

pub fn is_node_review(node: &str) -> bool {
    node.starts_with(PREFIX)
}

fn clip(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

/// Queue reviews of newly accepted execution nodes and settle finished ones.
pub fn queue_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(());
    }
    advance_tx(db, task, revision)?;
    let first_round: bool = db.query_row(
        "SELECT coalesce(review_cycle,0)=0 FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    let parallel: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?
           AND stage='execution' AND status IN ('pending','running'))",
        (task, revision),
        |row| row.get(0),
    )?;
    // A previous build may have queued a wider review before the last
    // sibling settled. Reconcile it even when no new review can start.
    if !first_round
        || (!parallel
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?
         AND stage='outcome_review' AND status='pending' AND substr(node_id,1,13)='_node_review_')",
                (task, revision),
                |row| row.get::<_, bool>(0),
            )?)
    {
        return Ok(());
    }
    let nodes: Vec<(String, String, String, String, String)> = db
        .prepare(
            "SELECT node_id,objective,assignment_ref,result_json,scope_json FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='execution' AND status='completed'
               AND assignment_ref IS NOT NULL AND result_json IS NOT NULL
               AND substr(node_id,1,1)!='_' ORDER BY rowid",
        )?
        .query_map((task, revision), |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    for (producer, objective, assignment, stored, scope) in nodes {
        let result: Value = serde_json::from_str(&stored)?;
        let Some((event, completed)) = completion_event(db, task, &assignment, &result)? else {
            continue;
        };
        if !outcome_review::settled_producer(
            db,
            task,
            &assignment,
            completed["attempt_id"].as_str(),
        )? {
            continue;
        }
        let Some(paths) =
            super::reconciliation::node_review_changes(db, task, &assignment, &scope)?
        else {
            continue;
        };
        let fingerprint = crate::digest(
            json!([revision, event, producer, paths])
                .to_string()
                .as_bytes(),
        );
        let node = format!("{PREFIX}{}", &fingerprint[..24]);
        let snapshot = review_snapshot(db, task, revision, &producer, &assignment, event)?;
        let observed = ReviewEvent::ScopeObserved {
            node,
            parallel,
            has_paths: !paths.is_empty(),
        };
        for command in reconcile_node_review(&snapshot, observed) {
            match command {
                ReviewCommand::Supersede {
                    node,
                    replacement,
                    reason,
                } => {
                    let reason = match reason {
                        Supersession::ReviewAlreadyBound => "review_already_bound",
                        Supersession::ScopeChanged => "scope_changed",
                        Supersession::FinalReview => "final_review",
                    };
                    // Keep history in events. A cancelled row left in the current plan
                    // would prevent the all-completed guard for verification repair.
                    let changed = db.execute(
                        "DELETE FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?
                         AND stage='outcome_review' AND status='pending'
                         AND assignment_ref IS NULL AND result_json IS NULL",
                        (task, revision, &node),
                    )?;
                    if changed == 1 {
                        event_tx(
                            db,
                            task,
                            "NODE_REVIEW_SUPERSEDED",
                            json!({
                                "revision":revision,"node":node,"producer_node":producer,"execution_event":event,
                                "execution_assignment":assignment,"replacement":replacement,
                                "reason":reason
                            }),
                        )?;
                    }
                }
                ReviewCommand::Queue { node } => {
                    let review_objective = format!(
                        "Independently review the work of execution node `{producer}` only: its own changed files, its report and its acceptance criteria. Do not review other nodes; report a concern that reaches beyond this node as a cross_cutting finding. End with a structured review verdict."
                    );
                    if db.execute(
                        "INSERT OR IGNORE INTO runtime_nodes VALUES
                         (?,?,?,'worker-code-reviewer',?,?,?,'outcome_review','pending',NULL,NULL)",
                        (
                            task,
                            revision,
                            &node,
                            &review_objective,
                            json!([producer]).to_string(),
                            json!(paths).to_string(),
                        ),
                    )? == 0
                    {
                        continue;
                    }
                    event_tx(
                        db,
                        task,
                        QUEUED,
                        json!({
                            "revision":revision,"node":node,"node_review":true,"producer_node":producer,
                            "execution_event":event,"source_event":event,"execution_assignment":assignment,
                            "producer_report":result["report_ref"],"producer_objective":objective,
                            "paths":paths
                        }),
                    )?;
                    super::plan::record_node_routing_tx(
                        db,
                        task,
                        &node,
                        &json!({"work_kind":"review","complexity":"normal"}),
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn review_snapshot(
    db: &Connection,
    task: &str,
    revision: i64,
    producer: &str,
    assignment: &str,
    event: i64,
) -> CoreResult<ReviewSnapshot> {
    let rows = db
        .prepare(
            "SELECT n.node_id, n.status, n.assignment_ref IS NOT NULL, n.result_json IS NOT NULL
         FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
           AND n.node_id=json_extract(e.payload_json,'$.node')
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='NODE_REVIEW_QUEUED'
           AND n.revision=?2 AND n.stage='outcome_review'
           AND substr(n.node_id,1,13)='_node_review_'
           AND json_extract(e.payload_json,'$.revision')=?2
           AND json_extract(e.payload_json,'$.producer_node')=?3
           AND json_extract(e.payload_json,'$.execution_assignment')=?4
           AND json_extract(e.payload_json,'$.execution_event')=?5
         ORDER BY e.id",
        )?
        .query_map((task, revision, producer, assignment, event), |row| {
            let status = match row.get::<_, String>(1)?.as_str() {
                "pending" => ReviewStatus::Pending,
                "running" => ReviewStatus::Running,
                "completed" => ReviewStatus::Completed,
                "failed" => ReviewStatus::Failed,
                "cancelled" => ReviewStatus::Cancelled,
                _ => ReviewStatus::Unknown,
            };
            Ok(ReviewAssignment {
                node: row.get(0)?,
                status,
                assigned: row.get(2)?,
                has_result: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ReviewSnapshot { reviews: rows })
}

/// The runtime's record that this execution result was accepted, bound to its
/// retained report.
fn completion_event(
    db: &Connection,
    task: &str,
    assignment: &str,
    result: &Value,
) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='WORKER_COMPLETED'
             AND actor='runtime' AND json_extract(payload_json,'$.assignment_ref')=?
             ORDER BY id DESC LIMIT 1",
            (task, assignment),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((event, payload)) = row else {
        return Ok(None);
    };
    let payload: Value = serde_json::from_str(&payload)?;
    let Some((report, digest)) = result["report_ref"]
        .as_str()
        .zip(result["report_digest"].as_str())
    else {
        return Ok(None);
    };
    let retained: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reports r JOIN editions e ON e.report_id=r.id
         WHERE r.task_id=? AND r.id=? AND e.digest=?
           AND e.sequence=(SELECT max(sequence) FROM editions WHERE report_id=r.id))",
        (task, report, digest),
        |row| row.get(0),
    )?;
    if !retained || payload["result"] != *result {
        return Ok(None);
    }
    Ok(Some((event, payload)))
}

/// The queue record of a node review (current revision).
pub fn queued(db: &Connection, task: &str, node: &str) -> CoreResult<Option<Value>> {
    if !is_node_review(node) {
        return Ok(None);
    }
    let raw: Option<String> = db
        .query_row(
            "SELECT e.payload_json FROM runtime_events e JOIN runtime_tasks t ON t.task_id=e.task_id
             WHERE e.task_id=? AND e.type=? AND e.actor='runtime'
               AND json_extract(e.payload_json,'$.revision')=t.revision
               AND json_extract(e.payload_json,'$.node')=? ORDER BY e.id DESC LIMIT 1",
            (task, QUEUED, node),
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

/// Reviewer packet of one node review: the node's own files and report.
pub fn packet(
    db: &Connection,
    task: &str,
    node: &str,
    hashes: &BTreeMap<String, String>,
) -> CoreResult<Option<Value>> {
    let Some(queued) = queued(db, task, node)? else {
        return Ok(None);
    };
    let paths: Vec<String> = serde_json::from_value(queued["paths"].clone())
        .map_err(|_| crate::CoreError::Refused("invalid_outcome_review"))?;
    let files: Vec<Value> = paths
        .iter()
        .map(|path| {
            let mut file =
                json!({"path":path,"change":"modified","by":[queued["producer_node"]],"required":true});
            if let Some(hash) = hashes.get(path) {
                file["current_sha256"] = json!(hash);
            }
            file
        })
        .collect();
    let baseline: Option<i64> = db.query_row(
        "SELECT max(id) FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'",
        [task],
        |row| row.get(0),
    )?;
    let objective = queued["producer_objective"].as_str().unwrap_or_default();
    Ok(Some(json!({
        "outcome_review":queued,
        "node_review":{"node":queued["producer_node"],"report_ref":queued["producer_report"],
            "guidance":"Review only this node's work against its objective, its report and the listed files. A defect inside this node's own files is a finding on this node (cross_cutting false) and returns the node to its worker with your findings. A concern about other nodes, shared interfaces or the integration of the nodes is cross_cutting: it is left to the final integration review. Approve when this node's own work is sound."},
        "goal":{"original":{"text":objective},"outcomes":[],
            "guidance":"Judge this node's implementation of its objective against its current files and its report. goal_coverage is not required."},
        "changed_files":{"files":files,"total":paths.len(),"required":paths.len(),
            "complete":true,"attribution_complete":true},
        "change_boundary":{"baseline_event":baseline},
        "read_scope":paths,"read_scope_covers_change":true,"outside_read_scope":[],
        "review_binding":{"kind":"task_files","paths":paths},
        "verification_commands":[],"outstanding_verification_commands":[]
    })))
}

fn within(path: &str, scope: &str) -> bool {
    let scope = scope.trim_end_matches('/');
    scope == "." || scope.is_empty() || path == scope || path.starts_with(&format!("{scope}/"))
}

/// Findings that concern only the reviewed node's own files.
fn node_local(result: &Value, producer: &str, paths: &[String], scope: &[String]) -> bool {
    let Some(findings) = result["findings"].as_array().filter(|f| !f.is_empty()) else {
        return false;
    };
    findings.iter().all(|finding| {
        finding["node"] == producer
            && finding["cross_cutting"] != true
            && finding["files"].as_array().is_some_and(|files| {
                files.iter().all(|file| {
                    file.as_str().is_some_and(|file| {
                        paths.iter().any(|p| p == file) || scope.iter().any(|s| within(file, s))
                    })
                })
            })
    })
}

fn settled_before(db: &Connection, task: &str, review: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
         AND json_extract(payload_json,'$.review')=?)",
        (task, SETTLED, review),
        |row| row.get(0),
    )?)
}

/// Route finished node reviews: an approval is retained evidence; a node-local
/// rejection sends only that node back to its worker with the findings; a
/// cross-cutting, limit-exceeding or inconclusive verdict stays with the final review.
fn advance_tx(db: &Transaction<'_>, task: &str, revision: i64) -> CoreResult<()> {
    let reviews: Vec<(String, String)> = db
        .prepare(
            "SELECT node_id,result_json FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='outcome_review' AND status='completed'
               AND substr(node_id,1,13)='_node_review_' AND result_json IS NOT NULL ORDER BY rowid",
        )?
        .query_map((task, revision), |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (review, stored) in reviews {
        if settled_before(db, task, &review)? {
            continue;
        }
        let result: Value = serde_json::from_str(&stored)?;
        let Some(queued) = queued(db, task, &review)? else {
            continue;
        };
        let producer = queued["producer_node"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let settle = |disposition: &str, reason: Option<&str>, extra: Value| -> CoreResult<()> {
            event_tx(
                db,
                task,
                SETTLED,
                json!({"revision":revision,"review":review,"node":producer,
                    "disposition":disposition,"reason":reason,"verdict":result["verdict"],
                    "review_report":result["report_ref"],"detail":extra}),
            )?;
            Ok(())
        };
        if result["verdict"] == "APPROVE" {
            settle("approved", None, Value::Null)?;
            continue;
        }
        let paths: Vec<String> =
            serde_json::from_value(queued["paths"].clone()).unwrap_or_default();
        let current: Option<(String, Option<String>, String, String)> = db
            .query_row(
                "SELECT status,assignment_ref,scope_json,coalesce(result_json,'null') FROM runtime_nodes
                 WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'",
                (task, revision, &producer),
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((status, assignment, scope, previous)) = current else {
            settle("deferred", Some("producer_missing"), Value::Null)?;
            continue;
        };
        if status != "completed" || assignment.as_deref() != queued["execution_assignment"].as_str()
        {
            settle("deferred", Some("producer_changed"), Value::Null)?;
            continue;
        }
        let scope: Vec<String> = serde_json::from_str(&scope).unwrap_or_default();
        if !matches!(
            result["verdict"].as_str(),
            Some("REQUEST_CHANGES" | "BLOCK")
        ) || !node_local(&result, &producer, &paths, &scope)
        {
            settle(
                "deferred",
                Some("cross_cutting_or_inconclusive"),
                Value::Null,
            )?;
            continue;
        }
        let started_dependents: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_nodes n, json_each(n.dependencies_json) d
             WHERE n.task_id=? AND n.revision=? AND d.value=? AND n.stage='execution' AND n.status!='pending')",
            (task, revision, &producer),
            |row| row.get(0),
        )?;
        if started_dependents {
            settle("deferred", Some("dependents_started"), Value::Null)?;
            continue;
        }
        if reexecutions_used(db, task, revision, &producer)? >= MAX_REEXECUTIONS {
            settle("deferred", Some("node_review_repair_limit"), Value::Null)?;
            continue;
        }
        let changed = db.execute(
            "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL
             WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'
               AND status='completed' AND assignment_ref IS ?",
            (task, revision, &producer, &assignment),
        )?;
        if changed != 1 {
            settle("deferred", Some("producer_changed"), Value::Null)?;
            continue;
        }
        let previous: Value = serde_json::from_str(&previous)?;
        let findings: Vec<Value> = result["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_FINDINGS)
            .map(|f| {
                json!({"files":f["files"],"fix":clip(f["fix"].as_str().unwrap_or_default()),
                    "summary":clip(f["summary"].as_str().unwrap_or_default())})
            })
            .collect();
        settle(
            "reexecute",
            None,
            json!({"previous_assignment":assignment,"previous_report":previous["report_ref"],
                "findings":findings}),
        )?;
        event_tx(
            db,
            task,
            "ASSIGNMENT_RETRIED",
            json!({"node":producer,"revision":revision,"previous_assignment":assignment,
                "reason":"node_review_changes_requested","review":review}),
        )?;
    }
    Ok(())
}

/// Review-requested re-executions of `node` already used in plan `revision`
/// (compared with [`MAX_REEXECUTIONS`]).
pub fn reexecutions_used(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
         AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?
         AND json_extract(payload_json,'$.disposition')='reexecute'",
        (task, SETTLED, revision, node),
        |row| row.get(0),
    )?)
}

/// What a node re-executed after its own review needs in its assignment.
pub fn repair_context(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
             AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?
             AND json_extract(payload_json,'$.disposition')='reexecute' ORDER BY id DESC LIMIT 1",
            (task, SETTLED, revision, node),
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let event: Value = serde_json::from_str(&raw)?;
    // Only until the node completes again.
    let done: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?
         AND stage='execution' AND status='completed')",
        (task, revision, node),
        |row| row.get(0),
    )?;
    if done {
        return Ok(None);
    }
    Ok(Some(json!({
        "review_report":event["review_report"],"previous_report":event["detail"]["previous_report"],
        "findings":event["detail"]["findings"],
        "instruction":"An independent review of your earlier result for this node requested changes. Fix each finding within this node's scope, rerun the affected checks and submit a new result; the review's findings are listed here."
    })))
}

/// Add the retained node-review evidence to the final (integration) review packet.
/// `hashes` are the current bytes of the observed files; a binding that cannot be
/// compared with them is never reported as holding.
pub fn annotate_packet(
    db: &Connection,
    task: &str,
    hashes: &BTreeMap<String, String>,
    packet: &mut Value,
) -> CoreResult<()> {
    let (_, revision) = domain::task_tx(db, task)?;
    let reviews: Vec<(String, Option<String>, String)> = db
        .prepare(
            "SELECT node_id,assignment_ref,result_json FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='outcome_review' AND status='completed'
               AND substr(node_id,1,13)='_node_review_' AND result_json IS NOT NULL ORDER BY rowid",
        )?
        .query_map((task, revision), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    if reviews.is_empty() {
        return Ok(());
    }
    let (mut retained, mut again): (Vec<Value>, Vec<Value>) = (Vec::new(), Vec::new());
    let mut approved_files: BTreeMap<String, String> = BTreeMap::new();
    // Latest review per producer node decides.
    let mut latest: BTreeMap<String, (String, Option<String>, Value, Value)> = BTreeMap::new();
    for (review, assignment, stored) in reviews {
        let Some(queued) = queued(db, task, &review)? else {
            continue;
        };
        let result: Value = serde_json::from_str(&stored)?;
        let producer = queued["producer_node"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        latest.insert(producer, (review, assignment, queued, result));
    }
    for (producer, (review, assignment, queued, result)) in latest {
        let current: Option<Option<String>> = db
            .query_row(
                "SELECT assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?
                 AND stage='execution' AND status='completed'",
                (task, revision, &producer),
                |row| row.get(0),
            )
            .optional()?;
        let paths: Vec<String> =
            serde_json::from_value(queued["paths"].clone()).unwrap_or_default();
        let entry = |reason: &str| {
            json!({"node":producer,"review":review,"review_report":result["report_ref"],
                "verdict":result["verdict"],"paths":paths,"reason":reason})
        };
        if current.as_ref().and_then(|a| a.as_deref()) != queued["execution_assignment"].as_str() {
            again.push(entry("node_reexecuted_after_review"));
            continue;
        }
        let approved = result["verdict"] == "APPROVE"
            && result["review_independence"]["status"] == "independent"
            && result["review_binding"] == "task_files"
            && result["review_digest"].is_string();
        if !approved {
            again.push(entry("not_approved"));
            continue;
        }
        let reviewed = match assignment {
            Some(assignment) => completion::review_packet_of(db, task, &assignment)?,
            None => None,
        };
        let files = reviewed
            .as_ref()
            .and_then(|p| p["changed_files"]["files"].as_array().cloned())
            .unwrap_or_default();
        let changed: Vec<&str> = files
            .iter()
            .filter_map(|file| {
                let path = file["path"].as_str()?;
                let held = match (file["change"].as_str(), file["current_sha256"].as_str()) {
                    (Some("deleted"), _) => !hashes.contains_key(path),
                    (_, Some(sha)) => hashes.get(path).is_some_and(|now| now == sha),
                    _ => false,
                };
                (!held).then_some(path)
            })
            .collect();
        if files.is_empty() || !changed.is_empty() {
            let mut stale = entry("files_changed_after_approval");
            stale["changed_files"] = json!(changed.iter().take(MAX_LISTED).collect::<Vec<_>>());
            again.push(stale);
            continue;
        }
        for file in &files {
            if let Some(path) = file["path"].as_str() {
                approved_files.insert(path.to_owned(), producer.clone());
            }
        }
        let mut item = entry("binding_holds");
        item["review_digest"] = result["review_digest"].clone();
        retained.push(item);
    }
    if let Some(files) = packet["changed_files"]["files"].as_array_mut() {
        for file in files {
            if let Some(node) = file["path"].as_str().and_then(|p| approved_files.get(p)) {
                file["node_review_approved"] = json!(node);
            }
        }
    }
    retained.truncate(MAX_LISTED);
    again.truncate(MAX_LISTED);
    packet["node_reviews"] = json!({
        "retained":retained,"review_again":again,
        "guidance":"This is the integration review. Each retained entry is an approved independent review of one execution node whose files are byte-for-byte unchanged since that approval; its files carry node_review_approved and need no second read of their content. Judge the combination: interfaces and behavior across nodes, files shared by several nodes, the whole goal and the verification evidence. Review in full every node under review_again (files changed after approval, a node run again, or a verdict that was not an approval) and every file without node_review_approved."
    });
    Ok(())
}

/// Nodes whose node review is settled and still binds (for diagnostics and tests).
pub fn retained_nodes(packet: &Value) -> BTreeSet<String> {
    packet["node_reviews"]["retained"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["node"].as_str().map(str::to_owned))
        .collect()
}
