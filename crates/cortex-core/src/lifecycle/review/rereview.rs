//! Scoped re-review after a repair cycle.
//!
//! Every review after the first in a task lineage is a re-review: an earlier
//! completed review already covered part of the change. Its packet carries
//! `rereview`: the earlier review reports, the findings of the latest one (each
//! with a stable id to confirm as resolved) and the repair delta, the listed files
//! whose bytes no earlier review read (changed since, never reviewed, or named by a
//! prior finding), each with its previously reviewed and current SHA-256 and one
//! digest over the whole delta. Files outside the delta carry `reviewed_before`.
//!
//! A new finding whose files all lie outside the delta is late: the code it names
//! was reviewed at these exact bytes and passed. Unless the reviewer marks it as a
//! confirmed correctness or security defect with evidence (`blocking_defect`), it
//! does not block: the runtime records it as a follow-up note for the coordinator
//! (`REVIEW_LATE_FINDINGS`) and repairs only the blocking findings. A re-review
//! whose findings are all late proceeds like an approval. Before this, every repair
//! cycle was reviewed afresh in full and each new reviewer found different issues
//! in unchanged code, so the cycles never converged (owner store 2026-12-11).
use super::super::{completion, event_tx};
use crate::CoreResult;
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const LATE_EVENT: &str = "REVIEW_LATE_FINDINGS";
const MAX_PRIOR_REVIEWS: usize = 8;
const MAX_PRIOR_FINDINGS: usize = 32;
const MAX_TEXT: usize = 1_000;
const DEFECT_KINDS: [&str; 2] = ["correctness", "security"];

fn clip(value: &Value) -> Value {
    match value.as_str() {
        Some(text) => json!(text.chars().take(MAX_TEXT).collect::<String>()),
        None => value.clone(),
    }
}

/// Earlier completed change reviews of the task lineage other than `assignment`,
/// newest first: `(revision, node, assignment, result)`. Plan reviews and
/// unstable-checkout handoffs (which make no coverage claim) are not reviews of
/// the change.
fn prior_reviews(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Vec<(i64, String, String, Value)>> {
    let start = super::lineage_start_tx(db, task)?;
    let rows = db
        .prepare(
            "SELECT revision,node_id,assignment_ref,result_json FROM runtime_nodes
             WHERE task_id=? AND stage='review' AND status='completed' AND result_json IS NOT NULL
               AND assignment_ref IS NOT NULL AND assignment_ref<>? AND revision>=?
               AND instr(node_id,'_plan_review_')!=1 AND instr(node_id,'_sprint_revision_review_')!=1
             ORDER BY revision DESC, rowid DESC LIMIT 64",
        )?
        .query_map((task, assignment, start), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(revision, node, assignment, raw)| {
            let result: Value = serde_json::from_str(&raw).ok()?;
            (result["review_binding"] != super::UNSTABLE_HANDOFF)
                .then_some((revision, node, assignment, result))
        })
        .take(MAX_PRIOR_REVIEWS)
        .collect())
}

/// The stable id of finding `index` (0-based) of review `node` in `revision`.
pub fn finding_id(revision: i64, node: &str, index: usize) -> String {
    format!("{revision}:{node}:{}", index + 1)
}

/// Add the re-review scope to the packet of review `assignment`. Runs after
/// `reviewed_before` is marked (`completion::mark_reviewed_before`); without an
/// earlier completed review of the lineage the packet is left as a first review.
pub fn annotate(
    db: &Connection,
    task: &str,
    assignment: &str,
    packet: &mut Value,
) -> CoreResult<()> {
    if let Some(object) = packet.as_object_mut() {
        object.remove("rereview");
    }
    if let Some(files) = packet["changed_files"]["files"].as_array_mut() {
        for file in files.iter_mut().filter_map(Value::as_object_mut) {
            file.remove("repair_delta");
        }
    }
    let priors = prior_reviews(db, task, assignment)?;
    let Some((revision, node, latest_assignment, latest)) = priors.first() else {
        return Ok(());
    };
    // The bytes the latest earlier review was given, per path.
    let reviewed_bytes: BTreeMap<String, Value> =
        completion::review_packet_of(db, task, latest_assignment)?
            .and_then(|p| p["changed_files"]["files"].as_array().cloned())
            .unwrap_or_default()
            .into_iter()
            .filter_map(|f| Some((f["path"].as_str()?.to_owned(), f["current_sha256"].clone())))
            .collect();
    let prior_findings: Vec<Value> = latest["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .take(MAX_PRIOR_FINDINGS)
        .map(|(index, finding)| {
            json!({"id":finding_id(*revision, node, index),"node":finding["node"],
                "type":finding.get("type").cloned().unwrap_or(json!("repair")),
                "files":finding["files"],"fix":clip(&finding["fix"])})
        })
        .collect();
    let mut delta = Vec::new();
    let mut unchanged = 0usize;
    if let Some(files) = packet["changed_files"]["files"].as_array_mut() {
        for file in files.iter_mut() {
            let Some(path) = file["path"].as_str().map(str::to_owned) else {
                continue;
            };
            if file["reviewed_before"] == true {
                unchanged += 1;
                continue;
            }
            if file["required"] == false {
                continue;
            }
            let previous = reviewed_bytes.get(&path).cloned().unwrap_or(Value::Null);
            let reason = if file["previous_finding"] == true {
                "previous_finding"
            } else if file["dependency_changed"] == true {
                "dependency_changed"
            } else if previous.is_string() && previous != file["current_sha256"] {
                "changed_since_review"
            } else {
                "not_reviewed_before"
            };
            file["repair_delta"] = json!(true);
            delta.push(json!({"path":path,"change":file["change"],"reason":reason,
                "previous_sha256":previous,"current_sha256":file["current_sha256"]}));
        }
    }
    let identity: Vec<Value> = delta
        .iter()
        .map(|d| json!([d["path"], d["previous_sha256"], d["current_sha256"]]))
        .collect();
    let complete =
        packet["changed_files"]["complete"] == true && packet["changed_files"]["more"].is_null();
    packet["rereview"] = json!({
        "prior_reviews":priors.iter().map(|(revision, node, assignment, result)| json!({
            "revision":revision,"review_node":node,"assignment_ref":assignment,
            "report_id":result["report_ref"],"verdict":result["verdict"],
            "findings":result["findings"].as_array().map_or(0, Vec::len)})).collect::<Vec<_>>(),
        "prior_findings":prior_findings,
        "delta":{"paths":delta,"digest":crate::digest(json!(identity).to_string().as_bytes()),
            "complete":complete,"reviewed_unchanged_files":unchanged},
        "guidance":"This is a re-review after a repair cycle. Check reports of consumers listed in previous_review.changed_inputs against the changed paths. Treat their earlier checks as historical unless bound to current inputs. Request evidence for any unconfirmed required result. Confirm each prior finding by id is resolved at the current bytes. Review the files in delta.paths (marked repair_delta) and the code they affect: callers, interfaces, tests and documentation of what changed. Skip reviewed_before files at the same bytes and current_read=true entries. Use read_capsule coverage through the last page to identify outstanding reads and limits. A new finding whose files are all reviewed_before is late: the runtime records it as a follow-up note for the coordinator and it does not block, unless it sets blocking_defect for a confirmed correctness or security defect with its evidence, for example one the delta exposes in unchanged code."
    });
    Ok(())
}

/// What a re-review covered, for its events: the earlier reviews, the prior
/// finding ids and the repair delta's digest. `None` for a first review.
pub fn summary(packet: &Value) -> Option<Value> {
    let rereview = packet.get("rereview").filter(|r| r.is_object())?;
    Some(json!({
        "prior_reviews":rereview["prior_reviews"].as_array().into_iter().flatten()
            .map(|r| r["assignment_ref"].clone()).collect::<Vec<_>>(),
        "prior_findings":rereview["prior_findings"].as_array().into_iter().flatten()
            .map(|f| f["id"].clone()).collect::<Vec<_>>(),
        "delta_digest":rereview["delta"]["digest"],
        "delta_paths":rereview["delta"]["paths"].as_array().map_or(0, Vec::len),
        "delta_complete":rereview["delta"]["complete"],
    }))
}

fn blocking_defect(finding: &Value) -> bool {
    let defect = &finding["blocking_defect"];
    defect["kind"]
        .as_str()
        .is_some_and(|kind| DEFECT_KINDS.contains(&kind))
        && defect["evidence"]
            .as_str()
            .is_some_and(|evidence| !evidence.trim().is_empty())
}

/// Split a re-review's findings into blocking and late ones. A finding is late
/// when the packet is a re-review, it is a repair finding naming files, every file
/// is listed with `reviewed_before` outside the repair delta, and it does not carry
/// a valid `blocking_defect`. Anything else, including a file the packet does not
/// list, stays blocking.
pub fn partition(packet: &Value, findings: &[Value]) -> (Vec<Value>, Vec<Value>) {
    if !packet["rereview"].is_object() {
        return (findings.to_vec(), Vec::new());
    }
    let reviewed: BTreeSet<&str> = packet["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|f| {
            f["reviewed_before"] == true
                && f["repair_delta"] != true
                && f["previous_finding"] != true
        })
        .filter_map(|f| f["path"].as_str())
        .collect();
    findings.iter().cloned().partition(|finding| {
        let files: Vec<&str> = finding["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let late = !super::evidence_finding(finding)
            && !files.is_empty()
            && files.iter().all(|path| reviewed.contains(path))
            && !blocking_defect(finding);
        !late
    })
}

/// Whether a REQUEST_CHANGES submission of review `assignment` names only late
/// findings, so the runtime records it as an approval with follow-up notes.
pub fn late_only(
    db: &Connection,
    task: &str,
    assignment: &str,
    result: &Value,
) -> CoreResult<bool> {
    let Some(findings) = result["findings"].as_array().filter(|f| !f.is_empty()) else {
        return Ok(false);
    };
    let packet = completion::review_packet_of(db, task, assignment)?.unwrap_or(Value::Null);
    let (blocking, late) = partition(&packet, findings);
    Ok(blocking.is_empty() && !late.is_empty())
}

/// Settle the late findings of a completed REQUEST_CHANGES re-review `review`:
/// the stored result keeps only the blocking findings, the late ones move to
/// `late_findings` and are recorded for the coordinator (`REVIEW_LATE_FINDINGS`).
/// When none blocks, the result becomes an approval (`submitted_verdict` keeps
/// what the reviewer sent). `result` is updated in place.
pub fn settle_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &mut Value,
) -> CoreResult<()> {
    let assignment: Option<String> = db.query_row(
        "SELECT assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, review),
        |r| r.get(0),
    )?;
    let Some(assignment) = assignment else {
        return Ok(());
    };
    let packet = completion::review_packet_of(db, task, &assignment)?.unwrap_or(Value::Null);
    let findings = result["findings"].as_array().cloned().unwrap_or_default();
    let (blocking, late) = partition(&packet, &findings);
    if late.is_empty() {
        return Ok(());
    }
    let covered = summary(&packet).unwrap_or(Value::Null);
    let approved = blocking.is_empty();
    result["findings"] = json!(blocking);
    result["late_findings"] = json!(late);
    result["rereview"] = covered.clone();
    if approved {
        result["submitted_verdict"] = result["verdict"].clone();
        result["verdict"] = json!("APPROVE");
    }
    db.execute(
        "UPDATE runtime_nodes SET result_json=? WHERE task_id=? AND revision=? AND node_id=?",
        (result.to_string(), task, revision, review),
    )?;
    event_tx(
        db,
        task,
        LATE_EVENT,
        json!({"review":review,"revision":revision,"assignment_ref":assignment,
            "report_ref":result["report_ref"],
            "late_findings":late.iter().map(|f| json!({"node":f["node"],"files":f["files"],
                "fix":clip(&f["fix"])})).collect::<Vec<_>>(),
            "blocking_findings":result["findings"].as_array().map_or(0, Vec::len),
            "disposition":if approved { "approved_with_follow_up" } else { "repair_blocking_only" },
            "rereview":covered,
            "note":"Follow-up notes, not blocking: these findings concern code an earlier review covered at the same bytes and the repair did not change. Consider them for a later change; they are not required for this task."}),
    )?;
    Ok(())
}
