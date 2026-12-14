//! Review repair and bounded rebinds. Python: orchestration/state.py:697-762,
//! 1799-1848,2020-2075. Findings never widen an implementer's effective scope.
use super::{
    completion::EvidenceSnapshot, domain, event_tx, MAX_REVIEW_CYCLES, MAX_REVIEW_REBINDS,
};
use crate::{
    error::refuse,
    scheduler::policy::{canonical, effective_scope_tx, read_only},
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Validate and retain reviewer decisions for corrected failed checks.
///
/// A replacement is only a proposal until an independent review explicitly
/// decides its exact `(criterion, failed_receipt, corrected_receipt)` tuple.
/// The execution result is deliberately never rewritten: the decision is
/// copied onto the immutable review result and therefore cannot turn the old
/// failed evidence into a pass.
pub fn validate_replacement_decisions_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    revision: i64,
    result: &mut Value,
) -> CoreResult<()> {
    if super::outcome_review::scoped_assignment(db, task, assignment)? {
        return if result.get("replacement_decisions").is_some() {
            refuse("invalid_replacement_decision")
        } else {
            Ok(())
        };
    }
    let (node, role): (String, String) = db.query_row(
        "SELECT node_id,role FROM runtime_nodes WHERE task_id=? AND assignment_ref=? AND revision=? AND stage='review'",
        (task, assignment, revision),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let proposals = pending_replacement_reviews(db, task, revision, &node)?;
    if proposals.is_empty() && result.get("replacement_decisions").is_none() {
        return Ok(());
    }
    if role != "worker-code-reviewer" {
        return refuse("replacement_decision_reviewer_required");
    }
    apply_replacement_decisions(proposals, result)
}

fn apply_replacement_decisions(proposals: Vec<Value>, result: &mut Value) -> CoreResult<()> {
    let mut pending = BTreeMap::new();
    for mut proposal in proposals {
        let field = |key: &str| {
            proposal[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or(CoreError::Refused("invalid_replacement_review"))
        };
        let key = (
            field("criterion")?,
            field("failed_receipt")?,
            field("corrected_receipt")?,
        );
        proposal.as_object_mut().unwrap().remove("reason");
        if pending.insert(key, proposal).is_some() {
            return refuse("replacement_review_duplicate");
        }
    }
    let decisions = result
        .get("replacement_decisions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut seen = BTreeSet::new();
    let mut validated = Vec::new();
    for decision in decisions {
        let text = |name: &str| decision[name].as_str().filter(|s| !s.trim().is_empty());
        let criterion =
            text("criterion").ok_or(CoreError::Refused("invalid_replacement_decision"))?;
        let failed =
            text("failed_receipt").ok_or(CoreError::Refused("invalid_replacement_decision"))?;
        let corrected =
            text("corrected_receipt").ok_or(CoreError::Refused("invalid_replacement_decision"))?;
        let reason = text("reason").ok_or(CoreError::Refused("invalid_replacement_decision"))?;
        let decision_name =
            text("decision").ok_or(CoreError::Refused("invalid_replacement_decision"))?;
        let normalized = decision_name.to_ascii_lowercase();
        if !matches!(
            normalized.as_str(),
            "accept" | "accepted" | "reject" | "rejected"
        ) {
            return refuse("invalid_replacement_decision");
        }
        let key = (
            criterion.to_owned(),
            failed.to_owned(),
            corrected.to_owned(),
        );
        let Some(binding) = pending.get(&key) else {
            return refuse("replacement_decision_not_bound");
        };
        if !seen.insert(key.clone()) {
            return refuse("replacement_decision_duplicate");
        }
        let mut canonical = json!({
            "criterion": key.0,
            "failed_receipt": key.1,
            "corrected_receipt": key.2,
            "decision": if matches!(normalized.as_str(), "accept" | "accepted") { "accepted" } else { "rejected" },
            "reason": reason,
        });
        if let Some(object) = canonical.as_object_mut() {
            if let Some(binding) = binding.as_object() {
                object.extend(binding.clone());
            }
        }
        validated.push(canonical);
    }
    if result["verdict"] == "APPROVE" && seen.len() != pending.len() {
        return refuse("replacement_review_pending");
    }
    if result["verdict"] == "APPROVE" && validated.iter().any(|d| d["decision"] == "rejected") {
        return refuse("replacement_review_rejected");
    }
    if !pending.is_empty() || !validated.is_empty() {
        result["replacement_decisions"] = json!(validated);
    }
    Ok(())
}

/// Canonical pending replacement tuples shown in a review packet. This is read
/// from the immutable execution results for the current task revision; callers
/// must not construct these tuples from model text.
pub fn pending_replacement_reviews(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    review: &str,
) -> CoreResult<Vec<Value>> {
    let mut out = Vec::new();
    let mut stmt = db.prepare(
        "WITH results AS (
           SELECT assignment_ref,result_json FROM runtime_nodes
           WHERE task_id=?1 AND revision=?2 AND stage='execution'
           UNION ALL
           SELECT json_extract(payload_json,'$.previous_assignment'),json_extract(payload_json,'$.previous_result')
           FROM runtime_events WHERE task_id=?1 AND type='REVIEW_EVIDENCE_RETURNED' AND actor='runtime'
             AND json_extract(payload_json,'$.revision')=?2
             AND json_type(payload_json,'$.previous_assignment')='text'
         ) SELECT assignment_ref,result_json FROM results
         WHERE EXISTS (SELECT 1 FROM json_each(result_json,'$.checks') c
             WHERE json_extract(c.value,'$.replacement_review.status')='pending')",
    )?;
    let mut candidates = stmt.query((task, revision))?;
    let Some(mut row) = candidates.next()? else {
        return Ok(out);
    };
    let reports = crate::assignment_brief::review_reports(db, task, review)?;
    let required: BTreeSet<&str> = reports["required"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(reports["unavailable"].as_array().into_iter().flatten())
        .filter_map(|entry| entry["report_id"].as_str())
        .collect();
    loop {
        let assignment: String = row.get(0)?;
        let value: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        if required.contains(value["report_ref"].as_str().unwrap_or_default()) {
            for check in value["checks"].as_array().into_iter().flatten() {
                let review = &check["replacement_review"];
                if review["status"] == "pending" {
                    out.push(json!({
                        "assignment_ref": assignment,
                        "report_ref": value["report_ref"],
                        "report_digest": value["report_digest"],
                        "revision": revision,
                        "project_digest": value["project_digest"],
                        "criterion": review["criterion"],
                        "failed_receipt": review["failed_receipt"],
                        "corrected_receipt": review["corrected_receipt"],
                        "reason": review["reason"],
                    }));
                }
            }
        }
        let Some(next) = candidates.next()? else {
            break;
        };
        row = next;
    }
    Ok(out)
}

#[cfg(test)]
mod replacement_decision_tests {
    use super::*;

    #[test]
    fn approval_requires_and_retains_exact_replacement_decision() {
        let proposal = json!({"criterion":"A1","failed_receipt":"f1","corrected_receipt":"c1","reason":"cursor defect","assignment_ref":"exec"});
        let decision = json!({"criterion":"A1","failed_receipt":"f1","corrected_receipt":"c1","decision":"accept","reason":"verified cursor behavior"});
        let mut approved = json!({"verdict":"APPROVE"});
        assert_eq!(
            apply_replacement_decisions(vec![proposal.clone()], &mut approved)
                .unwrap_err()
                .code(),
            "replacement_review_pending"
        );
        approved["replacement_decisions"] = json!([decision.clone(), decision.clone()]);
        assert_eq!(
            apply_replacement_decisions(vec![proposal.clone()], &mut approved)
                .unwrap_err()
                .code(),
            "replacement_decision_duplicate"
        );
        approved["replacement_decisions"] = json!([decision]);
        apply_replacement_decisions(vec![proposal], &mut approved).unwrap();
        assert_eq!(approved["replacement_decisions"][0]["decision"], "accepted");
        assert_eq!(
            approved["replacement_decisions"][0]["reason"],
            "verified cursor behavior"
        );
    }
}

#[cfg(test)]
mod typed_output_repair_tests {
    use super::{base_node, repair_output_binding_target, repair_rebinds_output};

    #[test]
    fn producer_repair_names_keep_the_original_output_owner() {
        assert_eq!(repair_output_binding_target("_fix_1_map"), Some("map"));
        assert_eq!(
            repair_output_binding_target("_evidence_2_scouting-skill"),
            Some("scouting-skill")
        );
        assert_eq!(repair_output_binding_target("worker"), None);
        assert!(repair_rebinds_output("_fix_2_map", "map"));
        assert!(repair_rebinds_output(
            "_fix_2_close_evidence_gaps_and_publish",
            "close_evidence_gaps_and_publish"
        ));
        assert!(!repair_rebinds_output("_evidence_2_map", "map"));
        // A second review cycle receives the previous repair node in the
        // durable binding; matching must still resolve to the original node.
        assert_eq!(base_node("_fix_1_map"), "map");
    }
}

pub mod private_handoff;
pub mod rereview;

pub fn escalate_for_observed_risk_tx(
    db: &Transaction<'_>,
    task: &str,
    risk: crate::strategy::Risk,
) -> CoreResult<()> {
    use crate::strategy::{self, Mode, Risk};
    if risk == Risk::High && strategy::current_mode(db, task)?.is_some_and(|m| m < Mode::Deep) {
        event_tx(
            db,
            task,
            "STRATEGY_ESCALATED",
            json!({
                "revision":domain::task_tx(db,task)?.1,
                "strategy":{"mode":Mode::Deep.name()},
                "reason":"observed_review_risk"
            }),
        )?;
    }
    Ok(())
}
/// A refusal is a committed result, not an error that rolls back the new binding.
/// The outer runtime request ledger permanently retains this key's refusal.
pub fn preflight_result_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    key: &str,
    e: &EvidenceSnapshot,
) -> CoreResult<Option<Value>> {
    let stage: Option<String> = db
        .query_row(
            "SELECT stage FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    if !matches!(stage.as_deref(), Some("review" | "outcome_review")) {
        return Ok(None);
    }
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
        WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.status='running'
        AND n.result_json IS NULL AND ((t.state='REVIEWING' AND n.stage='review')
            OR (t.state='EXECUTING' AND n.stage='outcome_review')))",
        (task, assignment),
        |r| r.get(0),
    )?;
    if !current {
        return Ok(None);
    }
    // What the review binds: its task files' bytes, or the whole checkout for a
    // packet with unknown scope or one recorded before task-file bindings
    // (`completion::review_bound_files`).
    // An unrelated file another actor changes never re-binds a task-file binding.
    let (d, _) = super::completion::review_digest_tx(db, task, assignment, e).map_err(|e| {
        if e.code() == "project_revision_unavailable" {
            CoreError::Refused("review_revision_unavailable")
        } else {
            e
        }
    })?;
    let d = d.as_str();
    let rows = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
        AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id",
        )?
        .query_map((task, assignment), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let bindings = rows
        .into_iter()
        .map(|s| Ok(serde_json::from_str::<Value>(&s)?))
        .collect::<CoreResult<Vec<_>>>()?;
    if bindings.is_empty() {
        return refuse("review_revision_unavailable");
    }
    if let Some(source) = bindings
        .last()
        .and_then(|binding| binding.get("review_checkout"))
    {
        if e.review_checkout_evidence.as_ref() != Some(source)
            || bindings
                .last()
                .is_some_and(|binding| binding["revision_digest"] != d)
        {
            return refuse("review_revision_unavailable");
        }
        crate::workspace::worktrees::assignments::review::require_exact_inputs(
            db, task, assignment, source,
        )?;
    }
    let refused_unstable: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='REVIEW_REVISION_UNSTABLE'
         AND json_extract(payload_json,'$.assignment_ref')=? AND json_extract(payload_json,'$.refused_request_key')=?)",
        (task, assignment, key),
        |r| r.get(0),
    )?;
    if refused_unstable || bindings.iter().any(|b| b["refused_request_key"] == key) {
        return Ok(Some(
            json!({"outcome":"refused","error":"review_resubmit_required"}),
        ));
    }
    if bindings.last().unwrap()["revision_digest"] == d
        && crate::workspace::worktrees::receipt_matches(db, task, bindings.last().unwrap(), true)?
    {
        return Ok(None);
    }
    // A change by another actor outside the task's own attributed files (a
    // whole-checkout or declared-scope binding, no writer of this task since the
    // review first bound) is marked on the refusal's record: it is charged to the
    // runtime, never to the reviewer (`checkout_drift_tx`).
    let first: i64 = db.query_row(
        "SELECT coalesce(min(id),0) FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
         AND json_extract(payload_json,'$.assignment_ref')=?",
        (task, assignment),
        |r| r.get(0),
    )?;
    let scope = super::completion::review_binding_scope(db, task, assignment)?;
    let external = scope != "task_files" && !task_wrote_since(db, task, first)?;
    let tag = |mut v: Value| {
        if external {
            v["drift"] = json!("external");
        }
        v
    };
    if bindings.len() > MAX_REVIEW_REBINDS {
        // Past the rebind budget the project counts as unstable while it keeps
        // changing between submissions. Once a submission finds the same digest as
        // the previous unstable refusal (nothing changed in between), the review is
        // re-bound to that state like an ordinary rebind; without that, every later
        // submission compared with the stale binding and could never clear.
        let last: Option<String> = db
            .query_row(
                "SELECT json_extract(payload_json,'$.observed_digest') FROM runtime_events
                 WHERE task_id=? AND type='REVIEW_REVISION_UNSTABLE'
                 AND json_extract(payload_json,'$.assignment_ref')=?
                 AND id>(SELECT max(id) FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
                   AND json_extract(payload_json,'$.assignment_ref')=?)
                 ORDER BY id DESC LIMIT 1",
                (task, assignment, task, assignment),
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if last.as_deref() != Some(d) {
            event_tx(
                db,
                task,
                "REVIEW_REVISION_UNSTABLE",
                tag(json!({"assignment_ref":assignment,"observed_digest":d,
                    "bound_digest":bindings.last().unwrap()["revision_digest"],"refused_request_key":key})),
            )?;
            return Ok(Some(
                json!({"outcome":"refused","error":"review_project_revision_unstable"}),
            ));
        }
    }
    event_tx(
        db,
        task,
        "REVIEW_STARTED",
        tag(super::completion::tag_checkout(
            json!({"assignment_ref":assignment,"revision_digest":d,"binding_scope":scope,
        "rebound_from":bindings.last().unwrap()["revision_digest"],"rebind":bindings.len(),"refused_request_key":key,
        "after_unstable":bindings.len() > MAX_REVIEW_REBINDS}),
            e,
        )),
    )?;
    Ok(Some(
        json!({"outcome":"refused","error":"review_project_revision_changed"}),
    ))
}
/// fnmatch-like * and ? for scope matching; literal directory scopes include
/// their descendants. Bracket patterns conservatively fall back to all fixes.
fn matches(path: &str, scope: &str) -> bool {
    let path = canonical(path);
    let scope = canonical(scope);
    if scope == "." || path == scope || path.starts_with(&(scope.clone() + "/")) {
        return true;
    }
    let p: Vec<_> = path.chars().collect();
    let s: Vec<_> = scope.chars().collect();
    let mut dp = vec![false; p.len() + 1];
    dp[0] = true;
    for c in s {
        let mut next = vec![false; p.len() + 1];
        if c == '*' {
            next[0] = dp[0];
        }
        for i in 1..=p.len() {
            next[i] = if c == '*' {
                dp[i] || next[i - 1]
            } else {
                (c == '?' || c == p[i - 1]) && dp[i - 1]
            };
        }
        dp = next;
    }
    dp[p.len()]
}

#[derive(Default)]
pub struct FindingScopeErrors {
    pub sprint_findings_required: bool,
    pub references: Vec<String>,
    pub files: Vec<String>,
}

/// A finding that records an execution observation without requesting a repair.
/// The explicit type is important: an empty `files` array is otherwise an
/// ambiguous/malformed repair request.
fn evidence_finding(finding: &Value) -> bool {
    finding["type"] == "evidence"
}

fn finding_outputs(finding: &Value) -> Vec<&Value> {
    let key = if evidence_finding(finding) {
        "republish"
    } else {
        "outputs"
    };
    finding[key]
        .as_array()
        .map(|items| items.iter().collect())
        .unwrap_or_default()
}

fn binding_matches(binding: &Value, output: &crate::deliverables::Output) -> bool {
    binding["name"] == output.name
        && binding["version"] == output.version
        && binding["kind"] == serde_json::to_value(&output.kind).unwrap_or(Value::Null)
}

fn value_matches_binding(value: &Value, binding: &Value) -> bool {
    value["name"] == binding["name"]
        && value["version"] == binding["version"]
        && value["kind"] == binding["kind"]
}

fn evidence_requests(findings: &[&Value]) -> String {
    let mut text = String::new();
    for finding in findings {
        text.push_str("- ");
        text.push_str(finding["node"].as_str().unwrap_or_default());
        for field in ["report_ref", "check_id"] {
            if let Some(reference) = finding[field].as_str() {
                text.push_str(&format!(" ({field} {reference})"));
            }
        }
        text.push_str(": ");
        text.push_str(finding["fix"].as_str().unwrap_or_default());
        text.push('\n');
    }
    text
}

/// A completed worker's channel is revoked when its result is accepted. A
/// follow-up therefore uses a fresh channel for the same execution node.
pub fn evidence_continuation(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<Value>> {
    db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_EVIDENCE_RETURNED'
         AND actor='runtime' AND json_extract(payload_json,'$.revision')=?
         AND json_extract(payload_json,'$.node')=? ORDER BY id DESC LIMIT 1",
        (task, revision, node),
        |row| row.get::<_, String>(0),
    )
    .optional()?
    .map(|raw| Ok(serde_json::from_str(&raw)?))
    .transpose()
}

fn return_evidence_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    destination: &str,
    review: &str,
    review_result: &Value,
    findings: &[&Value],
) -> CoreResult<()> {
    let (assignment, result, status): (Option<String>, String, String) = db.query_row(
        "SELECT assignment_ref,result_json,status FROM runtime_nodes
         WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'
           AND status IN ('completed','failed') AND result_json IS NOT NULL",
        (task, revision, destination),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let result: Value = serde_json::from_str(&result)?;
    let changed = db.execute(
        "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL
         WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'
           AND status IN ('completed','failed') AND assignment_ref IS ?",
        (task, revision, destination, &assignment),
    )?;
    if changed != 1 {
        return refuse("review_findings_reference");
    }
    event_tx(
        db,
        task,
        "REVIEW_EVIDENCE_RETURNED",
        json!({
            "revision":revision,"node":destination,"review":review,"review_report":review_result["report_ref"],
            "previous_assignment":assignment,"previous_status":status,"previous_report":result["report_ref"],"previous_result":result,
            "findings":findings,"action":evidence_requests(findings)
        }),
    )?;
    Ok(())
}

/// Older stores can have collectors generated for other collectors. Follow only
/// recorded runtime repairs to a concrete execution node in this revision.
fn evidence_producer(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    source: &str,
) -> CoreResult<String> {
    let mut node = source;
    while let Some(parent) = node
        .strip_prefix("_evidence_")
        .and_then(|rest| rest.split_once('_'))
        .filter(|(cycle, _)| cycle.parse::<i64>().is_ok())
        .map(|(_, parent)| parent)
    {
        let recorded: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.fixes') f
             JOIN runtime_nodes n ON n.task_id=e.task_id AND n.node_id=?4
              AND n.revision=?2 AND n.stage='execution' AND n.result_json IS NOT NULL
             WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='REVIEW_CHANGES_REQUESTED'
               AND json_extract(e.payload_json,'$.revision')=?2 AND f.value=?3)",
            (task, revision, node, parent),
            |row| row.get(0),
        )?;
        if !recorded {
            break;
        }
        node = parent;
    }
    Ok(node.to_owned())
}

/// Current execution results that can bind an evidence finding. Repair references
/// may include earlier revisions and are a separate part of the review packet.
pub(super) fn evidence_finding_targets(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    scopes: &BTreeMap<String, Vec<String>>,
    references: &BTreeSet<String>,
    packet: &Value,
) -> CoreResult<BTreeMap<String, String>> {
    if packet
        .get("evidence_finding_revision")
        .is_some_and(|issued| issued.as_i64() != Some(revision))
    {
        return Ok(BTreeMap::new());
    }
    let mut statement = db.prepare(
        "SELECT node_id, json_extract(result_json,'$.report_ref') FROM runtime_nodes
         WHERE task_id=? AND revision=? AND stage='execution' AND status IN ('completed','failed')
         AND json_valid(result_json) AND json_type(result_json,'$.report_ref')='text'
         AND trim(json_extract(result_json,'$.report_ref'))!=''",
    )?;
    let rows = statement.query_map((task, revision), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut targets = BTreeMap::new();
    for row in rows {
        let (node, report) = row?;
        // A newly published/replaced result was not the evidence delivered in this
        // review packet. Legacy packets had no map and retain their original scope.
        if packet
            .get("evidence_finding_targets")
            .is_some_and(|issued| {
                issued.get(&node).and_then(Value::as_str) != Some(report.as_str())
            })
        {
            continue;
        }
        if scopes.contains_key(&node)
            || references.contains(&node)
            || packet["predecessor_reports"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|r| r["node"] == node)
        {
            targets.insert(node, report);
        }
    }
    Ok(targets)
}

/// A historical write proves a connection to this task, not ownership of today's
/// bytes. Only the coordinator can assess an unowned repair against those bytes.
fn historical_repair_for_replan(
    db: &Connection,
    task: &str,
    revision: i64,
    review: &str,
    finding: &Value,
) -> CoreResult<bool> {
    let (Some(node), Some([file])) = (
        finding["node"].as_str(),
        finding["files"].as_array().map(Vec::as_slice),
    ) else {
        return Ok(false);
    };
    let Some(path) = file.as_str().filter(|p| *p != "." && safe_finding_path(p)) else {
        return Ok(false);
    };
    if finding["type"] != "repair"
        || finding["cross_cutting"] != false
        || finding["fix"].as_str().is_none_or(|s| s.trim().is_empty())
        || finding.get("outputs").is_some()
    {
        return Ok(false);
    }
    // Use the exact packet sent to this review. A prior mention, a scope
    // prefix or membership in the file's author list is insufficient.
    Ok(db.query_row(
        "WITH packet AS (
            SELECT e.payload_json AS body FROM runtime_events e
            JOIN runtime_nodes r ON r.task_id=e.task_id AND r.revision=?2
              AND r.node_id=?3 AND r.stage='review'
              AND r.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
            WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='REVIEW_PACKET'
              AND json_extract(e.payload_json,'$.node')=?3 ORDER BY e.id DESC LIMIT 1
         ), files AS (
            SELECT f.value AS file FROM packet, json_each(body,'$.packet.changed_files.files') f
            WHERE json_extract(f.value,'$.path')=?4
         )
         SELECT count(*)=1 AND (SELECT count(*) FROM files)=1
         FROM files JOIN runtime_events w ON w.id=json_extract(file,'$.last_write.event_id')
           AND w.task_id=?1 AND w.actor='runtime'
           AND w.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
           AND json_extract(w.payload_json,'$.path')=?4
         JOIN trusted_channels c ON c.task_id=w.task_id
           AND c.channel_id=json_extract(w.payload_json,'$.channel_id')
         JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
           AND n.revision=json_extract(file,'$.last_write.revision') AND n.revision<?2
           AND n.node_id=?5 AND n.stage='execution' AND n.status='completed'
         WHERE json_extract(file,'$.last_write.node')=?5
           AND json_extract(file,'$.provenance')='write_receipt'
           AND json_extract(file,'$.required')=1
           AND NOT EXISTS(SELECT 1 FROM runtime_nodes current
             WHERE current.task_id=?1 AND current.revision=?2 AND current.node_id=?5)",
        (task, revision, review, path, node),
        |r| r.get(0),
    )?)
}

/// Validate finding references against the exact graph the reviewer is assigned.
pub fn finding_scope_errors(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    findings: &[Value],
    request_changes: bool,
) -> CoreResult<FindingScopeErrors> {
    let (revision, review): (i64, String) = db.query_row(
        "SELECT n.revision,n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.stage IN ('review','outcome_review')",
        (task, assignment),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if findings.is_empty() {
        return Ok(FindingScopeErrors {
            sprint_findings_required: request_changes
                && super::sprint_planning::is_plan_review(&review),
            ..FindingScopeErrors::default()
        });
    }
    let plan_keys = plan_finding_keys(db, task, &review)?;
    let scopes = if plan_keys.is_none() {
        effective_repair_scopes(db, task, revision)?
    } else {
        BTreeMap::new()
    };
    let packet: Option<String> = db.query_row(
        "SELECT json_extract(payload_json,'$.packet') FROM runtime_events
         WHERE task_id=? AND type='REVIEW_PACKET' AND json_extract(payload_json,'$.assignment_ref')=?
         ORDER BY id DESC LIMIT 1",
        (task, assignment),
        |r| r.get(0),
    ).optional()?.flatten();
    let advertised = packet
        .as_deref()
        .map(serde_json::from_str::<Value>)
        .transpose()?;
    let historical = advertised.as_ref().map_or_else(BTreeSet::new, |packet| {
        packet["finding_references"].as_array().map_or_else(
            || packet_reference_ids(packet),
            |nodes| {
                nodes
                    .iter()
                    .filter_map(|node| node.as_str().map(str::to_owned))
                    .collect()
            },
        )
    });
    let targets = if plan_keys.is_none() && findings.iter().any(evidence_finding) {
        evidence_finding_targets(
            db,
            task,
            revision,
            &scopes,
            &historical,
            advertised.as_ref().unwrap_or(&Value::Null),
        )?
    } else {
        BTreeMap::new()
    };
    let allowed = || match &plan_keys {
        Some(keys) => keys.iter().cloned().collect::<Vec<_>>().join(", "),
        None => scopes
            .keys()
            .chain(&historical)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
            .join(", "),
    };
    let mut errors = FindingScopeErrors::default();
    for (index, finding) in findings.iter().enumerate() {
        let label = format!("finding {}", index + 1);
        if finding.get("type").is_some()
            && !matches!(finding["type"].as_str(), Some("repair" | "evidence"))
        {
            errors
                .references
                .push(format!("{label}: type must be repair or evidence"));
            continue;
        }
        let Some(node) = finding["node"].as_str().filter(|n| !n.trim().is_empty()) else {
            errors
                .references
                .push(format!("{label}: node must name one of {}", allowed()));
            continue;
        };
        if plan_keys.is_none() && evidence_finding(finding) && !targets.contains_key(node) {
            let ids = targets.keys().cloned().collect::<Vec<_>>().join(", ");
            let ids = if ids.is_empty() { "(none)" } else { &ids };
            errors.references.push(format!("{label} ({node}): no bindable execution result for this node in revision {revision}. Evidence finding targets: {ids}. Describe the unfinished goal in the review report. If another role must finish it before you can review it, use verdict INCOMPLETE with not_covered (item, blocker=other_role_work, reason)."));
            continue;
        }
        if let Some(evidence) = finding.get("evidence_files") {
            if !evidence.as_array().is_some_and(|paths| {
                paths
                    .iter()
                    .all(|value| value.as_str().is_some_and(safe_finding_path))
            }) {
                errors.references.push(format!(
                    "{label} ({node}): evidence_files must list safe project-relative paths"
                ));
            }
        }
        if evidence_finding(finding) {
            if plan_keys.is_some() {
                errors.references.push(format!(
                    "{label}: execution evidence must name a node in the current review packet"
                ));
                continue;
            }
            if finding["files"]
                .as_array()
                .is_none_or(|files| !files.is_empty())
                || finding["cross_cutting"] != false
                || finding["fix"]
                    .as_str()
                    .is_none_or(|fix| fix.trim().is_empty())
            {
                errors.references.push(format!("{label} ({node}): describe the missing observations in fix, with files=[] and cross_cutting=false"));
                continue;
            }
            if finding.get("outputs").is_some() {
                errors.references.push(format!(
                    "{label} ({node}): evidence findings cannot request typed output ownership"
                ));
                continue;
            }
            if let Some(republish) = finding.get("republish") {
                let values: Vec<crate::deliverables::Output> = republish
                    .as_array()
                    .filter(|items| {
                        !items.is_empty() && items.len() <= crate::deliverables::MAX_ITEMS
                    })
                    .ok_or_else(|| CoreError::Refused("review_finding_republish"))
                    .and_then(|_| {
                        serde_json::from_value(republish.clone()).map_err(CoreError::from)
                    })?;
                let raw: String = db.query_row(
                    "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                    [task],
                    |row| row.get(0),
                )?;
                let plan: Value = serde_json::from_str(&raw)?;
                let bindings = plan["typed_output_bindings"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                for output in values {
                    let owned = bindings.iter().any(|binding| {
                        binding_matches(binding, &output)
                            && binding["node"]
                                .as_str()
                                .is_some_and(|owner| owner == node || base_node(owner) == node)
                    });
                    if !owned {
                        errors.references.push(format!(
                            "{label} ({node}): republish outputs must be owned by the named execution node"
                        ));
                    }
                }
            }
            let raw: Option<String> = db
                .query_row(
                    "SELECT result_json FROM runtime_nodes WHERE task_id=? AND revision=?
                 AND node_id=? AND stage='execution' AND result_json IS NOT NULL",
                    (task, revision, node),
                    |row| row.get(0),
                )
                .optional()?;
            let Some(raw) = raw else {
                errors.references.push(format!(
                    "{label} ({node}): the current execution node has no recorded result"
                ));
                continue;
            };
            let result: Value = serde_json::from_str(&raw)?;
            if let Some(reference) = finding.get("report_ref") {
                if reference.as_str().is_none_or(|id| id.trim().is_empty())
                    || reference != &result["report_ref"]
                {
                    errors.references.push(format!(
                        "{label} ({node}): report_ref must identify this node's report"
                    ));
                }
            }
            if let Some(reference) = finding.get("check_id") {
                let matches = result["checks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|check| {
                        &check["tool_call_ref"] == reference || &check["name"] == reference
                    })
                    .take(2)
                    .count();
                if reference.as_str().is_none_or(|id| id.trim().is_empty()) || matches != 1 {
                    errors.references.push(format!(
                        "{label} ({node}): check_id must uniquely identify a check on this node"
                    ));
                }
            }
            continue;
        }
        if finding.get("report_ref").is_some() || finding.get("check_id").is_some() {
            errors.references.push(format!(
                "{label} ({node}): report_ref and check_id are for execution evidence findings"
            ));
        }
        let execution_base = match &plan_keys {
            Some(keys) if keys.contains(node) => None,
            Some(_) => {
                errors.references.push(format!(
                    "{label}: unknown plan item {node}; allowed plan items: {}",
                    allowed()
                ));
                continue;
            }
            None => {
                let base = if scopes.contains_key(node) || historical.contains(node) {
                    repair_base(db, task, revision, node, &scopes)?
                } else {
                    None
                };
                let Some(base) = base else {
                    errors.references.push(format!(
                        "{label}: unknown node {node}; allowed plan nodes: {}",
                        allowed()
                    ));
                    continue;
                };
                Some(base)
            }
        };
        if finding.get("republish").is_some() {
            errors.references.push(format!(
                "{label} ({node}): republish is only allowed on evidence findings"
            ));
            continue;
        }
        if let Some(selected) = finding.get("outputs") {
            let values: Vec<crate::deliverables::Output> = selected
                .as_array()
                .filter(|items| !items.is_empty() && items.len() <= crate::deliverables::MAX_ITEMS)
                .ok_or_else(|| CoreError::Refused("review_finding_outputs"))
                .and_then(|_| serde_json::from_value(selected.clone()).map_err(CoreError::from))?;
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [task],
                |row| row.get(0),
            )?;
            let plan: Value = serde_json::from_str(&raw)?;
            let bindings = plan["typed_output_bindings"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            for output in values {
                let owned = bindings.iter().any(|binding| {
                    binding_matches(binding, &output)
                        && binding["node"]
                            .as_str()
                            .is_some_and(|owner| owner == node || base_node(owner) == node)
                });
                if !owned {
                    errors.references.push(format!(
                        "{label} ({node}): outputs must be owned by the named execution node"
                    ));
                }
            }
        }
        let required = if execution_base.is_some() {
            "a non-empty array"
        } else {
            "an array"
        };
        let Some(files) = finding["files"]
            .as_array()
            .filter(|files| execution_base.is_none() || !files.is_empty())
        else {
            errors
                .references
                .push(format!("{label} ({node}): files must be {required}"));
            continue;
        };
        if plan_keys.is_some()
            && finding["fix"]
                .as_str()
                .is_none_or(|fix| fix.trim().is_empty())
        {
            errors
                .references
                .push(format!("{label} ({node}): describe the required fix"));
        }
        let cross_cutting = finding["cross_cutting"] == true;
        let scope = execution_base.and_then(|base| {
            repair_target(base, &scopes, files.iter().filter_map(Value::as_str))
                .and_then(|target| scopes.get(target))
        });
        for file in files {
            let Some(path) = file.as_str().filter(|path| safe_finding_path(path)) else {
                errors.references.push(format!(
                    "{label} ({node}): every file must be a safe project-relative path"
                ));
                continue;
            };
            if execution_base.is_none()
                || cross_cutting
                || scope.is_some_and(|scope| scope.iter().any(|entry| matches(path, entry)))
            {
                continue;
            }
            let candidates: Vec<_> = scopes
                .iter()
                .filter(|(_, paths)| paths.iter().any(|entry| matches(path, entry)))
                .map(|(id, _)| id.as_str())
                .collect();
            if request_changes
                && candidates.is_empty()
                && historical_repair_for_replan(db, task, revision, &review, finding)?
            {
                continue;
            }
            let hint = match candidates.as_slice() {
                // The defect is real even when no current node owns its files: it must
                // stay a structured finding (never move it into the summary only).
                [] => "no current repair node covers this path; keep this defect as a finding and set cross_cutting to true (keep node, files and fix) so the runtime retains it complete and asks the coordinator to replan its repair".to_owned(),
                [id] => format!("matching current repair node: {id}"),
                _ => format!("matching current repair nodes: {}", candidates.join(", ")),
            };
            let detail = match scope {
                Some(paths) => format!("is outside the effective scope [{}]", paths.join(", ")),
                None => "does not identify a unique current plan scope".to_owned(),
            };
            errors
                .files
                .push(format!("{label} ({node}): {path} {detail} ({hint})"));
        }
    }
    Ok(errors)
}

pub(super) fn packet_reference_ids(packet: &Value) -> BTreeSet<String> {
    let files = packet["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten();
    files
        .clone()
        .map(|file| &file["last_write"]["node"])
        .chain(files.flat_map(|file| file["by"].as_array().into_iter().flatten()))
        .chain(
            packet["predecessor_reports"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|report| &report["node"]),
        )
        .chain(
            packet["previous_review"]["findings"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|finding| &finding["node"]),
        )
        .chain(
            packet["finding_references"]
                .as_array()
                .into_iter()
                .flatten(),
        )
        .filter_map(|node| node.as_str().map(str::to_owned))
        .collect()
}

pub(super) fn packet_finding_references(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    packet: &Value,
    active: &BTreeMap<String, Vec<String>>,
) -> CoreResult<BTreeSet<String>> {
    let mut ids = active.keys().cloned().collect::<BTreeSet<_>>();
    for node in packet_reference_ids(packet) {
        if repair_base(db, task, revision, &node, active)?.is_some() {
            ids.insert(node);
        }
    }
    Ok(ids)
}

fn safe_finding_path(path: &str) -> bool {
    path == "."
        || (!path.contains(['\\', '\0'])
            && !path.trim().is_empty()
            && path.split('/').all(|part| {
                !matches!(
                    part,
                    "" | "."
                        | ".."
                        | ".git"
                        | ".cortex"
                        | ".cortex-dev"
                        | ".cortex-dev-owner.json"
                        | ".cortex-workspace-dev.json"
                )
            }))
}

fn plan_finding_keys(
    db: &rusqlite::Connection,
    task: &str,
    review: &str,
) -> CoreResult<Option<BTreeSet<String>>> {
    if !super::sprint_planning::is_plan_review(review) {
        return Ok(None);
    }
    let revision_review = super::sprint_impact::is_revision_review(review);
    let (scheduled, submitted, event_field, items) = if revision_review {
        (
            "SPRINT_REVISION_REVIEW_SCHEDULED",
            super::sprint_impact::SUBMITTED,
            "$.submitted_event",
            "changes",
        )
    } else {
        (
            "SPRINT_PLAN_REVIEW_SCHEDULED",
            super::sprint_planning::SUBMITTED,
            "$.plan_event",
            "tasks",
        )
    };
    let payload: String = db.query_row(
        "SELECT s.payload_json FROM runtime_events r JOIN runtime_events s
         ON s.id=json_extract(r.payload_json,?1) AND s.task_id=r.task_id AND s.type=?2
         WHERE r.task_id=?3 AND r.type=?4 AND json_extract(r.payload_json,'$.node')=?5",
        (event_field, submitted, task, scheduled, review),
        |r| r.get(0),
    )?;
    let payload: Value = serde_json::from_str(&payload)?;
    Ok(Some(
        payload[items]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let key = if revision_review && item["op"] != "add" {
                    "member_id"
                } else {
                    "key"
                };
                item[key].as_str().map(str::to_owned)
            })
            .collect(),
    ))
}

/// Return the original branch for a current node or an exact retained reference.
fn repair_base<'a>(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    node: &'a str,
    scopes: &BTreeMap<String, Vec<String>>,
) -> CoreResult<Option<&'a str>> {
    if scopes.contains_key(node) {
        return Ok(Some(node));
    }
    let base = base_node(node);
    if base == "_consultation" {
        return Ok(None);
    }
    let retained: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND node_id=?
         AND (revision<? OR (revision=? AND ?)) AND stage='execution')",
        (task, node, revision, revision, base != node),
        |r| r.get(0),
    )?;
    Ok(retained.then_some(base))
}

fn repair_target<'a, 'path>(
    base: &str,
    scopes: &'a BTreeMap<String, Vec<String>>,
    paths: impl Iterator<Item = &'path str> + Clone,
) -> Option<&'a str> {
    if let Some((id, _)) = scopes.get_key_value(base) {
        return Some(id);
    }
    let mut candidates = scopes.iter().filter(|(_, scope)| {
        paths
            .clone()
            .all(|path| scope.iter().any(|allowed| matches(path, allowed)))
    });
    let (id, _) = candidates.next()?;
    candidates.next().is_none().then_some(id)
}

/// Assign every file of a finding to the current branches that own it at plan time.
/// A local finding gives each file to one branch: the preferred branch (the
/// finding's own) when its scope covers the file, otherwise the first branch whose
/// scope does. A cross-cutting finding gives each file to every branch whose scope
/// covers it. None when a file has no owner.
fn file_owners<'a>(
    preferred: Option<&str>,
    scopes: &'a BTreeMap<String, Vec<String>>,
    files: &[&str],
    cross_cutting: bool,
) -> Option<BTreeMap<&'a str, Vec<String>>> {
    let mut owners: BTreeMap<&'a str, Vec<String>> = BTreeMap::new();
    for file in files {
        let covers = |scope: &[String]| scope.iter().any(|allowed| matches(file, allowed));
        let selected: Vec<&'a str> = if cross_cutting {
            scopes
                .iter()
                .filter(|(_, scope)| covers(scope))
                .map(|(id, _)| id.as_str())
                .collect()
        } else {
            preferred
                .and_then(|id| scopes.get_key_value(id))
                .filter(|(_, scope)| covers(scope))
                .or_else(|| scopes.iter().find(|(_, scope)| covers(scope)))
                .map(|(id, _)| id.as_str())
                .into_iter()
                .collect()
        };
        if selected.is_empty() {
            return None;
        }
        for owner in selected {
            owners.entry(owner).or_default().push((*file).to_owned());
        }
    }
    Some(owners)
}

/// Snapshot of the current execution branches. Review and verification use
/// the same scopes for ownership and dispatch, and preserve the original
/// dependency order between affected branches even across retained nodes.
pub(super) struct RepairGraph {
    rows: Vec<RepairRow>,
    scopes: BTreeMap<String, Vec<String>>,
    parents: BTreeMap<String, Vec<String>>,
}

impl RepairGraph {
    pub(super) fn load(db: &Connection, task: &str, revision: i64) -> CoreResult<(Value, Self)> {
        let (plan, rows) = repair_rows(db, task, revision)?;
        let scopes = repair_scopes(db, task, &rows)?;
        let mut parents = BTreeMap::new();
        for (id, _, _, deps, _) in &rows {
            parents.insert(id.clone(), strings(&serde_json::from_str::<Value>(deps)?)?);
        }
        Ok((
            plan,
            Self {
                rows,
                scopes,
                parents,
            },
        ))
    }

    pub(super) fn verification_owners(
        &self,
        files: &[String],
    ) -> Option<BTreeMap<&str, Vec<String>>> {
        if files.is_empty() || files.iter().any(|p| !safe_finding_path(p)) {
            return None;
        }
        let paths = files.iter().map(String::as_str).collect::<Vec<_>>();
        file_owners(None, &self.scopes, &paths, false)
    }

    pub(super) fn dependencies<T>(
        &self,
        id: &str,
        cycle: i64,
        affected: &BTreeMap<String, T>,
    ) -> Vec<String> {
        let mut ancestors = BTreeSet::new();
        let mut pending = self.parents[id].clone();
        while let Some(p) = pending.pop() {
            if ancestors.insert(p.clone()) {
                pending.extend(self.parents.get(&p).cloned().unwrap_or_default());
            }
        }
        self.rows
            .iter()
            .filter(|(parent, ..)| ancestors.contains(parent) && affected.contains_key(parent))
            .map(|(parent, ..)| format!("_fix_{cycle}_{parent}"))
            .collect()
    }

    pub(super) fn branch(&self, id: &str) -> CoreResult<(&str, &[String])> {
        let (_, role, ..) = self
            .rows
            .iter()
            .find(|(node, ..)| node == id)
            .ok_or(CoreError::Refused("execution_nodes_missing"))?;
        Ok((role, &self.scopes[id]))
    }
}

#[test]
fn targeted_repairs_preserve_only_affected_dependencies() -> CoreResult<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        r#"CREATE TABLE runtime_tasks(task_id,plan_json);
        CREATE TABLE runtime_nodes(task_id,revision,node_id,role,scope_json,dependencies_json,assignment_ref,stage);
        INSERT INTO runtime_tasks VALUES ('t','{"tasks":[{"id":"api"},{"id":"impl"},{"id":"docs"},{"id":"tests"}]}');
        INSERT INTO runtime_nodes VALUES
            ('t',1,'api','worker-general','["api"]','[]',NULL,'execution'),
            ('t',1,'impl','worker-general','["src"]','["api"]',NULL,'execution'),
            ('t',1,'docs','worker-general','["docs"]','["api"]',NULL,'execution'),
            ('t',1,'tests','worker-general','["tests"]','["impl"]',NULL,'execution'),
            ('t',1,'_fix_1_api','worker-general','["."]','[]',NULL,'execution');"#,
    )?;
    let (_, graph) = RepairGraph::load(&db, "t", 1)?;
    let files = vec![String::from("api/types.rs"), String::from("tests/check.rs")];
    let result = json!({"findings":[{"node":"api","files":files,"fix":"update contract"}]});
    let review = repair_routes(&db, "t", 1, 2, &result, &graph.scopes)?;
    assert_eq!(review.fallback, None);
    let verification = graph
        .verification_owners(&files)
        .unwrap()
        .into_iter()
        .map(|(id, files)| (id.to_owned(), files))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        verification.keys().map(String::as_str).collect::<Vec<_>>(),
        ["api", "tests"]
    );
    assert!(review.grouped.keys().eq(verification.keys()));
    assert_eq!(
        graph.dependencies("tests", 2, &review.grouped),
        ["_fix_2_api"]
    );
    assert_eq!(
        graph.dependencies("tests", 2, &verification),
        ["_fix_2_api"]
    );
    assert!(graph.dependencies("api", 2, &verification).is_empty());
    assert!(graph
        .dependencies("tests", 2, &BTreeMap::from([("tests".into(), ())]))
        .is_empty());
    assert!(graph.verification_owners(&["unowned.rs".into()]).is_none());
    assert!(graph
        .verification_owners(&["api/../outside".into()])
        .is_none());
    Ok(())
}

/// The routing a runtime-created repair of `id` inherits: the original node's domain
/// and route context, with a focused documentation or testing specialty when the
/// repair names only such files. File classes distinguish focused
/// documentation/testing repairs from the original work's domain without introducing
/// another worker role; product code named on a testing or writing node goes to a
/// developer. `source` names the runtime decision in `competency_decision_source`.
pub(super) fn repair_routing(
    plan: &Value,
    id: &str,
    role: &str,
    scope: &[String],
    files: &[String],
    source: &str,
) -> Value {
    let docs = |p: &String| p.starts_with("docs/") || p == "docs" || p.ends_with(".md");
    let tests = |p: &String| p.starts_with("tests/") || p == "tests";
    let original = super::plan::node_routing(plan, id);
    let support_work = matches!(original["work_kind"].as_str(), Some("testing" | "writing"))
        || matches!(
            original["competencies"].as_array().map(Vec::as_slice),
            Some([module]) if module == "testing" || module == "documentation"
        );
    let some = !files.is_empty();
    let specialty = if some && files.iter().all(docs) {
        "worker-technical-writer"
    } else if some && files.iter().all(|p| crate::strategy::test_file(p)) {
        "worker-qa-engineer"
    } else if some
        && (read_only(role, "execution")
            || ["worker-qa-engineer", "worker-technical-writer"].contains(&role)
            || support_work)
    {
        crate::strategy::fix_role(files)
    } else if !read_only(role, "execution") {
        role
    } else if scope.iter().all(docs) {
        "worker-technical-writer"
    } else if scope.iter().all(tests) {
        "worker-qa-engineer"
    } else {
        "worker-backend-dev"
    };
    // Retain the original work's domain and route context on its fix.
    let mut inherited = super::plan::routing_fields(&original);
    if let Some((_, competencies)) = super::plan::legacy_profile(specialty)
        .filter(|_| specialty != role || original.get("competencies").is_none())
    {
        inherited["competencies"] = json!(competencies);
        if specialty != role || inherited.get("work_kind").is_none() {
            inherited["work_kind"] = json!(crate::scheduler::role_kind(specialty));
        }
    } else if let Some(competencies) = original.get("competencies") {
        inherited["competencies"] = competencies.clone();
        if let Some(reason) = original.get("base_sufficiency_reason") {
            inherited["base_sufficiency_reason"] = reason.clone();
        }
    }
    if inherited.get("competencies").is_some() {
        inherited["competency_decision_source"] = json!(source);
    }
    inherited
}

/// Keep the submitted source bound to its original revision while projecting
/// the branches whose current scope could receive a repair.
pub(super) fn finding_routes(
    db: &rusqlite::Connection,
    task: &str,
    source_review_revision: i64,
    current_revision: i64,
    findings: &[Value],
) -> CoreResult<Vec<Value>> {
    let scopes = effective_repair_scopes(db, task, current_revision)?;
    let mut routes = Vec::new();
    for (index, finding) in findings.iter().enumerate() {
        let Some(node) = finding["node"].as_str() else {
            continue;
        };
        let origin: Option<i64> = db.query_row(
            "SELECT max(revision) FROM runtime_nodes WHERE task_id=? AND node_id=?
             AND stage='execution' AND revision<=?",
            (task, node, source_review_revision),
            |r| r.get(0),
        )?;
        if evidence_finding(finding) {
            let current = origin == Some(current_revision);
            routes.push(json!({"finding_index":index,"source_node":node,
                "source_revision":origin,"current_plan_nodes":if current {json!([node])} else {json!([])},
                "evidence_only":true}));
            continue;
        }
        let paths = finding["files"]
            .as_array()
            .into_iter()
            .flatten()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
        let mut current = Vec::new();
        if origin.is_some() && !paths.is_empty() && paths.iter().all(|path| safe_finding_path(path))
        {
            // The same per-file plan-time owners the repair routing uses.
            let preferred = repair_target(base_node(node), &scopes, paths.iter().copied());
            let cross_cutting = finding["cross_cutting"] == true;
            if let Some(owners) = file_owners(preferred, &scopes, &paths, cross_cutting) {
                current.extend(owners.into_keys());
            }
        }
        routes.push(
            json!({"finding_index":index,"source_node":node,"source_revision":origin,
            "current_plan_nodes":current}),
        );
    }
    Ok(routes)
}

type RepairRow = (String, String, String, String, Option<String>);

/// Effective scopes of the concrete execution nodes that can receive a
/// review repair. This is the single source used by packets, validation and
/// route projection; proposal/consultation nodes are intentionally excluded.
pub(super) fn effective_repair_scopes(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
) -> CoreResult<BTreeMap<String, Vec<String>>> {
    repair_scopes(db, task, &repair_rows(db, task, revision)?.1)
}

fn repair_scopes(
    db: &Connection,
    task: &str,
    rows: &[RepairRow],
) -> CoreResult<BTreeMap<String, Vec<String>>> {
    let mut scopes = BTreeMap::new();
    for (node, _, scope, _, assignment) in rows {
        scopes.insert(
            node.clone(),
            effective_scope_tx(db, task, assignment.as_deref(), scope)?,
        );
    }
    Ok(scopes)
}

fn repair_rows(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
) -> CoreResult<(Value, Vec<RepairRow>)> {
    let plan: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let plan: Value = serde_json::from_str(plan.as_deref().unwrap_or("{}"))?;
    let planned = plan["tasks"].as_array().map(|nodes| {
        nodes
            .iter()
            .filter_map(|node| node["id"].as_str())
            .collect::<BTreeSet<_>>()
    });
    let rows = db
        .prepare(
            "SELECT node_id,role,scope_json,dependencies_json,assignment_ref FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='execution' ORDER BY rowid",
        )?
        .query_map((task, revision), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })?
        .collect::<Result<Vec<RepairRow>, _>>()?
        .into_iter()
        .filter(|(id, ..)| {
            planned.as_ref().map_or(!id.starts_with('_'), |ids| {
                ids.contains(id.as_str()) && id != "_consultation"
            })
        })
        .collect();
    Ok((plan, rows))
}
fn strings(v: &Value) -> CoreResult<Vec<String>> {
    v.as_array()
        .ok_or(CoreError::Refused("invalid_review_findings"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or(CoreError::Refused("invalid_review_findings"))
        })
        .collect()
}
/// Why a review could not cover one part of the change itself. These are the only
/// dead ends: anything else the reviewer can still do inside its own assignment.
pub const COVERAGE_BLOCKERS: &[&str] = &[
    "missing_access",
    "owner_decision",
    "other_role_work",
    "tool_unavailable",
];
/// The same categories are the dead ends a worker may name for a failed assignment.
pub fn valid_blocker(kind: &Value) -> bool {
    kind.as_str()
        .is_some_and(|k| COVERAGE_BLOCKERS.contains(&k))
}
/// The `not_covered` parts of an INCOMPLETE review that name no dead end. The
/// reviewer can still cover them, so the result is not final: the runtime refuses
/// it with exactly these items and the same review session continues.
pub fn unfinished_coverage(result: &Value) -> Vec<String> {
    if !result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("INCOMPLETE"))
    {
        return Vec::new();
    }
    result["not_covered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|gap| !valid_blocker(&gap["blocker"]))
        .map(|gap| gap["item"].as_str().unwrap_or("").to_owned())
        .collect()
}
/// Parts an INCOMPLETE review declared blocked by a dead end, by their item text.
pub fn blocked_items(result: &Value) -> BTreeSet<String> {
    if !result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("INCOMPLETE"))
    {
        return BTreeSet::new();
    }
    result["not_covered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|gap| valid_blocker(&gap["blocker"]))
        // A registered manual check never accounts for a file or report read.
        .filter(|gap| gap.get("check_id").is_none())
        .filter_map(|gap| gap["item"].as_str().map(str::to_owned))
        .collect()
}
/// A BLOCK must name the confirmed problems that block.
pub fn block_without_findings(result: &Value) -> bool {
    result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("BLOCK"))
        && result["findings"].as_array().is_none_or(Vec::is_empty)
}
/// Any concrete finding of an INCOMPLETE review is repaired first, a cross-cutting
/// one included (it takes the conservative fix of every plan task); the fresh
/// review after the fix covers the new bytes. An INCOMPLETE review with findings
/// never reaches verification.
fn actionable_findings(result: &Value) -> bool {
    let Some(findings) = result["findings"].as_array() else {
        return false;
    };
    !findings.is_empty()
        && findings.iter().all(|finding| {
            finding.is_object()
                && finding["fix"]
                    .as_str()
                    .is_some_and(|fix| !fix.trim().is_empty())
                && finding["files"]
                    .as_array()
                    .is_some_and(|files| !files.is_empty() || evidence_finding(finding))
        })
}
/// The first plan revision of the current task lineage: the one after the newest
/// reopen, or the first revision when the task was never reopened. Budgets and
/// no-progress checks that span revisions count from here, never from a plan
/// acceptance or a continuation.
pub(crate) fn lineage_start_tx(db: &rusqlite::Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT json_extract(payload_json,'$.revision')+1 FROM runtime_events
           WHERE task_id=? AND type='TASK_REOPENED' ORDER BY id DESC LIMIT 1),0)",
        [task],
        |r| r.get(0),
    )?)
}
/// The id of the newest event that starts a fresh window for repeat detection: a
/// reopen or an owner message (0 when there is none).
pub(crate) fn repeat_window_tx(db: &rusqlite::Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type IN ('TASK_REOPENED','USER_STEERING')",
        [task],
        |r| r.get(0),
    )?)
}
/// A stable loop key: the digest of `kind`, the node without its fix-round prefix
/// and the normalized subject.
pub(crate) fn loop_key(kind: &str, node: &str, subject: &str) -> String {
    let base = base_node(node);
    let base = if base.starts_with("_review_") {
        "_review"
    } else {
        base
    };
    crate::digest(format!("{kind}|{base}|{}", normalize_text(subject)).as_bytes())
}

fn base_node(node: &str) -> &str {
    let mut base = node;
    while let Some(rest) = base.strip_prefix("_fix_") {
        base = rest.split_once('_').map_or(rest, |(_, r)| r);
    }
    base
}

fn repair_output_binding_target(node: &str) -> Option<&str> {
    node.strip_prefix("_fix_")
        .or_else(|| node.strip_prefix("_evidence_"))
        .and_then(|rest| rest.split_once('_').map(|(_, base)| base))
}

fn repair_rebinds_output(node: &str, original: &str) -> bool {
    node.starts_with("_fix_") && repair_output_binding_target(node) == Some(original)
}

/// Publication authority of a runtime-created review repair, resolved from its
/// verified lineage when its typed publication names an output the plan still binds
/// to its original producer.
///
/// A reviewer who asks for a document repair need not repeat the typed output claim
/// (`outputs`); without this the repair publishes an untyped copy and the
/// authoritative deliverable stays stale. Authority is granted only for the exact
/// outputs the repair publishes and only when all of these hold: the assignment is a
/// `_fix_` node of the current revision that a recorded `REVIEW_CHANGES_REQUESTED`
/// scheduled; its original producer completed; every published output is bound to that
/// producer or to one of its earlier repairs; and no other repair of that producer is
/// still open (a concurrent replacement). Any other claim keeps the refusal. The
/// binding moves to the repair (`TYPED_OUTPUT_AUTHORITY_RESOLVED`), so a replay finds
/// it already owned. Returns whether the binding now belongs to the repair.
pub fn resolve_repair_output_authority(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    artifacts: &Value,
) -> CoreResult<bool> {
    let node: Option<(i64, String)> = db
        .query_row(
            "SELECT n.revision,n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.stage='execution'",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((revision, node)) = node else {
        return Ok(false);
    };
    if evidence_continuation(db, task, revision, &node)?.is_some() {
        return Ok(false);
    }
    let Some(base) = repair_output_binding_target(&node)
        .filter(|_| node.starts_with("_fix_"))
        .map(str::to_owned)
    else {
        return Ok(false);
    };
    let scheduled: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.fixes') f
         WHERE e.task_id=? AND e.type='REVIEW_CHANGES_REQUESTED'
         AND json_extract(e.payload_json,'$.revision')=? AND f.value=?)",
        (task, revision, &node),
        |r| r.get(0),
    )?;
    let producer_done: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?
         AND stage='execution' AND status='completed')",
        (task, revision, &base),
        |r| r.get(0),
    )?;
    if !scheduled || !producer_done {
        return Ok(false);
    }
    let requested: Vec<crate::deliverables::Output> = artifacts
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry.get("kind").is_some())
        .map(crate::deliverables::artifact)
        .collect::<Option<_>>()
        .unwrap_or_default();
    if requested.is_empty() {
        return Ok(false);
    }
    let raw: String = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let mut plan: Value = serde_json::from_str(&raw)?;
    let Some(bindings) = plan
        .get_mut("typed_output_bindings")
        .and_then(Value::as_array_mut)
    else {
        return Ok(false);
    };
    let mut moved = Vec::new();
    for output in &requested {
        let Some(binding) = bindings
            .iter_mut()
            .find(|binding| binding_matches(binding, output))
        else {
            return Ok(false);
        };
        let owner = binding["node"].as_str().unwrap_or_default().to_owned();
        if owner == node {
            continue;
        }
        if base_node(&owner) != base {
            return Ok(false);
        }
        if owner.starts_with("_fix_") {
            // A concurrent replacement: another repair of this producer still holds it.
            let open: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?
                 AND stage='execution' AND status IN ('pending','running'))",
                (task, revision, &owner),
                |r| r.get(0),
            )?;
            if open {
                return Ok(false);
            }
        }
        binding["node"] = json!(node);
        moved.push(json!({"output":output,"from":owner}));
    }
    if moved.is_empty() {
        return Ok(false);
    }
    db.execute(
        "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
        (plan.to_string(), task),
    )?;
    event_tx(
        db,
        task,
        "TYPED_OUTPUT_AUTHORITY_RESOLVED",
        json!({"assignment_ref":assignment,"node":node,"source":base,"revision":revision,"outputs":moved}),
    )?;
    Ok(true)
}
/// Lowercased text with whitespace collapsed.
pub(crate) fn normalize_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
/// A dead-end item's name without the reviewer's detail: `change_set (host could not …)`
/// and `change_set: changed paths …` both name `change_set`.
pub fn dead_end_item(item: &str) -> String {
    let end = [item.find(" ("), item.find(": ")]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(item.len());
    item[..end]
        .trim()
        .chars()
        .take(160)
        .collect::<String>()
        .to_lowercase()
}
/// The file names a dead-end item or decision text mentions: the last component of
/// every path-like token (`a/b/c.json, d.json and e/f.mjs` names `c.json`, `d.json`
/// and `f.mjs`), lowercased. Rewording an item ("the three twins" split into one item
/// per file) keeps its names.
pub(crate) fn named_files(text: &str) -> BTreeSet<String> {
    text.split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '(' | ')' | '`' | '"' | '\''))
        .map(|t| t.trim_matches(|c: char| matches!(c, '.' | ':' | '[' | ']' | '«' | '»')))
        .filter(|t| {
            t.contains('/')
                || t.rsplit_once('.').is_some_and(|(stem, ext)| {
                    !stem.is_empty()
                        && (1..=5).contains(&ext.len())
                        && ext.chars().all(|c| c.is_ascii_alphanumeric())
                        && ext.chars().any(|c| c.is_ascii_alphabetic())
                })
        })
        .filter_map(|t| t.trim_end_matches('/').rsplit('/').next())
        .filter(|t| t.len() > 2 && !t.starts_with("pq_"))
        .map(str::to_lowercase)
        .collect()
}
/// Owner question ids (`pq_` and 32 hexadecimal digits) cited in `text`.
pub(crate) fn cited_questions(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("pq_") {
        let id: String = rest[at + 3..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if id.len() == 32 {
            out.push(format!("pq_{id}"));
        }
        rest = &rest[at + 3..];
    }
    out
}
/// The owner's recorded answer text to question `id`, when it was answered.
pub(crate) fn answer_text_tx(
    db: &rusqlite::Connection,
    task: &str,
    id: &str,
) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT coalesce(answer_text,'') FROM pending_questions WHERE task_id=? AND id=? AND status='answered'",
            (task, id),
            |r| r.get(0),
        )
        .optional()?)
}
/// The answer to the first owner question answered after event `after`: its text,
/// or an empty string when the answer event names no recorded answer text.
pub(crate) fn answer_after_tx(
    db: &rusqlite::Connection,
    task: &str,
    after: i64,
) -> CoreResult<Option<String>> {
    let id: Option<Option<String>> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.question_id') FROM runtime_events WHERE task_id=? AND id>?
             AND type IN ('USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED') ORDER BY id LIMIT 1",
            (task, after),
            |r| r.get(0),
        )
        .optional()?;
    let Some(id) = id else { return Ok(None) };
    Ok(Some(match id {
        Some(id) => answer_text_tx(db, task, &id)?.unwrap_or_default(),
        None => String::new(),
    }))
}
/// Whether an `owner_decision` dead end of a review is one the owner already decided,
/// and the owner's answer when so. It is decided when its text cites an owner question
/// that was answered, or when an earlier review of this task (since the newest reopen
/// or owner message) routed the same item as an `owner_decision` dead end and an owner
/// answer followed. The same item is matched after rewording: the same item name
/// without the reviewer's detail ([`dead_end_item`]), or only file names the earlier
/// decided items already named ([`named_files`]); owner store 2026-11-21: three
/// generated twins routed as one item were split into one item per file by the next
/// review, and the owner was asked again.
pub fn decided_owner_item_tx(
    db: &rusqlite::Connection,
    task: &str,
    item: &str,
    reason: &str,
) -> CoreResult<Option<String>> {
    if item.trim().is_empty() {
        return Ok(None);
    }
    for id in cited_questions(&format!("{item}\n{reason}")) {
        if let Some(answer) = answer_text_tx(db, task, &id)? {
            return Ok(Some(answer));
        }
    }
    let since = repeat_window_tx(db, task)?;
    let rows = db
        .prepare(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_DEAD_END_ROUTED'
             AND id>? AND json_valid(payload_json) ORDER BY id DESC LIMIT 64",
        )?
        .query_map((task, since), |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let name = dead_end_item(item);
    let files = named_files(item);
    let mut decided_files = BTreeSet::new();
    let mut answer = None;
    for (id, raw) in rows {
        let Some(found) = answer_after_tx(db, task, id)? else {
            continue;
        };
        let event: Value = serde_json::from_str(&raw)?;
        for b in event["blocked"].as_array().into_iter().flatten() {
            if b["blocker"] != "owner_decision" {
                continue;
            }
            let earlier = b["item"].as_str().unwrap_or_default();
            if !earlier.trim().is_empty() && dead_end_item(earlier) == name {
                return Ok(Some(found));
            }
            decided_files.extend(named_files(earlier));
            answer.get_or_insert_with(|| found.clone());
        }
    }
    if !files.is_empty() && files.is_subset(&decided_files) {
        return Ok(answer);
    }
    Ok(None)
}
/// Review refusal codes caused by the project changing under a running review.
pub const DRIFT_REFUSALS: &[&str] = &[
    "review_project_revision_changed",
    "review_project_revision_unstable",
    "review_resubmit_required",
];

pub const UNSTABLE_HANDOFF: &str = "unstable_checkout_handoff";

/// Whether another actor's changes already exhausted a review's rebind budget for
/// this task since it was last reopened: an unstable refusal charged to the runtime
/// (`drift: "external"`, recorded only past `MAX_REVIEW_REBINDS`), or an approved
/// whole-checkout binding invalidated before verification could run. The next
/// review admission then reads a stable private snapshot, or waits for a quiet
/// checkout (`scheduler::policy::review_writer_tx`), instead of binding the live
/// checkout again.
pub fn external_drift_exhausted(db: &rusqlite::Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
           AND ((type='REVIEW_REVISION_UNSTABLE' AND json_extract(payload_json,'$.drift')='external')
             OR (type='VERIFICATION_REVISION_CHANGED' AND json_extract(payload_json,'$.binding.kind')='checkout'))
           AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))",
        [task],
        |r| r.get(0),
    )?)
}
pub const UNSTABLE_CHECKOUT: &str = "review_project_revision_unstable";

/// This submission reports only a dead end. An earlier runtime observation
/// must establish instability on the current ordinary review assignment.
pub fn unstable_handoff_observation(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    key: &str,
    result: &Value,
) -> CoreResult<Option<i64>> {
    let nonblank = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    if !result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("INCOMPLETE"))
        || !result["not_covered"].as_array().is_some_and(|gaps| {
            !gaps.is_empty()
                && gaps.iter().all(|gap| {
                    valid_blocker(&gap["blocker"])
                        && nonblank(&gap["item"])
                        && nonblank(&gap["reason"])
                        && gap.get("check_id").is_none()
                })
        })
        || !result["checks"].as_array().is_some_and(Vec::is_empty)
        || ["findings", "replacement_decisions", "goal_coverage"]
            .iter()
            .any(|field| {
                result
                    .get(*field)
                    .is_some_and(|value| !value.as_array().is_some_and(Vec::is_empty))
            })
        || result.get("assignment_outcome").is_some()
        || result.get("objective_status").is_some()
    {
        return Ok(None);
    }
    let node: Option<String> = db
        .query_row(
            "SELECT n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision
           AND n.stage='review' AND n.role='worker-code-reviewer'
           AND n.status='running' AND n.result_json IS NULL AND t.state='REVIEWING'",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    let Some(node) = node else { return Ok(None) };
    if super::sprint_planning::is_plan_review(&node) {
        return Ok(None);
    }
    Ok(db.query_row(
        "SELECT id FROM runtime_events
         WHERE task_id=?1 AND type='REVIEW_REVISION_UNSTABLE' AND actor='runtime'
           AND json_extract(payload_json,'$.assignment_ref')=?2
           AND id>(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='REVIEW_STARTED'
                   AND actor='runtime' AND json_extract(payload_json,'$.assignment_ref')=?2)
           AND NOT EXISTS(SELECT 1 FROM runtime_events AS prior WHERE prior.task_id=?1
                 AND prior.type IN ('REVIEW_REVISION_UNSTABLE','REVIEW_STARTED') AND prior.actor='runtime'
                 AND json_extract(prior.payload_json,'$.assignment_ref')=?2
                 AND json_extract(prior.payload_json,'$.refused_request_key')=?3)
         ORDER BY id DESC LIMIT 1",
        (task, assignment, key), |r| r.get(0),
    ).optional()?)
}
/// Whether a writer of this task changed project files after event `after`: a
/// gateway file write, a command whose run changed paths, or a writing turn that
/// changed paths.
fn task_wrote_since(db: &rusqlite::Connection, task: &str, after: i64) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?2 AND json_valid(payload_json) AND (
            type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
         OR type='NATIVE_WRITER_TURN_CHANGES' AND coalesce(json_array_length(json_extract(payload_json,'$.changed_paths')),0)>0
         OR type='NATIVE_COMMAND_FINISHED'
            AND coalesce(json_array_length(json_extract(payload_json,'$.receipt.observation.changed_paths')),0)>0))",
        (task, after),
        |r| r.get(0),
    )?)
}
/// The decision for review refusals caused by another actor changing the checkout
/// outside the task's own files (infrastructure, not the reviewer's failure). It
/// applies when attribution was incomplete, so the review binds the files under the
/// task's declared scopes or the whole checkout (`completion::review_binding_scope`),
/// no writer of this task changed a file since the review first bound its revision,
/// and the reviewer's assignment was refused for a changed or unstable revision. A
/// binding of the task's own attributed files only re-binds when one of them
/// changed, which the reviewer must re-read, so it never qualifies.
/// `Some` carries the evidence: such refusals, and a review that ends because of
/// them, are retried on the runtime's budget, never the reviewer's (no review cycle,
/// no rung of the strategy ladder).
pub fn checkout_drift_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    let scope = super::completion::review_binding_scope(db, task, assignment)?;
    if scope == "task_files" {
        return Ok(None);
    }
    let first: Option<i64> = db.query_row(
        "SELECT min(id) FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
         AND json_extract(payload_json,'$.assignment_ref')=?",
        (task, assignment),
        |r| r.get(0),
    )?;
    let Some(first) = first else { return Ok(None) };
    let refusals = db
        .prepare(
            "SELECT json_extract(payload_json,'$.code') FROM runtime_events WHERE task_id=? AND type='WORKER_RESULT_REFUSED'
             AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id",
        )?
        .query_map((task, assignment), |r| r.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let drift = refusals
        .iter()
        .filter(|c| c.as_deref().is_some_and(|c| DRIFT_REFUSALS.contains(&c)))
        .count();
    if drift == 0 || task_wrote_since(db, task, first)? {
        return Ok(None);
    }
    let rebinds: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
         AND json_extract(payload_json,'$.assignment_ref')=? AND json_extract(payload_json,'$.rebind') IS NOT NULL",
        (task, assignment),
        |r| r.get(0),
    )?;
    Ok(Some(
        json!({"cause":"external_drift","charged":"runtime","binding":scope,
        "drift_refusals":drift,"rebinds":rebinds,
        "last_refusal":refusals.last().cloned().flatten()}),
    ))
}
/// Keep the submitted node and check distinct when merging parallel slices.
/// Two missing checks on one producer can have the same request and no files.
fn finding_key(finding: &Value) -> (String, Vec<String>, String, Option<String>) {
    let mut files: Vec<String> = finding["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f.as_str().map(canonical))
        .collect();
    files.sort();
    let fix = finding["fix"]
        .as_str()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    (
        finding["node"].as_str().unwrap_or("").to_owned(),
        files,
        fix,
        finding["check_id"].as_str().map(str::to_owned),
    )
}
/// A finding's identity across revisions: its files and requested fix. A replan may
/// rename the plan task that owns the same files, so the node is left out.
fn finding_subject(finding: &Value) -> (Vec<String>, String) {
    let (node, files, fix, check) = finding_key(finding);
    if evidence_finding(finding) {
        let subject = json!([base_node(&node), check, fix]).to_string();
        return (files, subject);
    }
    (files, fix)
}
fn finding_subjects(result: &Value) -> BTreeSet<(Vec<String>, String)> {
    result["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(finding_subject)
        .collect()
}
/// The loop key of a review's findings set (`review_findings`).
fn findings_key(result: &Value) -> String {
    let subject = finding_subjects(result)
        .into_iter()
        .map(|(files, fix)| format!("{}:{fix}", files.join(",")))
        .collect::<Vec<_>>()
        .join("\n");
    loop_key("review_findings", "_review", &subject)
}
/// Whether a completed review asked for changes with findings to repair.
fn requests_changes(result: &Value) -> bool {
    result["verdict"] == "REQUEST_CHANGES"
        || result["verdict"] == "INCOMPLETE" && actionable_findings(result)
}
/// Completed reviews of the task lineage ([`lineage_start_tx`]) other than `review`
/// of `revision`, newest first, of the same kind (plan reviews or change reviews).
fn lineage_reviews_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
) -> CoreResult<Vec<(i64, String, Value)>> {
    let plan_review = super::sprint_planning::is_plan_review(review);
    let start = lineage_start_tx(db, task)?;
    let rows = db
        .prepare(
            "SELECT revision,node_id,result_json FROM runtime_nodes WHERE task_id=? AND stage='review'
             AND status='completed' AND result_json IS NOT NULL AND revision>=? AND revision<=?
             AND NOT (revision=? AND node_id=?) ORDER BY revision DESC, rowid DESC LIMIT 256",
        )?
        .query_map((task, start, revision, revision, review), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (rev, node, raw) in rows {
        // A plan review compares only with plan reviews of its own revision.
        if super::sprint_planning::is_plan_review(&node) != plan_review
            || plan_review && rev != revision
        {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            out.push((rev, node, v));
        }
    }
    Ok(out)
}
/// Unchanged bytes can only be evidence of a failed repair after the repairs
/// for the preceding review actually completed. A supplemental review starts
/// from the same bytes and fills coverage gaps instead.
fn completed_review_repairs_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    previous_review: &str,
    review: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n
         JOIN runtime_events started ON started.task_id=n.task_id AND started.type='REVIEW_STARTED'
             AND started.actor='runtime'
             AND json_extract(started.payload_json,'$.assignment_ref')=n.assignment_ref
             AND json_extract(started.payload_json,'$.revision')=n.revision
         JOIN runtime_events requested ON requested.task_id=n.task_id
             AND requested.type='REVIEW_CHANGES_REQUESTED' AND requested.actor='runtime'
             AND json_extract(requested.payload_json,'$.review')=?3
             AND json_extract(requested.payload_json,'$.revision')=n.revision
             AND requested.id<started.id
         WHERE n.task_id=?1 AND n.revision=?2 AND n.node_id=?4 AND n.stage='review'
           AND NOT EXISTS (SELECT 1 FROM runtime_events earlier
               WHERE earlier.task_id=n.task_id AND earlier.type='REVIEW_STARTED' AND earlier.actor='runtime'
                 AND json_extract(earlier.payload_json,'$.assignment_ref')=n.assignment_ref
                 AND earlier.id<started.id)
           AND json_type(requested.payload_json,'$.fixes')='array'
           AND json_array_length(requested.payload_json,'$.fixes')>0
           AND NOT EXISTS (SELECT 1 FROM runtime_events coverage
               WHERE coverage.task_id=n.task_id AND coverage.type='REVIEW_RERUN' AND coverage.actor='runtime'
                 AND coverage.id<started.id
                 AND json_extract(coverage.payload_json,'$.revision')=n.revision
                 AND json_extract(coverage.payload_json,'$.review')=?3
                 AND json_extract(coverage.payload_json,'$.rerun')=n.node_id)
           AND NOT EXISTS (SELECT 1 FROM json_each(requested.payload_json,'$.fixes') item
               WHERE NOT EXISTS (SELECT 1 FROM runtime_nodes fix
                   JOIN runtime_events claimed ON claimed.task_id=fix.task_id AND claimed.type='ASSIGNMENT_CREATED'
                       AND claimed.actor='runtime' AND claimed.id>requested.id
                       AND json_extract(claimed.payload_json,'$.revision')=fix.revision
                       AND json_extract(claimed.payload_json,'$.node')=fix.node_id
                       AND json_extract(claimed.payload_json,'$.assignment_ref')=fix.assignment_ref
                   JOIN runtime_events done ON done.task_id=fix.task_id AND done.type='WORKER_COMPLETED'
                       AND done.actor='runtime' AND done.id>claimed.id AND done.id<started.id
                       AND json_extract(done.payload_json,'$.assignment_ref')=fix.assignment_ref
                   WHERE fix.task_id=n.task_id AND fix.revision=n.revision AND fix.node_id=item.value
                     AND fix.stage='execution' AND fix.status='completed')))",
        (task, revision, previous_review, review),
        |row| row.get(0),
    )?)
}

/// Whether this review shows no progress over the previous completed review (the one
/// whose findings the last fixes addressed): within the revision the reviewed bytes
/// are unchanged, or, in this revision or an earlier one of the task lineage, the same
/// findings (files and fix) came back. Comparing across revisions matters because a
/// continuation after a stop plans a new revision: without it, identical findings in
/// each new revision repeated the whole fix cycle forever. `None` when this is the
/// first review or something changed; otherwise the reason and the previous
/// review's revision.
fn no_progress_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
) -> CoreResult<Option<(&'static str, i64)>> {
    let Some((previous_revision, previous_review, previous)) =
        lineage_reviews_tx(db, task, revision, review)?
            .into_iter()
            .next()
    else {
        return Ok(None);
    };
    let plan_review = super::sprint_planning::is_submitted_plan_review(review);
    let previous_verdict = previous["verdict"].as_str();
    if !(matches!(previous_verdict, Some("REQUEST_CHANGES" | "INCOMPLETE"))
        || plan_review && previous_verdict == Some("BLOCK"))
    {
        return Ok(None);
    }
    if previous_revision != revision {
        let current = finding_subjects(result);
        if !current.is_empty() && current == finding_subjects(&previous) {
            return Ok(Some(("repeated_findings", previous_revision)));
        }
        return Ok(None);
    }
    // What each review bound: its task files when both have that binding (another
    // actor's edits elsewhere are not progress), otherwise the whole checkout.
    let field = if result["review_digest"].is_string() && previous["review_digest"].is_string() {
        "review_digest"
    } else {
        "project_digest"
    };
    let digest = |v: &Value| {
        v[field]
            .as_str()
            .filter(|d| d.len() == 64)
            .map(str::to_owned)
    };
    let only_evidence = previous["findings"]
        .as_array()
        .is_some_and(|items| !items.is_empty() && items.iter().all(evidence_finding));
    if !plan_review
        && !only_evidence
        && digest(result).is_some()
        && digest(result) == digest(&previous)
        && completed_review_repairs_tx(db, task, revision, &previous_review, review)?
    {
        return Ok(Some(("unchanged_files", revision)));
    }
    let keys = |v: &Value| -> BTreeSet<_> {
        v["findings"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|finding| {
                let (node, files, fix, check) = finding_key(finding);
                // A reviewer can name the latest repair instead of its original
                // producer. Changing the fix cycle does not change the problem.
                let owner = if plan_review {
                    node
                } else {
                    base_node(&node).to_owned()
                };
                (owner, files, fix, check)
            })
            .collect()
    };
    let current = keys(result);
    if !current.is_empty() && current == keys(&previous) {
        return Ok(Some(("repeated_findings", revision)));
    }
    Ok(None)
}
#[test]
fn repeated_review_tracks_the_repaired_branch_and_the_exact_check() -> CoreResult<()> {
    let mut store = Connection::open_in_memory()?;
    let db = store.transaction()?;
    db.execute_batch(
        "CREATE TABLE runtime_events(task_id,type,id,payload_json);
         CREATE TABLE runtime_nodes(task_id,revision,node_id,stage,status,result_json);",
    )?;
    let first = json!({"node":"B","files":["src/lib.rs"],"fix":"Handle empty input"});
    let mut repeat = first.clone();
    repeat["node"] = json!("_fix_1_B");
    repeat["fix"] = json!("handle  EMPTY input");
    let check = json!({"node":"D","type":"evidence","files":[],"check_id":"consumer",
        "fix":"Supply the observed result"});
    let mut other = check.clone();
    other["check_id"] = json!("integration");
    assert_ne!(finding_key(&check), finding_key(&other));
    for (prior, next, repeated) in [
        (&first, &repeat, true),
        (&check, &other, false),
        (&check, &check, true),
    ] {
        let previous = json!({"verdict":"REQUEST_CHANGES","findings":[prior]});
        db.execute("DELETE FROM runtime_nodes", [])?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','review','completed',?)",
            [previous.to_string()],
        )?;
        let current = json!({"verdict":"REQUEST_CHANGES","findings":[next]});
        assert_eq!(
            no_progress_tx(&db, "t", 1, "_review_2", &current)?,
            repeated.then_some(("repeated_findings", 1)),
        );
    }
    Ok(())
}

/// A fresh budget is earned by a verified stage followed by an owner decision
/// and observed review of work outside that stage's declared execution paths.
fn owner_stage_review_budget_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
) -> CoreResult<Option<i64>> {
    let first = lineage_start_tx(db, task)?;
    let saved: Option<i64> = db.query_row(
        "SELECT max(json_extract(payload_json,'$.revision')) FROM runtime_events
         WHERE task_id=?1 AND type='REVIEW_BUDGET_STARTED' AND actor='runtime'
           AND json_extract(payload_json,'$.revision') BETWEEN ?2 AND ?3",
        (task, first, revision),
        |r| r.get(0),
    )?;
    let Some(digest) = result["project_digest"].as_str().filter(|d| d.len() == 64) else {
        return Ok(saved);
    };
    let boundary: Option<(i64, i64, String, String)> = db.query_row(
        "SELECT v.id,a.id,json_extract(old.payload_json,'$.plan'),packet.payload_json
         FROM runtime_events v
         JOIN runtime_events approved ON approved.task_id=v.task_id
            AND approved.id=json_extract(v.payload_json,'$.review_event')
            AND approved.type='WORKER_COMPLETED' AND approved.actor='runtime'
            AND json_extract(approved.payload_json,'$.result.verdict')='APPROVE'
         JOIN runtime_events old ON old.task_id=v.task_id AND old.id=(
            SELECT max(id) FROM runtime_events WHERE task_id=v.task_id AND id<approved.id
              AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED') AND json_extract(payload_json,'$.revision')=?2-1)
         JOIN runtime_events q ON q.task_id=v.task_id AND q.id>v.id
            AND q.type='USER_QUESTION_REQUESTED' AND q.actor='runtime'
            AND json_extract(q.payload_json,'$.revision')=?2-1
            AND json_extract(q.payload_json,'$.after_verification')=1
            AND json_extract(q.payload_json,'$.resume_state')='PLANNING'
            AND json_extract(q.payload_json,'$.coordinator')=1
            AND json_extract(q.payload_json,'$.batch_id') IS NULL
            AND json_extract(q.payload_json,'$.skill_proposal') IS NULL
         JOIN pending_questions answer ON answer.task_id=q.task_id
            AND answer.id=json_extract(q.payload_json,'$.question_id')
            AND answer.status='answered' AND answer.answer_source IN ('text','elicitation')
         JOIN runtime_events a ON a.task_id=q.task_id AND a.id>q.id
            AND a.type='USER_ANSWER_RECEIVED' AND a.actor='runtime'
            AND json_extract(a.payload_json,'$.question_id')=answer.id
            AND json_extract(a.payload_json,'$.answer_source')=answer.answer_source
         JOIN runtime_events claimed ON claimed.task_id=a.task_id AND claimed.id>a.id
            AND claimed.type='COORDINATOR_ANSWER_CLAIMED' AND claimed.actor='runtime'
            AND json_extract(claimed.payload_json,'$.question_id')=answer.id
         JOIN runtime_events p ON p.task_id=a.task_id AND p.id>claimed.id
            AND p.type='PLAN_ACCEPTED' AND p.actor='runtime'
            AND json_extract(p.payload_json,'$.revision')=?2
         JOIN runtime_events b ON b.task_id=p.task_id AND b.id>p.id
            AND b.type='EXECUTION_BASELINE' AND b.actor='runtime'
            AND json_extract(b.payload_json,'$.revision')=?2
            AND json_extract(b.payload_json,'$.kind')='observed'
            AND json_extract(b.payload_json,'$.metadata_only')=0
            AND json_extract(b.payload_json,'$.incomplete')=0
            AND json_extract(b.payload_json,'$.cap_reached')=0
         JOIN runtime_nodes n ON n.task_id=p.task_id AND n.revision=?2 AND n.node_id=?3
         JOIN runtime_events packet ON packet.task_id=n.task_id AND packet.id>b.id
            AND packet.type='REVIEW_PACKET' AND packet.actor='runtime'
            AND json_extract(packet.payload_json,'$.assignment_ref')=n.assignment_ref
         JOIN runtime_events review ON review.task_id=n.task_id AND review.id>packet.id
            AND review.type='REVIEW_STARTED' AND review.actor='runtime'
            AND json_extract(review.payload_json,'$.assignment_ref')=n.assignment_ref
            AND json_extract(review.payload_json,'$.revision_digest')=?4
         WHERE v.task_id=?1 AND v.type='VERIFICATION_PASSED' AND v.actor='runtime'
           AND json_extract(v.payload_json,'$.revision')=?2-1
           AND json_extract(v.payload_json,'$.source_evidence.kind') IN ('live_checkout','immutable_snapshot')
           AND json_extract(v.payload_json,'$.observed_checkout_digest')=json_extract(v.payload_json,'$.revision_digest')
           AND json_extract(b.payload_json,'$.revision_digest')=json_extract(v.payload_json,'$.revision_digest')
           AND json_extract(b.payload_json,'$.revision_digest')<>?4
           AND approved.id<v.id
           AND NOT EXISTS (SELECT 1 FROM runtime_events stale WHERE stale.task_id=v.task_id
                AND stale.id>v.id AND stale.id<p.id AND stale.type IN
                    ('PLAN_ACCEPTED','PLAN_AMENDED','REPLAN_REQUEST_ACCEPTED','VERIFICATION_FAILED',
                     'VERIFICATION_REVISED','VERIFICATION_REVISION_CHANGED','USER_STEERING','TASK_REOPENED'))
         ORDER BY v.id DESC, a.id DESC LIMIT 1",
        (task, revision, review, digest), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).optional()?;
    let Some((verification, owner_answer, previous, packet)) = boundary else {
        return Ok(saved);
    };
    if saved.is_some_and(|start| start >= revision) {
        return Ok(saved);
    }
    let previous: Value = serde_json::from_str(&previous)?;
    let packet: Value = serde_json::from_str(&packet)?;
    let Some(tasks) = previous["tasks"]
        .as_array()
        .filter(|tasks| !tasks.is_empty())
    else {
        return Ok(saved);
    };
    let old_paths: Vec<&str> = tasks
        .iter()
        .flat_map(|node| {
            node["scope"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    if old_paths.is_empty()
        || tasks
            .iter()
            .any(|node| node["scope"].as_array().is_none_or(Vec::is_empty))
    {
        return Ok(saved);
    }
    let has_new_reviewed_path = finding_subjects(result)
        .iter()
        .flat_map(|(files, _)| files)
        .any(|file| {
            packet["packet"]["changed_files"]["files"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|entry| entry["required"] == true && entry["path"].as_str() == Some(file))
                && !old_paths
                    .iter()
                    .any(|scope| crate::scheduler::policy::overlaps(scope, file))
        });
    if !has_new_reviewed_path {
        return Ok(saved);
    }
    event_tx(
        db,
        task,
        "REVIEW_BUDGET_STARTED",
        json!({
            "revision":revision,"verification_event":verification,"owner_answer_event":owner_answer,
            "review":review,"project_digest":digest,
        }),
    )?;
    Ok(Some(revision))
}

/// The review-cycle budget of the task lineage. `review_cycle` counts the reviews of
/// one plan revision (it names review and fix nodes and bounds one revision's
/// reviews); a new plan revision alone restarts that count but not this budget. Once
/// [`MAX_REVIEW_CYCLES`] change-requesting reviews were recorded in the lineage
/// (this one included), a further fix round is granted while this review raises a
/// finding no earlier review of the lineage raised (same files and normalized fix):
/// new problems are progress. It is refused when every finding was already raised
/// before (the work is going around), and at the risk-specific hard lineage limit
/// in any case, so reworded repeats cannot cycle forever. Counting findings instead
/// stopped a task whose three reviews each found one different problem (owner store
/// 2026-11-22); before any budget, one task ran nine review-cycle ladders with
/// eighteen change requests (2026-11-21).
/// `Some((rounds, previous, current))` when the budget refuses another round.
fn lineage_budget_exhausted_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
) -> CoreResult<Option<(usize, usize, usize)>> {
    let mut earlier: Vec<_> = lineage_reviews_tx(db, task, revision, review)?
        .into_iter()
        .filter_map(|(revision, _, review)| requests_changes(&review).then_some((revision, review)))
        .collect();
    let current = finding_subjects(result);
    if !earlier.is_empty() {
        if let Some(start) = owner_stage_review_budget_tx(db, task, revision, review, result)? {
            // Continuing an old finding keeps its old budget, including when a
            // review reports it alongside new work.
            if !earlier
                .iter()
                .filter(|(rev, _)| *rev < start)
                .flat_map(|(_, review)| finding_subjects(review))
                .any(|finding| current.contains(&finding))
            {
                earlier.retain(|(rev, _)| *rev >= start);
            }
        }
    }
    let rounds = earlier.len() + 1;
    let policy = crate::strategy::review_policy(db, task)?;
    if rounds < policy.cycles {
        return Ok(None);
    }
    let seen: BTreeSet<_> = earlier
        .iter()
        .flat_map(|(_, review)| finding_subjects(review))
        .collect();
    let previous = earlier
        .first()
        .map_or(0, |(_, review)| finding_subjects(review).len());
    let new_problem = current.iter().any(|f| !seen.contains(f));
    if new_problem && rounds < policy.lineage_cycles {
        return Ok(None);
    }
    Ok(Some((rounds, previous, current.len())))
}
/// The reviews of `revision` counted before the cycle counter last restarted
/// (`REVIEW_CYCLE_RESET`, recorded when a review raised a different problem). The
/// counter itself (`review_cycle`) keeps numbering review and fix nodes, so the limit
/// compares `review_cycle - base`.
pub(super) fn review_cycle_base(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(json_extract(payload_json,'$.base')),0) FROM runtime_events
         WHERE task_id=? AND type='REVIEW_CYCLE_RESET' AND json_extract(payload_json,'$.revision')=?",
        (task, revision),
        |r| r.get(0),
    )?)
}
/// Whether `review` raised a finding no earlier change-requesting review of the task
/// lineage raised (same files and requested fix): a different problem, not the same
/// one coming back.
fn raises_new_problem_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
) -> CoreResult<bool> {
    let seen: BTreeSet<_> = lineage_reviews_tx(db, task, revision, review)?
        .into_iter()
        .filter(|(_, _, earlier)| requests_changes(earlier))
        .flat_map(|(_, _, earlier)| finding_subjects(&earlier))
        .collect();
    Ok(finding_subjects(result)
        .iter()
        .any(|finding| !seen.contains(finding)))
}
/// The parts of the change a review reports it did not cover, as given in its
/// `not_covered`.
fn uncovered(result: &Value) -> Vec<Value> {
    result["not_covered"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}
/// A review that could not reach some items with its tools, and found nothing to
/// repair: those items become disclosed unverified limits of the review, appended
/// to its result as `unverified` runtime checks that the final result must disclose
/// (`REVIEW_LIMIT_DISCLOSED`), and the task continues to verification. The review
/// itself is not waived: everything it could read was reviewed, and its verdict and
/// binding stay those of that review.
fn disclose_review_limits_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
    blocked: &[Value],
) -> CoreResult<()> {
    let limits: Vec<Value> = blocked
        .iter()
        .map(|b| {
            let item = b["item"].as_str().unwrap_or("an item").chars().take(200).collect::<String>();
            let reason = b["reason"].as_str().unwrap_or("").chars().take(400).collect::<String>();
            if let Some(binding) = b.get("private_handoff_excluded") {
                return private_handoff::limit(binding);
            }
            if b["blocker"] == "owner_decision" || b["owner_accepted"] == true {
                return json!({"name":format!("Review did not read {item}"),"outcome":"unverified",
                    "blocker":format!("The owner decided that {item} is not reviewed{}; it is not covered by the review.",
                        if reason.is_empty() { String::new() } else { format!(" ({reason})") }),
                    "source":"runtime"});
            }
            json!({"name":format!("Review could not read {item}"),"outcome":"unverified",
                "blocker":if reason.is_empty() {
                    format!("The reviewer's tools could not reach {item}; it is not covered by the review.")
                } else {
                    format!("The reviewer's tools could not reach {item} ({reason}); it is not covered by the review.")
                },
                "source":"runtime"})
        })
        .collect();
    let mut result = result.clone();
    match result["checks"].as_array_mut() {
        Some(checks) => checks.extend(limits.iter().cloned()),
        None => result["checks"] = json!(limits),
    }
    result["review_limit_disclosed"] = json!(true);
    result["review_limit_owner_authorized"] = json!(true);
    db.execute(
        "UPDATE runtime_nodes SET result_json=? WHERE task_id=? AND revision=? AND node_id=?",
        (result.to_string(), task, revision, review),
    )?;
    event_tx(
        db,
        task,
        "REVIEW_LIMIT_DISCLOSED",
        json!({"review":review,"revision":revision,"report_ref":result["report_ref"],"limits":limits,
            "owner_authorized":true}),
    )?;
    domain::state_tx(db, task, TaskState::Verifying, None)
}
/// The verification commands of the plan whose approved stage missed the goal
/// (`REVIEW_GOAL_NOT_MET` after the latest accepted plan): they never ran, so they
/// are still owed by the next plan.
pub fn owed_goal_commands(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<Value>> {
    let owed: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.verification') FROM runtime_events WHERE task_id=?1
             AND type IN ('REVIEW_GOAL_NOT_MET','REVIEW_OUTCOMES_OUTSIDE_PLAN')
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='PLAN_ACCEPTED'),0)
             ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(owed
        .and_then(|o| serde_json::from_str::<Value>(&o).ok())
        .and_then(|o| o.as_array().cloned())
        .unwrap_or_default())
}
/// Whether the owner accepted a review dead end of this task as not verified
/// (`LOOP_BROKEN` `accept_unverified` for a `review_incomplete` stop) since the
/// newest reopen or owner message: the owner's close-as-is for the unreachable parts.
fn owner_accepted_review_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let since = repeat_window_tx(db, task)?;
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='LOOP_BROKEN' AND id>?
         AND json_extract(payload_json,'$.action')='accept_unverified'
         AND json_extract(payload_json,'$.evidence.stop')='review_incomplete')",
        (task, since),
        |r| r.get(0),
    )?)
}
/// The review that a follow-up review of the same revision replaced, when
/// `review` is such a follow-up (`REVIEW_RERUN`).
fn rerun_of_tx(db: &Connection, task: &str, revision: i64, review: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='REVIEW_RERUN'
         AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.rerun')=?)",
        (task, revision, review),
        |r| r.get(0),
    )?)
}
/// Whether a review gap is a required-file coverage gap (it names how many required
/// changed files the review left uncovered; `completion::partial_coverage_tx`).
fn coverage_item(gap: &Value) -> bool {
    gap["required_files"].as_u64().is_some_and(|n| n > 0)
}
/// The most coverage slices one revision schedules, whatever the change size.
const MAX_COVERAGE_CHUNKS: i64 = 16;
/// Another review slice over the required files a review left uncovered. A change set
/// larger than one review packet is reviewed in slices: each slice's packet lists the
/// files not yet reviewed first (`reconciliation::review_packet_tx`), so every slice
/// covers new files. Slices continue while each one leaves fewer required files
/// uncovered, up to the number of packets the first gap needs (plus two) and at most
/// [`MAX_COVERAGE_CHUNKS`]; they do not use the revision's review-cycle budget, and
/// completion still requires every required file reviewed. False when the slices
/// stopped making progress or their bound is used: the gap then takes the ordinary
/// review dead-end route.
fn coverage_chunk_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
    gaps: &[Value],
) -> CoreResult<bool> {
    let gap: i64 = gaps
        .iter()
        .filter_map(|g| g["required_files"].as_i64())
        .sum();
    let rows = db
        .prepare(
            "SELECT json_extract(payload_json,'$.required_gap') FROM runtime_events
             WHERE task_id=? AND type='REVIEW_RERUN' AND json_extract(payload_json,'$.revision')=?
               AND json_extract(payload_json,'$.coverage_chunk')=1 ORDER BY id",
        )?
        .query_map((task, revision), |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let first = rows.first().copied().unwrap_or(gap).max(1);
    let limit = ((first as usize).div_ceil(super::reconciliation::REVIEW_PACKET_FILES) as i64 + 2)
        .min(MAX_COVERAGE_CHUNKS);
    if rows.last().is_some_and(|previous| gap >= *previous) || rows.len() as i64 >= limit {
        return Ok(false);
    }
    // A gap of several packets is covered by parallel slices, each over its own
    // disjoint share of the files (`reconciliation::review_packet_tx`); their
    // verdicts are merged when all of them finished (`merge_slices_tx`).
    let size = ((gap.max(1) as usize).div_ceil(super::reconciliation::REVIEW_PACKET_FILES) as i64)
        .min(MAX_PARALLEL_SLICES)
        .min(limit - rows.len() as i64)
        .max(1);
    for index in 0..size {
        let group = (size > 1).then(|| SliceGroup {
            id: format!("{review}@{revision}"),
            index,
            size,
        });
        if !narrow_review_tx(
            db,
            task,
            revision,
            review,
            result,
            gaps,
            Some((gap, rows.len() as i64 + 1 + index, group)),
        )? {
            return Ok(index > 0);
        }
    }
    Ok(true)
}
/// The most coverage slices of one review that run at the same time.
pub const MAX_PARALLEL_SLICES: i64 = 3;
/// One review slice's place in a group of parallel slices: the group id (the review
/// whose coverage gap the group covers, at its revision), its index and the size.
struct SliceGroup {
    id: String,
    index: i64,
    size: i64,
}
/// The parallel slice group of review `node` at `revision`: `(group, index, size)`
/// from its `REVIEW_RERUN` (`coverage_chunk_tx`). None for any other review.
pub(crate) fn slice_group(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<(String, i64, i64)>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.slice_group'),json_extract(payload_json,'$.group_index'),
                    json_extract(payload_json,'$.group_size')
             FROM runtime_events WHERE task_id=? AND type='REVIEW_RERUN'
               AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.rerun')=?
               AND json_type(payload_json,'$.slice_group')='text' ORDER BY id DESC LIMIT 1",
            (task, revision, node),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}
/// Whether a review result is only a required-file coverage gap: no findings, and
/// every uncovered part is a coverage item.
fn coverage_only(result: &Value) -> bool {
    let gaps = uncovered(result);
    result["verdict"] == "INCOMPLETE"
        && result["findings"].as_array().is_none_or(Vec::is_empty)
        && !gaps.is_empty()
        && gaps.iter().all(coverage_item)
}
fn severity(result: &Value) -> u8 {
    match result["verdict"].as_str() {
        Some("BLOCK") => 3,
        Some("REQUEST_CHANGES") => 2,
        Some("INCOMPLETE") => 1,
        _ => 0,
    }
}
/// The merged verdict of a group of parallel review slices (`coverage_chunk_tx`),
/// once every slice finished. `None` when `review` is not a slice of a group;
/// `Some(None)` while a slice is still pending or running. The merge keeps the
/// independent-review obligation whole: the group approves only when every slice
/// approved its share; any change request or block wins, with the findings of every
/// slice; required files a slice left uncovered (or the share of a failed slice) stay
/// a coverage gap for further slices. A merged result other than a plain approval is
/// recorded on the representative slice (`merged_slices`, `REVIEW_SLICES_MERGED`).
fn merge_slices_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
) -> CoreResult<Option<Option<(String, Value)>>> {
    let Some((group, _, size)) = slice_group(db, task, revision, review)? else {
        return Ok(None);
    };
    let members = db
        .prepare(
            "SELECT n.node_id,n.status,n.result_json,json_extract(e.payload_json,'$.required_gap')
             FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
               AND n.revision=json_extract(e.payload_json,'$.revision')
               AND n.node_id=json_extract(e.payload_json,'$.rerun')
             WHERE e.task_id=? AND e.type='REVIEW_RERUN' AND json_extract(e.payload_json,'$.revision')=?
               AND json_extract(e.payload_json,'$.slice_group')=?
               AND e.id=(SELECT max(e2.id) FROM runtime_events e2
                         WHERE e2.task_id=e.task_id AND e2.type='REVIEW_RERUN'
                           AND json_extract(e2.payload_json,'$.revision')=json_extract(e.payload_json,'$.revision')
                           AND json_extract(e2.payload_json,'$.rerun')=json_extract(e.payload_json,'$.rerun')
                           AND json_extract(e2.payload_json,'$.slice_group')=json_extract(e.payload_json,'$.slice_group'))
             ORDER BY json_extract(e.payload_json,'$.group_index'), n.node_id",
        )?
        .query_map((task, revision, &group), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if members
        .iter()
        .any(|(_, status, _, _)| matches!(status.as_str(), "pending" | "running"))
    {
        return Ok(Some(None));
    }
    let mut completed = Vec::new();
    let mut gap = 0i64;
    for (node, status, raw, group_gap) in &members {
        let result = match (status.as_str(), raw) {
            ("completed", Some(raw)) => serde_json::from_str::<Value>(raw)?,
            _ => {
                // A slice that did not finish leaves its share uncovered.
                let (share, size) = (group_gap.unwrap_or(0).max(1), size.max(1));
                gap += (share + size - 1) / size;
                continue;
            }
        };
        if result.get("merged_slices").is_some() {
            return Ok(Some(Some((node.clone(), result))));
        }
        let mut result = result;
        if result["verdict"] == "REQUEST_CHANGES" {
            rereview::settle_tx(db, task, revision, node, &mut result)?;
        }
        completed.push((node.clone(), result));
    }
    let Some((last, last_result)) = completed.last().cloned() else {
        return Ok(None);
    };
    let mut substantive: Vec<&(String, Value)> = Vec::new();
    for member in &completed {
        if member.1["verdict"] == "APPROVE" {
            continue;
        }
        if coverage_only(&member.1) {
            gap += uncovered(&member.1)
                .iter()
                .filter_map(|g| g["required_files"].as_i64())
                .sum::<i64>();
        } else {
            substantive.push(member);
        }
    }
    let slices: Vec<Value> = completed
        .iter()
        .map(|(node, r)| json!({"node":node,"verdict":r["verdict"],"report_ref":r["report_ref"]}))
        .collect();
    let gap_item = json!({"item":"Required changed files beyond the review list","blocker":"tool_unavailable",
        "reason":format!("{gap} required changed files were not reviewed by the parallel review slices"),
        "required_files":gap});
    let (node, merged) = if let Some(first) = substantive.iter().max_by_key(|(_, r)| severity(r)) {
        let (node, mut merged) = (first.0.clone(), first.1.clone());
        let mut findings = Vec::new();
        let mut keys = BTreeSet::new();
        let mut not_covered = Vec::new();
        for (_, r) in std::iter::once(*first).chain(substantive.iter().copied()) {
            for finding in r["findings"].as_array().into_iter().flatten() {
                if keys.insert(finding_key(finding)) {
                    findings.push(finding.clone());
                }
            }
            for item in uncovered(r) {
                if !not_covered.contains(&item) {
                    not_covered.push(item);
                }
            }
        }
        if gap > 0 {
            not_covered.push(gap_item.clone());
        }
        merged["findings"] = json!(findings);
        if !not_covered.is_empty() {
            merged["not_covered"] = json!(not_covered);
        }
        (node, merged)
    } else if gap > 0 {
        let mut merged = last_result.clone();
        if merged["verdict"] == "APPROVE" {
            merged["reviewer_verdict"] = json!("APPROVE");
        }
        merged["verdict"] = json!("INCOMPLETE");
        merged["review_partial_coverage"] = json!(true);
        merged["not_covered"] = json!([gap_item]);
        (last, merged)
    } else {
        event_tx(
            db,
            task,
            "REVIEW_SLICES_MERGED",
            json!({"group":group,"revision":revision,"review":last,"verdict":"APPROVE","slices":slices}),
        )?;
        return Ok(Some(Some((last, last_result))));
    };
    let mut merged = merged;
    merged["merged_slices"] = json!(slices);
    db.execute(
        "UPDATE runtime_nodes SET result_json=? WHERE task_id=? AND revision=? AND node_id=?",
        (merged.to_string(), task, revision, &node),
    )?;
    event_tx(
        db,
        task,
        "REVIEW_SLICES_MERGED",
        json!({"group":group,"revision":revision,"review":node,"verdict":merged["verdict"],
            "slices":slices,"required_gap":gap,
            "findings":merged["findings"].as_array().map_or(0, Vec::len)}),
    )?;
    Ok(Some(Some((node, merged))))
}
const CURRENT_COVERAGE: &str = "The previous report's gaps are historical. Use the current review packet and follow read_capsule review coverage through every page. Follow each path's next_step. Skip files marked reviewed_before at matching bytes and files already read at the current version. Use bounded project_read pages for remaining reads, including any required review_lines. Disclose unresolved limits. Judge the work independently against the original goal.";

fn slice_objective(slice: i64, group: Option<(i64, i64)>) -> String {
    let share = group.map_or_else(String::new, |(index, size)| {
        format!(
            " Cover only your packet's share (part {} of {size}).",
            index + 1
        )
    });
    format!("Follow-up coverage slice {slice}.{share} {CURRENT_COVERAGE}")
}

/// Older slices copied a point-in-time gap into the objective. Bind those
/// assignments to the same instructions as new slices, leaving reports intact.
pub fn effective_review_objective(
    db: &Connection,
    task: &str,
    node: &str,
    objective: &str,
) -> CoreResult<String> {
    if objective.starts_with("Follow-up review. The previous review (") {
        let slice = db.query_row(
            "SELECT json_extract(payload_json,'$.slice'),json_extract(payload_json,'$.group_index'),
                    json_extract(payload_json,'$.group_size')
             FROM runtime_events e JOIN runtime_tasks t USING(task_id)
             WHERE e.task_id=? AND e.type='REVIEW_RERUN'
               AND json_extract(payload_json,'$.revision')=t.revision
               AND json_extract(payload_json,'$.rerun')=?
               AND json_extract(payload_json,'$.coverage_chunk')=1 ORDER BY e.id DESC LIMIT 1",
            (task, node),
            |r| Ok((r.get(0)?, r.get::<_, Option<i64>>(1)?.zip(r.get(2)?))),
        ).optional()?;
        if let Some((slice, group)) = slice {
            return Ok(slice_objective(slice, group));
        }
    }
    Ok(objective.to_owned())
}

/// One follow-up review of the same revision, narrowed to the parts the previous
/// review's tools could not reach, on another route and with another approach
/// (`REVIEW_RERUN`). Files the earlier review read in their current bytes stay
/// read (`reviewed_before`). False when the review budget of the revision is used.
fn narrow_review_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    result: &Value,
    blocked: &[Value],
    chunk: Option<(i64, i64, Option<SliceGroup>)>,
) -> CoreResult<bool> {
    let mut cycle: i64 = db.query_row(
        "SELECT review_cycle+1 FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if chunk.is_none() && cycle - review_cycle_base(db, task, revision)? > MAX_REVIEW_CYCLES as i64
    {
        return Ok(false);
    }
    while db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?)",
        (task, revision, format!("_review_{cycle}")),
        |r| r.get::<_, bool>(0),
    )? {
        cycle += 1;
    }
    let deps: String = db.query_row(
        "SELECT dependencies_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
        (task, revision, review),
        |r| r.get(0),
    )?;
    let mut deps: Vec<String> = serde_json::from_str(&deps)?;
    deps.push(review.to_owned());
    let mut objective = if let Some((_, slice, group)) = &chunk {
        slice_objective(*slice, group.as_ref().map(|g| (g.index, g.size)))
    } else {
        format!(
            "Follow-up review of {review} (report {}). {CURRENT_COVERAGE} Try a different approach for these previously blocked parts.\n",
            result["report_ref"].as_str().unwrap_or("")
        )
    };
    for b in blocked.iter().filter(|b| !coverage_item(b)) {
        objective.push_str(&format!(
            "- {} ({})\n",
            b["item"]
                .as_str()
                .unwrap_or("unnamed part")
                .chars()
                .take(300)
                .collect::<String>(),
            b["reason"]
                .as_str()
                .unwrap_or("tool unavailable")
                .chars()
                .take(400)
                .collect::<String>()
        ));
    }
    let objective: String = objective.chars().take(8000).collect();
    let node = format!("_review_{cycle}");
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
        VALUES (?,?,?,'worker-code-reviewer',?,?,'[\"**\"]','review','pending')",
        (task, revision, &node, &objective, json!(deps).to_string()))?;
    let plan: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let plan: Value = serde_json::from_str(plan.as_deref().unwrap_or("{}"))?;
    let routing = super::plan::routing_fields(&super::plan::node_routing(&plan, review));
    super::plan::record_node_routing_tx(db, task, &node, &routing)?;
    db.execute(
        "UPDATE runtime_tasks SET review_cycle=? WHERE task_id=?",
        (cycle, task),
    )?;
    let mut rerun = json!({"review":review,"rerun":node,"revision":revision,
        "reason":"The previous review's tools could not reach some parts of the change; a follow-up review covers them with another approach.",
        "items":blocked.iter().map(|b| b["item"].clone()).collect::<Vec<_>>()});
    if let Some((gap, slice, group)) = &chunk {
        rerun["coverage_chunk"] = json!(true);
        rerun["required_gap"] = json!(gap);
        rerun["slice"] = json!(slice);
        rerun["reason"] = json!(
            "The review left required changed files uncovered; another review slice covers them."
        );
        if let Some(group) = group {
            rerun["slice_group"] = json!(group.id);
            rerun["group_index"] = json!(group.index);
            rerun["group_size"] = json!(group.size);
            rerun["reason"] = json!("The review left more required changed files uncovered than one review packet lists; parallel review slices cover disjoint shares of them.");
        }
    }
    event_tx(db, task, "REVIEW_RERUN", rerun)?;
    if chunk.is_some() {
        // A slice is not a repeated review of the same problem: it never uses the
        // revision's review-cycle budget.
        event_tx(
            db,
            task,
            "REVIEW_CYCLE_RESET",
            json!({"review":review,"revision":revision,"base":cycle,"reason":"coverage_chunk"}),
        )?;
    }
    Ok(true)
}
/// A completed repair was refused exactly the output its own predecessor published.
/// Only an independent finding naming that predecessor's exact report selects the
/// conflict. The existing repair report then supplies the publisher's evidence.
fn blocked_publication(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
    report: &Value,
) -> CoreResult<Option<Value>> {
    let Some([finding]) = report["findings"].as_array().map(Vec::as_slice) else {
        return Ok(None);
    };
    if report["verdict"] != "BLOCK"
        || report["review_independence"]["status"] != "independent"
        || !evidence_finding(finding)
        || finding["check_id"].is_string()
        || !finding["report_ref"].is_string()
        || !finding["republish"].is_null()
    {
        return Ok(None);
    }
    let mut statement = db.prepare(
        "SELECT repair.node_id, owner.node_id, r.id, e.digest, artifact.value, repair.result_json
         FROM runtime_nodes owner JOIN runtime_tasks t ON t.task_id=owner.task_id AND t.revision=owner.revision
         JOIN reports r ON r.task_id=owner.task_id AND r.id=json_extract(owner.result_json,'$.report_ref')
         JOIN editions e ON e.report_id=r.id AND e.digest=json_extract(owner.result_json,'$.report_digest')
         JOIN report_provenance p ON p.edition_sequence=e.sequence JOIN json_each(p.artifacts) artifact
         JOIN runtime_nodes repair ON repair.task_id=owner.task_id AND repair.revision=owner.revision
         JOIN runtime_events conflict ON conflict.task_id=t.task_id AND conflict.type='DELIVERABLE_OUTPUT_OWNERSHIP_CONFLICT'
            AND conflict.actor='runtime' AND json_extract(conflict.payload_json,'$.assignment_ref')=repair.assignment_ref
         JOIN json_each(conflict.payload_json,'$.outputs') requested
         JOIN json_each(t.plan_json,'$.typed_output_bindings') binding
         WHERE owner.task_id=? AND owner.revision=? AND owner.node_id=? AND r.id=?
           AND owner.status='completed' AND owner.stage='execution' AND repair.status='completed' AND repair.stage='execution'
           AND json_extract(binding.value,'$.node')=owner.node_id
           AND json_extract(binding.value,'$.name')=json_extract(artifact.value,'$.name')
           AND json_extract(binding.value,'$.version')=json_extract(artifact.value,'$.version')
           AND json_extract(binding.value,'$.kind')=json_extract(artifact.value,'$.kind')
           AND json_extract(requested.value,'$.name')=json_extract(binding.value,'$.name')
           AND json_extract(requested.value,'$.version')=json_extract(binding.value,'$.version')
           AND json_extract(requested.value,'$.kind')=json_extract(binding.value,'$.kind')
           AND EXISTS(SELECT 1 FROM runtime_events prior JOIN json_each(prior.payload_json,'$.fixes') fix
              WHERE prior.task_id=t.task_id AND prior.type='REVIEW_CHANGES_REQUESTED' AND prior.id<conflict.id
               AND json_extract(prior.payload_json,'$.revision')=owner.revision AND fix.value=repair.node_id)
         LIMIT 2")?;
    let rows = statement
        .query_map(
            (
                task,
                revision,
                finding["node"].as_str(),
                finding["report_ref"].as_str(),
            ),
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let [(repair, owner, prior, digest, artifact, repair_result)] = rows.as_slice() else {
        return Ok(None);
    };
    let repair_result: Value = serde_json::from_str(repair_result)?;
    if !repair_rebinds_output(repair, owner) || !repair_result["report_ref"].is_string() {
        return Ok(None);
    }
    let Some(output) = crate::deliverables::artifact(&serde_json::from_str(artifact)?) else {
        return Ok(None);
    };
    Ok(Some(
        json!({"source":owner,"prior_report":prior,"prior_digest":digest,"output":output,"repair":repair}),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutsidePlanDecision {
    Available,
    Waiting,
    Settled,
}

/// The decision belongs to one reviewed revision and expires on a changed plan.
pub fn outside_plan_decision(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<Option<OutsidePlanDecision>> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions q WHERE q.task_id=?1
             AND q.dedup_key='obstacle:'||json_extract(e.payload_json,'$.obstacle') AND q.status IN ('answered','cancelled'))
           OR EXISTS(SELECT 1 FROM runtime_events a WHERE a.task_id=?1 AND a.type='REVIEW_OUTCOMES_FOR_PLANNING'
             AND json_extract(a.payload_json,'$.obstacle')=json_extract(e.payload_json,'$.obstacle')),
           EXISTS(SELECT 1 FROM runtime_events c WHERE c.task_id=?1 AND c.type='OWNER_DECISION_COORDINATOR_STARTED'
             AND json_extract(c.payload_json,'$.obstacle')=json_extract(e.payload_json,'$.obstacle'))
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=?1 AND e.type='REVIEW_OUTCOMES_OUTSIDE_PLAN'
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED','TASK_REOPENED')),0)
         ORDER BY e.id DESC LIMIT 1", [task], |row| {
            Ok(if row.get::<_,bool>(0)? {
                OutsidePlanDecision::Settled
            } else if row.get::<_,bool>(1)? {
                OutsidePlanDecision::Waiting
            } else {
                OutsidePlanDecision::Available
            })
         }
    ).optional()?)
}

fn record_outside_plan_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: &str,
    plan: &Value,
    result: &Value,
) -> CoreResult<()> {
    let undelivered = super::completion::undelivered_outcomes(db, task, result)?;
    let legacy = super::plan::legacy_deferred_after_review(db, task, revision, plan, &undelivered)?;
    let outcomes: Vec<_> = plan["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| {
            o["deferred"].as_str().is_some_and(|s| !s.trim().is_empty())
                && o["after_verification"] != true
                && !legacy.iter().any(|d| d["id"] == o["id"])
                && result["goal_coverage"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|g| g["id"] == o["id"] && g["delivered"] == false)
                && !plan["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|t| t["delivers"].as_array().into_iter().flatten())
                    .any(|id| id == &o["id"])
        })
        .collect();
    if !outcomes.is_empty() {
        let obstacle = format!("review:{revision}:{review}");
        event_tx(
            db,
            task,
            "REVIEW_OUTCOMES_OUTSIDE_PLAN",
            json!({
                "obstacle":obstacle,"revision":revision,"review":review,"report_ref":result["report_ref"],
                "outcomes":outcomes,"verification":plan["verification"]
            }),
        )?;
    }
    Ok(())
}

/// Only this module can authorize the separate handoff. Its receipt is stored
/// on the return itself, in the same transaction as the review and state change.
pub(super) struct VerifiedDelivery(Value);

impl VerifiedDelivery {
    pub(super) fn into_value(self) -> Value {
        self.0
    }
}

/// One handoff for the entire owner window, even if the contract is large or
/// another verification later defers the same work. Only an outcome assigned
/// to the current plan and newly confirmed by independent review qualifies.
fn verified_delivery(
    db: &Connection,
    task: &str,
    revision: i64,
    plan: &Value,
    result: &Value,
) -> CoreResult<Option<VerifiedDelivery>> {
    if result["review_independence"]["status"] != "independent" {
        return Ok(None);
    }
    let key = super::loop_guard::key("stop", "", "goal_not_met");
    let since = super::loop_guard::window_start(db, task, &key, false)?;
    // Select the latest pending phase first. A broken binding must never
    // fall through to an older successful verification.
    let pending = db.query_row(
        "SELECT p.id,p.payload_json,json_extract(r.payload_json,'$.result.goal_coverage')
         FROM runtime_events p
         JOIN runtime_events v ON v.id=json_extract(p.payload_json,'$.verification_event')
         JOIN runtime_events r ON r.id=json_extract(p.payload_json,'$.review_event')
         WHERE p.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1
           AND type='VERIFIED_OUTCOMES_PENDING' AND id>?2)
           AND p.actor='runtime' AND v.task_id=?1 AND v.actor='runtime' AND v.type='VERIFICATION_PASSED'
           AND r.task_id=?1 AND r.actor='runtime' AND r.type='WORKER_COMPLETED'
           AND r.id<v.id AND v.id<p.id AND json_extract(v.payload_json,'$.review_event')=r.id
           AND json_extract(v.payload_json,'$.revision')=json_extract(p.payload_json,'$.revision')
           AND json_extract(p.payload_json,'$.revision')<?3
           AND json_extract(v.payload_json,'$.revision_digest')=json_extract(p.payload_json,'$.revision_digest')
           AND json_extract(r.payload_json,'$.result.verdict')='APPROVE'
           AND json_extract(r.payload_json,'$.result.review_independence.status')='independent'
           AND json_type(r.payload_json,'$.result.goal_coverage')='array'
           AND NOT EXISTS (SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?2
             AND type='RETURNED_TO_COORDINATOR' AND json_type(payload_json,'$.verified_delivery')='object')",
        (task, since, revision),
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
    ).optional()?;
    let Some((event, pending, coverage)) = pending else {
        return Ok(None);
    };
    let pending: Value = serde_json::from_str(&pending)?;
    let coverage: Value = serde_json::from_str(&coverage)?;
    // Freeze the plan in force at owner input, or the first accepted plan
    // when the task had none. A coordinator cannot mint credit by adding IDs.
    let baseline = db
        .query_row(
            "SELECT id,json_extract(payload_json,'$.plan.outcomes') FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED') AND id<?3
         ORDER BY (id<=?2) DESC, CASE WHEN id<=?2 THEN -id ELSE id END LIMIT 1",
            (task, since, event),
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
        )
        .optional()?;
    let Some((baseline, Some(original))) = baseline else {
        return Ok(None);
    };
    let original: Vec<Value> = serde_json::from_str(&original)?;
    // An ordinary best-count return may already have used this delivery.
    // Look back to each ID's first verified deferral in the window, including
    // across regressions and subsequent deferrals of the same outcome.
    let mut prior = db.prepare(
        "WITH pending AS (
           SELECT json_extract(o.value,'$.id') AS outcome,
                  min(json_extract(e.payload_json,'$.revision')) AS first_revision
           FROM runtime_events e, json_each(e.payload_json,'$.outcomes') o
           WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='VERIFIED_OUTCOMES_PENDING'
             AND e.id>?2 AND json_extract(o.value,'$.after_verification')=1
           GROUP BY json_extract(o.value,'$.id')
         )
         SELECT DISTINCT pending.outcome FROM runtime_nodes n
         JOIN json_each(n.result_json,'$.goal_coverage') answer
         JOIN pending ON pending.outcome=json_extract(answer.value,'$.id')
         WHERE n.task_id=?1 AND n.revision>pending.first_revision AND n.revision<?3
           AND n.stage='review' AND n.status='completed'
           AND json_extract(n.result_json,'$.verdict')='APPROVE'
           AND json_extract(n.result_json,'$.review_independence.status')='independent'
           AND json_extract(answer.value,'$.delivered')=1",
    )?;
    let previously_delivered = prior
        .query_map((task, since, revision), |row| row.get::<_, String>(0))?
        .collect::<Result<BTreeSet<_>, _>>()?;
    let assigned: BTreeSet<_> = plan["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|t| t["delivers"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .collect();
    let mut ids = BTreeSet::new();
    for item in pending["outcomes"].as_array().into_iter().flatten() {
        let Some(id) = item["id"].as_str() else {
            continue;
        };
        let same = |o: &Value| o["id"] == id && o["statement"] == item["statement"];
        let confirmed = |answers: &Value, delivered: bool| {
            let mut rows = answers
                .as_array()
                .into_iter()
                .flatten()
                .filter(|a| a["id"] == id);
            rows.next().is_some_and(|a| a["delivered"] == delivered) && rows.next().is_none()
        };
        if item["after_verification"] == true
            && assigned.contains(id)
            && !previously_delivered.contains(id)
            && original.iter().any(same)
            && plan["outcomes"].as_array().into_iter().flatten().any(same)
            && confirmed(&coverage, false)
            && confirmed(&result["goal_coverage"], true)
        {
            ids.insert(id);
        }
    }
    Ok((!ids.is_empty()).then(|| {
        VerifiedDelivery(json!({
            "since":since,"plan_event":baseline,"pending_event":event,"ids":ids,
            "verification_event":pending["verification_event"],"revision":revision,
            "report_ref":result["report_ref"]
        }))
    }))
}

#[test]
fn legacy_merge_order_requires_the_bound_completed_inspection() -> CoreResult<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE runtime_tasks(task_id,plan_json);
         CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id,type,actor,payload_json);
         CREATE TABLE task_owners(task_id,epoch);
         CREATE TABLE runtime_nodes(task_id,revision,stage,status,assignment_ref,node_id);
         INSERT INTO task_owners VALUES ('t',1);
         INSERT INTO runtime_nodes VALUES ('t',5,'execution','completed','a','inspect')",
    )?;
    let plan = json!({"outcomes":[{"id":"result","statement":"Original outcome"}]});
    let pending = json!({"id":"result","statement":"Original outcome","after_verification":true});
    let approval = json!({"verdict":"APPROVE","goal_coverage":[{"id":"result","delivered":false}]});
    db.execute(
        "INSERT INTO runtime_tasks VALUES ('t',?)",
        [plan.to_string()],
    )?;
    let decide = || approval_outcomes(&db, "t", 5, &plan, &approval, false);
    db.execute("INSERT INTO runtime_events VALUES (1,'t','WORKSPACE_MERGE_HANDOFF_VALIDATED','runtime',?)",
        [json!({"epoch":1,"phase":"staged","revision":5,"after_verification":pending,"inspection_nodes":["inspect"]}).to_string()])?;
    assert_eq!(decide()?.0.len(), 1);
    db.execute("INSERT INTO runtime_events VALUES (2,'t','NATIVE_WORKER_BRIEF_RETAINED','runtime',?)",
        [json!({"brief":{"active_task_merge":{"validation_event":1},"merge_inspection":true,"node":"inspect","assignment_ref":"a"}}).to_string()])?;
    assert_eq!(decide()?, (vec![], vec![pending]));
    db.execute(
        "INSERT INTO runtime_events VALUES (3,'t','USER_STEERING','runtime','{}')",
        [],
    )?;
    assert_eq!(decide()?.0.len(), 1);
    Ok(())
}

pub(super) fn approval_outcomes(
    db: &Connection,
    task: &str,
    revision: i64,
    plan: &Value,
    result: &Value,
    plan_review: bool,
) -> CoreResult<(Vec<Value>, Vec<Value>)> {
    let undelivered = if plan_review {
        Vec::new()
    } else {
        super::completion::undelivered_outcomes(db, task, result)?
    };
    let deferred = super::plan::after_verification(plan);
    let mut deferred = if deferred.is_empty() {
        super::plan::legacy_deferred_after_review(db, task, revision, plan, &undelivered)?
    } else {
        deferred
    };
    // A plan admitted before the service separated Finish from execution may
    // still assign the last pending outcome to a worker. Preserve its earlier
    // ordering only when the runtime actually substituted an inspection, the
    // worker completed it and the independent review left just that item open.
    // This grants no delivery credit or Git authority.
    if deferred.is_empty() && undelivered.len() == 1 && result["verdict"] == "APPROVE" {
        let prior:Option<String>=db.query_row(
            "SELECT json_extract(v.payload_json,'$.after_verification')
             FROM runtime_events v JOIN task_owners o ON o.task_id=v.task_id
               AND o.epoch=json_extract(v.payload_json,'$.epoch')
             JOIN runtime_events b ON b.task_id=v.task_id AND b.actor='runtime'
               AND b.type='NATIVE_WORKER_BRIEF_RETAINED' AND b.id>v.id
               AND json_extract(b.payload_json,'$.brief.active_task_merge.validation_event')=v.id
               AND json_extract(b.payload_json,'$.brief.merge_inspection')=1
             JOIN runtime_nodes n ON n.task_id=b.task_id AND n.revision=?2 AND n.stage='execution'
               AND n.status='completed' AND n.assignment_ref=json_extract(b.payload_json,'$.brief.assignment_ref')
               AND n.node_id=json_extract(b.payload_json,'$.brief.node')
             WHERE v.task_id=?1 AND v.type='WORKSPACE_MERGE_HANDOFF_VALIDATED' AND v.actor='runtime'
               AND json_extract(v.payload_json,'$.phase')='staged' AND json_extract(v.payload_json,'$.revision')=?2
               AND EXISTS(SELECT 1 FROM json_each(v.payload_json,'$.inspection_nodes') WHERE value=n.node_id)
               AND json_extract(v.payload_json,'$.after_verification.id')=?3
               AND json_extract(v.payload_json,'$.after_verification.statement')=?4
               AND json_extract(v.payload_json,'$.after_verification.after_verification')=1
               AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>v.id
                 AND e.type IN ('OWNER_TASK_PAUSED','USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED',
                   'PLAN_ACCEPTED','PLAN_AMENDED','WORKSPACE_FINISH_CONFIRMATION','WORKSPACE_MERGE_HANDOFF_DELIVERED'))
             ORDER BY v.id DESC LIMIT 1",
            (task,revision,undelivered[0]["id"].as_str(),undelivered[0]["statement"].as_str()),
            |r|r.get(0)).optional()?;
        if let Some(raw) = prior {
            deferred.push(serde_json::from_str(&raw)?);
        }
    }
    let undelivered = undelivered
        .into_iter()
        .filter(|item| !deferred.iter().any(|outcome| outcome["id"] == item["id"]))
        .collect();
    Ok((undelivered, deferred))
}

/// Select the latest review's outcome. Approval enables final verification;
/// request-changes schedules bounded scoped fixes; BLOCK with findings asks about the
/// stop; INCOMPLETE (or a legacy BLOCK naming no finding) routes its named dead ends
/// as a stop without scheduling another review of the same revision.
pub fn advance_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Reviewing {
        return refuse("review_not_expected");
    }
    let row: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT node_id,status,result_json FROM runtime_nodes
        WHERE task_id=? AND revision=? AND stage='review' ORDER BY rowid DESC LIMIT 1",
            (task, revision),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (review, status, result) = row.ok_or(CoreError::Refused("review_not_expected"))?;
    // Parallel coverage slices settle together, once each of them finished.
    let (review, status, result, grouped) = match merge_slices_tx(db, task, revision, &review)? {
        Some(None) => return Ok(()),
        Some(Some((node, merged))) => {
            (node, "completed".to_owned(), Some(merged.to_string()), true)
        }
        None => (review, status, result, false),
    };
    if status != "completed" {
        return refuse("review_incomplete");
    }
    let result: Value =
        serde_json::from_str(&result.ok_or(CoreError::Refused("review_incomplete"))?)?;
    if result["review_binding"] == UNSTABLE_HANDOFF {
        if !domain::return_to_coordinator_tx(db, task, UNSTABLE_CHECKOUT)? {
            domain::stop_tx(db, task, UNSTABLE_CHECKOUT)?;
        }
        return Ok(());
    }
    // The review of a proposed sprint revision settles only that revision.
    if super::sprint_impact::is_revision_review(&review) {
        return super::sprint_impact::review_done_tx(db, task, &review, &result);
    }
    // The review of a submitted sprint plan (see `sprint_planning`): findings return the
    // plan to its coordinator for a revision within the same bounded rules.
    let plan_review = super::sprint_planning::is_plan_review(&review);
    // A re-review's late findings (about code an earlier review covered at the same
    // bytes) do not block: they become follow-up notes for the coordinator, and a
    // re-review with nothing else is an approval (`rereview::settle_tx`).
    let mut result = result;
    // Each slice of a merged group was settled against its own packet already.
    if !plan_review && !grouped && result["verdict"] == "REQUEST_CHANGES" {
        rereview::settle_tx(db, task, revision, &review, &mut result)?;
    }
    let result = result;
    let plan = super::plan::plan_in_force(db, task)?.unwrap_or(Value::Null);
    let publication = blocked_publication(db, task, revision, &result)?;
    match result["verdict"].as_str() {
        Some("APPROVE") => {
            // The stage is approved, but an outcome of the goal is not delivered: no
            // verification. The coordinator plans the rest; the plan's verification
            // commands, which never ran, stay owed (`plan::required_verification`).
            let (undelivered, deferred) =
                approval_outcomes(db, task, revision, &plan, &result, plan_review)?;
            if !undelivered.is_empty() {
                // A new plan revision is not progress by itself.  If the exact
                // missing outcome set was already judged undelivered in this
                // owner window, stop the automatic replan loop while retaining
                // the real review evidence and leaving delivery uncredited.
                // A separately bound, independent verification of newly delivered
                // outcomes is genuine progress and must retain its one handoff,
                // even when the remaining set is unchanged.
                let verified = verified_delivery(db, task, revision, &plan, &result)?;
                let no_progress = if verified.is_some() {
                    None
                } else {
                    super::automatic::repeated_goal_not_met(db, task, &undelivered)?
                };
                // A new best count still takes the ordinary return. A verified
                // delivery can justify one separate handoff despite a flat count.
                let previous_best: Option<i64> = db.query_row(
                    "SELECT min(json_array_length(payload_json,'$.undelivered')) FROM runtime_events
                     WHERE task_id=?1 AND type='REVIEW_GOAL_NOT_MET' AND id>?2
                     AND json_type(payload_json,'$.undelivered')='array'",
                    (task, repeat_window_tx(db, task)?),
                    |r| r.get(0),
                )?;
                event_tx(
                    db,
                    task,
                    "REVIEW_GOAL_NOT_MET",
                    json!({"review":review,"revision":revision,"report_ref":result["report_ref"],
                        "undelivered":undelivered,"verification":plan["verification"],
                        "no_progress":no_progress.clone()}),
                )?;
                let mut returned = no_progress.is_none()
                    && previous_best.is_none_or(|best| (undelivered.len() as i64) < best)
                    && domain::return_to_coordinator_tx(db, task, "goal_not_met")?;
                if no_progress.is_none() && !returned {
                    if let Some(delivery) = verified {
                        returned = domain::return_after_verified_delivery_tx(db, task, delivery)?;
                    }
                }
                if !returned {
                    domain::stop_tx(db, task, "goal_not_met")?;
                }
                return Ok(());
            }
            if !deferred.is_empty() {
                event_tx(
                    db,
                    task,
                    "OUTCOMES_AWAITING_VERIFICATION",
                    json!({"revision":revision,"report_ref":result["report_ref"],"outcomes":deferred}),
                )?;
            }
            if let Some(binding) = private_handoff::binding(db, task, revision, &review, &result)? {
                if private_handoff::decision(db, task, &binding)? == Some(true) {
                    let mut result = result.clone();
                    let limit = private_handoff::limit(&binding);
                    match result["checks"].as_array_mut() {
                        Some(checks) => checks.push(limit),
                        None => result["checks"] = json!([limit]),
                    }
                    db.execute(
                        "UPDATE runtime_nodes SET result_json=? WHERE task_id=? AND revision=? AND node_id=?",
                        (result.to_string(), task, revision, &review),
                    )?;
                }
            }
            event_tx(
                db,
                task,
                "TASK_PROGRESS",
                json!({"kind":"review_passed","node":review,"revision":revision}),
            )?;
            return domain::state_tx(db, task, TaskState::Verifying, None);
        }
        Some("BLOCK") if publication.is_some() => {}
        Some("BLOCK")
            if plan_review && result["findings"].as_array().is_some_and(|f| !f.is_empty()) => {}
        // A BLOCK with confirmed problems goes to the coordinator to address them.
        Some("BLOCK") if result["findings"].as_array().is_some_and(|f| !f.is_empty()) => {
            domain::stop_tx(db, task, "review_blocked")?;
            return Ok(());
        }
        // Concrete findings are repaired first; the review after the fix covers the
        // new bytes, including what this one could not reach.
        Some("INCOMPLETE")
            if actionable_findings(&result)
                || plan_review && result["findings"].as_array().is_some_and(|f| !f.is_empty()) => {}
        // A reviewer finishes its own review: result_submit refuses a part it can still
        // cover. What remains is a dead end it named with its blocker. Another reviewer
        // of the same bytes would meet the same dead end, so none is scheduled.
        // Items its tools cannot reach (`tool_unavailable`) and nothing else: the
        // runtime records them as disclosed unverified limits of the review and the
        // task continues to verification; the final result must disclose them. Any
        // other dead end (access, another role's work, a decision) is a continuation
        // that changes approach (no-stop policy), never a stop for the owner. A legacy
        // result without blockers, or a BLOCK naming no problem, takes the same route.
        Some("INCOMPLETE" | "BLOCK") => {
            // A follow-up review that again could not reach the same kind of part:
            // no further review can, so the owner decides (close it as is, or how
            // to make it reviewable). The item is routed as an owner decision.
            let narrowed = rerun_of_tx(db, task, revision, &review)?;
            let excluded = if result["verdict"] == "INCOMPLETE"
                && uncovered(&result).iter().any(private_handoff::is_check)
            {
                if let Some(binding) =
                    private_handoff::binding(db, task, revision, &review, &result)?
                {
                    match private_handoff::decision(db, task, &binding)? {
                        Some(true) => Some(binding),
                        Some(false) => None,
                        None => return private_handoff::ask_tx(db, task, &binding),
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let blocked: Vec<Value> = uncovered(&result)
                .into_iter()
                .map(|gap| {
                    if let Some(binding) = excluded.as_ref().filter(|_| private_handoff::is_check(&gap)) {
                        json!({"item":gap["item"],"blocker":gap["blocker"],"reason":gap["reason"],
                            "private_handoff_excluded":binding})
                    } else if narrowed && gap["blocker"] == "tool_unavailable" && !coverage_item(&gap) {
                        json!({"item":gap["item"],"blocker":"owner_decision","reason":format!(
                            "{}. A follow-up review with another approach could not reach it either; the owner decides whether to close it as is, without review, or how to make it reviewable",
                            gap["reason"].as_str().unwrap_or("The reviewer's tools could not reach it").trim_end_matches('.'))})
                    } else if coverage_item(&gap) {
                        json!({"item":gap["item"],"blocker":gap["blocker"],"reason":gap["reason"],
                            "required_files":gap["required_files"]})
                    } else {
                        json!({"item":gap["item"],"blocker":gap["blocker"],"reason":gap["reason"]})
                    }
                })
                .collect();
            event_tx(
                db,
                task,
                "REVIEW_DEAD_END_ROUTED",
                json!({"review":review,"revision":revision,"report_ref":result["report_ref"],
                    "verdict":result["verdict"],"blocked":blocked}),
            )?;
            // Retry only a review whose actionable blocker is access. Mixed
            // dead ends and concrete findings still take the ordinary route.
            if blocked.iter().all(|b| {
                matches!(
                    b["blocker"].as_str(),
                    Some("missing_access" | "tool_unavailable")
                )
            }) {
                if let Some(b) = blocked.iter().find(|b| b["blocker"] == "missing_access") {
                    let assignment: Option<String> = db.query_row(
                        "SELECT assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                        (task, revision, &review), |r| r.get(0),
                    )?;
                    let found = super::obstacles::classify(&super::obstacles::Signals {
                        blocker_kind: Some("missing_access".into()),
                        blocker_detail: Some(format!(
                            "{}: {}",
                            b["item"].as_str().unwrap_or(""),
                            b["reason"].as_str().unwrap_or("")
                        )),
                        ..Default::default()
                    });
                    if let Some(assignment) = assignment {
                        if super::obstacles::park_review_access_tx(
                            db,
                            task,
                            &review,
                            &assignment,
                            revision,
                            found,
                        )? {
                            return Ok(());
                        }
                    }
                }
            }
            // An owner decision the owner already made is not asked again
            // (`decided_owner_item_tx`: the same item, also reworded, routed before
            // with an owner answer since, or a reason citing an answered question;
            // owner store 2026-11-21: the owner answered "close as is" ten times
            // while each closing review re-raised the same declined reads).
            // Only the owner closes an unreachable part as is: an owner decision the
            // owner already answered, or a review dead end the owner accepted as not
            // verified. Nothing else reaches verification from an INCOMPLETE review.
            let accepted = owner_accepted_review_tx(db, task)?;
            let mut reachable = !blocked.is_empty();
            let mut decided = Vec::new();
            let mut blocked = blocked;
            for b in &mut blocked {
                if b.get("private_handoff_excluded").is_some() {
                    continue;
                }
                if accepted {
                    b["owner_accepted"] = json!(true);
                    continue;
                }
                let answer = if b["blocker"] == "owner_decision" {
                    decided_owner_item_tx(
                        db,
                        task,
                        b["item"].as_str().unwrap_or_default(),
                        b["reason"].as_str().unwrap_or_default(),
                    )?
                } else {
                    None
                };
                match answer {
                    Some(answer) => decided.push((b.clone(), answer)),
                    None => reachable = false,
                }
            }
            if !plan_review
                && super::plan::after_verification(&plan).is_empty()
                && !super::plan::verified_outcomes_pending(db, task)?
                && result["verdict"] == "INCOMPLETE"
                && reachable
            {
                for (b, answer) in &decided {
                    let item = b["item"].as_str().unwrap_or_default();
                    event_tx(
                        db,
                        task,
                        "LOOP_BROKEN",
                        json!({"key":loop_key("owner_decision", &review, &dead_end_item(item)),
                            "kind":"owner_decision","node":review,"action":"disclosed_limit",
                            "answer":answer.chars().take(400).collect::<String>(),
                            "limits":[format!("Review did not read {}", item.chars().take(200).collect::<String>())]}),
                    )?;
                }
                return disclose_review_limits_tx(db, task, revision, &review, &result, &blocked);
            }
            // Parts only the reviewer's tools could not reach get one follow-up review
            // narrowed to them, on another route and with another approach. Parts the
            // owner already decided about are not reviewed again.
            let unreachable: Vec<Value> = blocked
                .iter()
                .filter(|b| {
                    b.get("private_handoff_excluded").is_none()
                        && !decided.iter().any(|(d, _)| d == *b)
                })
                .cloned()
                .collect();
            if !plan_review
                && result["verdict"] == "INCOMPLETE"
                && !unreachable.is_empty()
                && unreachable
                    .iter()
                    .all(|b| b["blocker"] == "tool_unavailable")
            {
                // Required files the review could not cover are a process matter, never
                // an owner question: the runtime reviews them in further slices while
                // each slice covers more of them (`coverage_chunk_tx`).
                if unreachable.iter().all(coverage_item)
                    && coverage_chunk_tx(db, task, revision, &review, &result, &unreachable)?
                {
                    return Ok(());
                }
                if !narrowed
                    && narrow_review_tx(db, task, revision, &review, &result, &unreachable, None)?
                {
                    return Ok(());
                }
            }
            domain::stop_tx(db, task, "review_incomplete")?;
            return Ok(());
        }
        Some("REQUEST_CHANGES") => {
            if !plan_review {
                record_outside_plan_tx(db, task, revision, &review, &plan, &result)?;
            }
        }
        _ => return refuse("review_verdict_required"),
    }
    // A fix and review round continues only on real progress. When the files did not
    // change since the previous review of this revision, or the review repeats the
    // same findings, another identical round would ping-pong: stop once instead and
    // let the run mode escalate (coordinator, senior consultant, owner).
    // A plan review sees unchanged project files by design; the plan itself changed
    // (an unchanged plan is refused at submission), so only repeated findings count.
    if let Some((reason, previous_revision)) = no_progress_tx(db, task, revision, &review, &result)?
    {
        let key = findings_key(&result);
        event_tx(
            db,
            task,
            "REVIEW_NO_PROGRESS",
            json!({"review":review,"revision":revision,"reason":reason,"report_ref":result["report_ref"],
                "previous_revision":previous_revision,"across_revisions":previous_revision!=revision,
                "key":key}),
        )?;
        if reason == "repeated_findings" {
            let count = 1 + lineage_reviews_tx(db, task, revision, &review)?
                .iter()
                .filter(|(_, _, v)| findings_key(v) == key)
                .count();
            event_tx(
                db,
                task,
                "LOOP_OBSERVED",
                json!({"key":key,"kind":"review_findings","node":review,"count":count}),
            )?;
        }
        domain::stop_tx(db, task, "review_no_progress")?;
        return Ok(());
    }
    if !plan_review {
        if let Some((rounds, previous, current)) =
            lineage_budget_exhausted_tx(db, task, revision, &review, &result)?
        {
            event_tx(
                db,
                task,
                "LOOP_OBSERVED",
                json!({"key":loop_key("review_cycle", "_review", ""),"kind":"review_cycle",
                    "node":review,"count":rounds,"previous_findings":previous,"findings":current}),
            )?;
            domain::stop_tx(db, task, "review_cycle_limit")?;
            return Ok(());
        }
    }
    let cycle: i64 = db.query_row(
        "SELECT review_cycle FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    // A large sprint plan converges over more rounds: past the usual budget its
    // review continues by itself while each round finds fewer problems than the
    // previous one (repeated findings already stopped above), up to a hard cap.
    let converging = plan_review
        && cycle < super::sprint_planning::MAX_PLAN_REVIEW_CYCLES
        && super::sprint_planning::fewer_findings_tx(db, task, &result)?;
    let max_cycles = if plan_review {
        MAX_REVIEW_CYCLES
    } else {
        crate::strategy::review_policy(db, task)?.cycles
    };
    // The limit is about the same problem coming back, never about the number of
    // reviews: when this review raised a problem no earlier review of the lineage raised,
    // the revision's cycle counter restarts (`REVIEW_CYCLE_RESET`) and the fix round
    // goes ahead. The lineage budget above still bounds the total, and identical
    // findings stopped earlier as no progress.
    if cycle - review_cycle_base(db, task, revision)? >= max_cycles as i64 && !converging {
        if !plan_review && raises_new_problem_tx(db, task, revision, &review, &result)? {
            event_tx(
                db,
                task,
                "REVIEW_CYCLE_RESET",
                json!({"review":review,"revision":revision,"base":cycle,
                    "reason":"findings_differ","report_ref":result["report_ref"]}),
            )?;
        } else {
            if plan_review {
                super::sprint_planning::record_changes_tx(db, task, &review, &result)?;
            }
            domain::stop_tx(db, task, "review_cycle_limit")?;
            return Ok(());
        }
    }
    if plan_review {
        return super::sprint_planning::return_for_revision_tx(db, task, &review, &result);
    }
    if let Some(mut selection) = publication {
        let source = selection["source"].as_str().unwrap();
        let publisher = format!("_fix_{cycle}_{source}");
        let mut current = plan;
        let binding = current["typed_output_bindings"]
            .as_array_mut()
            .and_then(|bindings| {
                bindings
                    .iter_mut()
                    .find(|b| b["node"] == source && value_matches_binding(&selection["output"], b))
            })
            .ok_or(CoreError::Refused("deliverable_binding_changed"))?;
        binding["node"] = json!(publisher);
        let deps = json!([review, source, selection["repair"]]);
        let objective = format!("Read the original and completed repair reports. Publish the corrected typed output for the reviewer's finding. Retain the completed repair checks.\n{}",
            result["findings"][0]["fix"].as_str().unwrap_or_default());
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
            VALUES (?,?,?,'worker-general',?,?,'[]','execution','pending')",
            (task,revision,&publisher,objective,deps.to_string()))?;
        db.execute(
            "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
            (current.to_string(), task),
        )?;
        let routing = super::plan::node_routing(&current, source);
        super::plan::record_node_routing_tx(db, task, &publisher, &routing)?;
        selection["publisher"] = json!(publisher);
        selection["revision"] = json!(revision);
        event_tx(db, task, "TYPED_OUTPUT_REPLACEMENT_ASSIGNED", selection)?;
        event_tx(
            db,
            task,
            "REVIEW_CHANGES_REQUESTED",
            json!({"review":review,"revision":revision,"fixes":[publisher],"targeted":true,"findings":result["findings"]}),
        )?;
        return domain::state_tx(db, task, TaskState::Executing, None);
    }
    schedule_repairs_tx(db, task, revision, review, cycle, result, None)
}

struct RepairRoutes<'a> {
    grouped: BTreeMap<String, Vec<(&'a Value, Vec<String>, String)>>,
    fallback: Option<&'static str>,
    objectives: BTreeMap<String, String>,
}

/// Compute the actual branch assignments and objective bounds before offering
/// the coordinator a repair. An offered repair must never use the fallback.
fn repair_routes<'a>(
    db: &Connection,
    task: &str,
    revision: i64,
    cycle: i64,
    result: &'a Value,
    scopes: &BTreeMap<String, Vec<String>>,
) -> CoreResult<RepairRoutes<'a>> {
    let findings = result["findings"].as_array();
    // Each routed finding with the files assigned to that branch and a note naming
    // the sibling repairs that own its other files.
    let mut grouped: BTreeMap<String, Vec<(&Value, Vec<String>, String)>> = BTreeMap::new();
    let mut fallback = if findings.is_none_or(Vec::is_empty) {
        Some("no_findings")
    } else {
        None
    };
    if let Some(findings) = findings {
        for f in findings {
            if evidence_finding(f) {
                continue;
            }
            let Some(base) =
                repair_base(db, task, revision, f["node"].as_str().unwrap_or(""), scopes)?
            else {
                fallback = Some("unknown_node");
                break;
            };
            let files = strings(&f["files"])?;
            let cross_cutting = f["cross_cutting"] == true;
            let node = repair_target(base, scopes, files.iter().map(String::as_str));
            if files.is_empty() || files.iter().any(|p| !safe_finding_path(p)) {
                fallback = Some("files_outside_scope");
                break;
            }
            let paths = files.iter().map(String::as_str).collect::<Vec<_>>();
            // Every file goes to the current branch that owns it at plan time, a
            // sibling's file included, so no repair is sent to edit a file another
            // branch holds. Only a file no branch owns leaves the finding unrouted.
            let Some(owners) = file_owners(node, scopes, &paths, cross_cutting) else {
                fallback = Some(if cross_cutting {
                    "cross_cutting_unassigned"
                } else {
                    "files_outside_scope"
                });
                break;
            };
            if cross_cutting && owners.len() == 1 {
                // A systemic finding that touches one branch keeps the legacy
                // one-branch fallback stable.
                fallback = Some("cross_cutting");
                break;
            }
            for (owner, assigned) in &owners {
                let siblings = owners
                    .iter()
                    .filter(|(other, _)| other != &owner)
                    .filter_map(|(other, files)| {
                        let foreign = files
                            .iter()
                            .filter(|file| !assigned.contains(file))
                            .map(String::as_str)
                            .collect::<Vec<_>>();
                        (!foreign.is_empty()).then(|| {
                            format!("{} (repair _fix_{cycle}_{other})", foreign.join(", "))
                        })
                    })
                    .collect::<Vec<_>>();
                let note = if siblings.is_empty() {
                    String::new()
                } else {
                    format!(
                        "  Other files of this finding belong to sibling branches and are repaired there; do not edit them: {}\n",
                        siblings.join("; ")
                    )
                };
                grouped
                    .entry((*owner).to_owned())
                    .or_default()
                    .push((f, assigned.clone(), note));
            }
        }
    }
    let mut objectives = BTreeMap::new();
    if fallback.is_none() {
        for (node, items) in &grouped {
            let mut objective = format!(
                "Address these review findings within the assigned scope (review report: {}):\n",
                result["report_ref"].as_str().unwrap_or("")
            );
            for (item, assigned, note) in items {
                objective += &format!(
                    "- Files: {}\n  Fix: {}\n{note}",
                    assigned.join(", "),
                    item["fix"].as_str().unwrap_or("")
                );
            }
            objective.push_str(
                "\nUse the review report to identify the cause and fix it. In this assignment, inspect nearby files in your assigned scope that use the same mechanism. Fix instances of the same defect together. Leave unrelated issues alone and report any required changes outside your scope or changes to the goal or dependencies. In your report, list every changed project-relative path, which sibling locations you checked, your verification, and any findings that remain open.\n",
            );
            if result["verdict"] == "INCOMPLETE" {
                let left = uncovered(result);
                if !left.is_empty() {
                    objective.push_str("\nAfter this fix, recheck the following parts before publishing the next result:\n");
                    for item in left {
                        objective.push_str(&format!(
                            "- {} ({})\n",
                            item["item"].as_str().unwrap_or("unlisted part"),
                            item["reason"].as_str().unwrap_or("coverage gap")
                        ));
                    }
                }
            }
            if objective.chars().count() > 8000 {
                fallback = Some("findings_too_long");
                break;
            }
            objectives.insert(node.clone(), objective);
        }
    }
    Ok(RepairRoutes {
        grouped,
        fallback,
        objectives,
    })
}

const COORDINATOR_GUIDANCE: &str =
    "\nCoordinator guidance for this repair within the assigned scope:\n";
const EVIDENCE_GUIDANCE: &str =
    "\nAfter the repair, collect and report the requested execution evidence:\n";

fn group_evidence<'a>(
    db: &Connection,
    task: &str,
    revision: i64,
    findings: &'a [Value],
    writing: impl Fn(&str) -> bool,
) -> CoreResult<BTreeMap<String, Vec<&'a Value>>> {
    let mut groups = BTreeMap::<String, Vec<&Value>>::new();
    for finding in findings.iter().filter(|f| evidence_finding(f)) {
        let source = finding["node"]
            .as_str()
            .ok_or(CoreError::Refused("review_findings_reference"))?;
        let producer = evidence_producer(db, task, revision, source)?;
        let base = base_node(&producer);
        let destination = if writing(base) {
            base.to_owned()
        } else {
            producer
        };
        groups.entry(destination).or_default().push(finding);
    }
    Ok(groups)
}

/// Only an ordinary completed review with file owners for every finding may
/// continue in place. The coordinator sees a bounded preview, but the decision
/// binds the complete review, current plan and actual repair scopes.
pub(super) fn targeted_recovery_packet(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<Value>> {
    let (state, current) = domain::task_tx(db, task)?;
    if current != revision || !matches!(state, TaskState::Reviewing | TaskState::Recovering) {
        return Ok(None);
    }
    let row: Option<(i64, String, Option<String>, String)> = db
        .query_row(
            "SELECT t.review_cycle,n.node_id,n.assignment_ref,n.result_json
         FROM runtime_tasks t JOIN runtime_nodes n USING(task_id,revision)
         WHERE t.task_id=?1 AND t.revision=?2 AND n.stage='review'
           AND n.status='completed' AND n.result_json IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM runtime_nodes other WHERE other.task_id=?1
             AND other.revision=?2 AND other.stage!='outcome_review' AND other.status!='completed')
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1
             AND e.type='REVIEW_CHANGES_REQUESTED' AND json_extract(e.payload_json,'$.revision')=?2
             AND json_extract(e.payload_json,'$.review')=n.node_id)
         ORDER BY n.rowid DESC LIMIT 1",
            (task, revision),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((cycle, review, assignment, raw)) = row else {
        return Ok(None);
    };
    if cycle <= 0
        || review != format!("_review_{cycle}")
        || rerun_of_tx(db, task, revision, &review)?
        || super::sprint_planning::enabled(db, task)?
        || crate::deliverables::runtime_contract(db, task)?.is_some()
        || outside_plan_decision(db, task)?.is_some()
    {
        return Ok(None);
    }
    let result: Value = serde_json::from_str(&raw)?;
    let Some(report) = result["report_ref"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && s.len() <= 256)
    else {
        return Ok(None);
    };
    let Some(findings) = result["findings"].as_array() else {
        return Ok(None);
    };
    if result["verdict"] != "REQUEST_CHANGES"
        || result["review_binding"] == UNSTABLE_HANDOFF
        || !actionable_findings(&result)
        || findings.iter().any(|f| {
            !finding_outputs(f).is_empty()
                || !f["node"].is_string()
                || f["files"]
                    .as_array()
                    .is_none_or(|files| !files.iter().all(Value::is_string))
        })
    {
        return Ok(None);
    }
    let (plan, graph) = RepairGraph::load(db, task, revision)?;
    let Some(nodes) = plan["tasks"].as_array() else {
        return Ok(None);
    };
    // Outcomes explicitly scheduled after verification keep that ordering.
    // Only an outside-plan decision needs a different continuation.
    if plan["deliverable"] == super::plan::ANSWER
        || plan["private_handoff_review"].is_object()
        || plan["typed_output_bindings"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    {
        return Ok(None);
    }
    let routes = repair_routes(db, task, revision, cycle, &result, &graph.scopes)?;
    let denied = super::steering::denials(db, task)?;
    // Missing evidence can travel with a repair already assigned to its
    // producer. Never reopen an independent completed node on this route.
    let evidence = group_evidence(db, task, revision, findings, |node| {
        routes.grouped.contains_key(node)
    })?;
    if !evidence.is_empty() {
        let Some(assignment) = assignment.as_deref() else {
            return Ok(None);
        };
        let errors = finding_scope_errors(db, task, assignment, findings, true)?;
        if !errors.references.is_empty()
            || !errors.files.is_empty()
            || errors.sprint_findings_required
            || evidence.keys().any(|id| !routes.grouped.contains_key(id))
        {
            return Ok(None);
        }
    }
    if routes.fallback.is_some()
        || routes.grouped.is_empty()
        || routes.objectives.iter().any(|(node, text)| {
            let extra = evidence.get(node).map_or(0, |items| {
                EVIDENCE_GUIDANCE.len() + evidence_requests(items).chars().count()
            });
            text.chars().count() + extra + COORDINATOR_GUIDANCE.len() + 800 > 8000
        })
        || routes.grouped.keys().any(|id| {
            id.starts_with('_')
                || !nodes.iter().any(|n| {
                    n["id"] == id.as_str() && !crate::scheduler::policy::plan_node_read_only(n)
                })
                || graph.scopes[id].iter().any(|path| {
                    denied
                        .iter()
                        .any(|d| crate::scheduler::policy::overlaps(path, d))
                })
        })
    {
        return Ok(None);
    }
    let history = db.prepare(
        "SELECT revision,node_id,stage,json_extract(result_json,'$.report_ref'),
                json_extract(result_json,'$.verdict'),json_array_length(result_json,'$.findings'),
                CASE WHEN stage='review' THEN substr(json_extract(result_json,'$.findings[0].fix'),1,300) END
         FROM runtime_nodes WHERE task_id=?1 AND revision BETWEEN ?2 AND ?3
           AND status='completed' AND stage IN ('review','execution')
           AND NOT (revision=?3 AND node_id=?4)
           AND json_type(result_json,'$.report_ref')='text'
           AND length(json_extract(result_json,'$.report_ref')) BETWEEN 1 AND 256
         ORDER BY revision DESC,rowid DESC LIMIT 12")?
        .query_map((task, lineage_start_tx(db, task)?, revision, &review), |r| {
            Ok(json!({"revision":r.get::<_,i64>(0)?,"node":r.get::<_,String>(1)?,
                "stage":r.get::<_,String>(2)?,"report_ref":r.get::<_,String>(3)?,
                "verdict":r.get::<_,Option<String>>(4)?,"finding_count":r.get::<_,Option<i64>>(5)?,
                "first_finding_preview":r.get::<_,Option<String>>(6)?}))
        })?.collect::<Result<Vec<_>, _>>()?;
    let mut report_refs = vec![json!(report)];
    report_refs.extend(history.iter().map(|h| h["report_ref"].clone()));
    let digest = crate::digest(&serde_json::to_vec(&(
        task,
        revision,
        cycle,
        &review,
        assignment,
        &raw,
        &plan,
        &graph.rows,
        &graph.scopes,
        &routes.objectives,
        repeat_window_tx(db, task)?,
    ))?);
    let mut preview = Vec::new();
    let mut remaining = 12 * 1024;
    for finding in findings.iter().take(16) {
        let size = serde_json::to_vec(finding)?.len();
        if size > remaining {
            break;
        }
        remaining -= size;
        preview.push(finding);
    }
    if preview.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        json!({"revision":revision,"cycle":cycle,"review":review,"digest":digest,
        "report_ref":report,"findings":preview,"finding_count":findings.len(),
        "findings_truncated":preview.len()!=findings.len(),"history":history,"report_refs":report_refs}),
    ))
}

/// Re-read the authoritative review inside the resume transaction. No branch
/// ids, scopes or finding contents are taken from the coordinator's decision.
pub(super) fn apply_targeted_recovery_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    packet: &Value,
    guidance: &str,
) -> CoreResult<bool> {
    if guidance.trim().is_empty()
        || guidance.chars().count() > 800
        || targeted_recovery_packet(db, task, revision)?.as_ref() != Some(packet)
    {
        return Ok(false);
    }
    domain::settle_recovery_tx(db, task, TaskState::Reviewing)?;
    let (cycle, review, raw): (i64, String, String) = db.query_row(
        "SELECT t.review_cycle,n.node_id,n.result_json
         FROM runtime_tasks t JOIN runtime_nodes n USING(task_id,revision)
         WHERE t.task_id=? AND t.revision=? AND n.node_id=?",
        (task, revision, packet["review"].as_str()),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    schedule_repairs_tx(
        db,
        task,
        revision,
        review,
        cycle,
        serde_json::from_str(&raw)?,
        Some(guidance),
    )?;
    Ok(true)
}

fn schedule_repairs_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    review: String,
    cycle: i64,
    result: Value,
    guidance: Option<&str>,
) -> CoreResult<()> {
    let (mut plan, graph) = RepairGraph::load(db, task, revision)?;
    let rows = &graph.rows;
    let scopes = &graph.scopes;
    if rows.is_empty() {
        return refuse("execution_nodes_missing");
    }
    let findings = result["findings"].as_array();
    if findings.is_none_or(Vec::is_empty)
        && rows.len() > 1
        && domain::return_to_coordinator_tx(db, task, "review_changes_without_findings")?
    {
        event_tx(
            db,
            task,
            "REVIEW_CHANGES_REQUESTED",
            json!({"review":review,"fixes":[],"targeted":false,"fallback":"no_findings","returned":true}),
        )?;
        return Ok(());
    }
    let RepairRoutes {
        grouped,
        fallback,
        objectives,
    } = repair_routes(db, task, revision, cycle, &result, &graph.scopes)?;
    if guidance.is_some() && (fallback.is_some() || grouped.is_empty()) {
        return refuse("technical_recovery_not_current");
    }
    // A repair file that no current branch owns (its node was replanned away, or a
    // cross-cutting contract nobody holds) has no branch to repair it. The fallback
    // below would hand every finding to every branch, so with several branches the
    // coordinator plans the repair instead, with the complete findings.
    let unowned: BTreeSet<&str> = findings
        .into_iter()
        .flatten()
        .filter(|f| !evidence_finding(f))
        .flat_map(|f| f["files"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .filter(|path| {
            safe_finding_path(path)
                && !scopes
                    .values()
                    .any(|scope| scope.iter().any(|allowed| matches(path, allowed)))
        })
        .collect();
    // Each slice validated its own packet before the merge. The representative
    // packet cannot establish ownership for another slice's findings. A local
    // repair without a current owner always requires a new plan.
    let local_unowned = findings.into_iter().flatten().any(|finding| {
        !evidence_finding(finding)
            && finding["cross_cutting"] == false
            && finding["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|path| unowned.contains(path))
    });
    if !unowned.is_empty()
        && (rows.len() > 1 || local_unowned)
        && domain::return_to_coordinator_tx(db, task, "review_findings_unowned")?
    {
        let routes = finding_routes(
            db,
            task,
            revision,
            revision,
            findings.map_or(&[], Vec::as_slice),
        )?;
        event_tx(
            db,
            task,
            "REVIEW_CHANGES_REQUESTED",
            json!({"review":review,"revision":revision,"fixes":[],"targeted":false,
                "fallback":fallback,"returned":true,"unowned_files":unowned,
                "findings":result["findings"],"finding_routes":routes}),
        )?;
        return Ok(());
    }
    // An exhausted return budget must not give an unrelated branch the repair.
    if local_unowned {
        domain::stop_tx(db, task, "review_findings_unowned")?;
        return Ok(());
    }
    // The files the findings for one fix name: its own findings, or every finding
    // when the fix is not targeted.
    let named = |id: &str| -> CoreResult<Vec<String>> {
        if let Some(items) = grouped.get(id).filter(|_| fallback.is_none()) {
            return Ok(items
                .iter()
                .flat_map(|(_, assigned, _)| assigned.iter().cloned())
                .collect());
        }
        let mut files = Vec::new();
        for item in findings.into_iter().flatten() {
            files.extend(
                strings(&item["files"])?
                    .into_iter()
                    .filter(|path| safe_finding_path(path)),
            );
        }
        Ok(files)
    };
    let mut fixes = Vec::new();
    let evidence_groups = group_evidence(
        db,
        task,
        revision,
        findings.map_or(&[], Vec::as_slice),
        |base| grouped.contains_key(base) || (fallback.is_some() && scopes.contains_key(base)),
    )?;
    let mut evidence_destinations: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (destination, items) in &evidence_groups {
        let writing = grouped.contains_key(destination)
            || (fallback.is_some() && scopes.contains_key(destination));
        let id = if writing {
            format!("_fix_{cycle}_{destination}")
        } else {
            destination.clone()
        };
        for finding in items {
            let source = finding["node"].as_str().unwrap();
            let destinations = evidence_destinations.entry(source).or_default();
            if !destinations.contains(&id) {
                destinations.push(id.clone());
            }
        }
        if writing {
            continue;
        }
        return_evidence_tx(db, task, revision, destination, &review, &result, items)?;
        fixes.push(id.clone());
        if items
            .iter()
            .any(|finding| !finding_outputs(finding).is_empty())
        {
            let publisher = format!("_fix_{cycle}_{destination}");
            let scope: String = db.query_row(
                "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                (task, revision, destination),
                |row| row.get(0),
            )?;
            let publisher_objective = format!(
                "Republish only the explicitly requested typed output after reading the prior producer report and the new evidence report. Use the normal typed-output contract.\n{}",
                evidence_requests(items)
            );
            db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
                VALUES (?,?,?,'worker-general',?,?,?,'execution','pending')",
                (task, revision, &publisher, publisher_objective,
                 json!([review, id]).to_string(), scope))?;
            for finding in items {
                let source = finding["node"].as_str().unwrap();
                let destinations = evidence_destinations.entry(source).or_default();
                if !destinations.contains(&publisher) {
                    destinations.push(publisher.clone());
                }
            }
            fixes.push(publisher);
        }
    }
    for (id, role, _, _, _) in rows {
        if fallback.is_none() && !grouped.contains_key(id) {
            continue;
        }
        let scope = &scopes[id];
        // File classes distinguish focused documentation/testing repairs from
        // the original work's domain without introducing another worker role.
        let files = named(id)?;
        let inherited = repair_routing(&plan, id, role, scope, &files, "runtime_review_repair");
        let mut deps = vec![review.clone()];
        // A typed-output correction must receive the previous accepted body
        // from the exact current producer. This is a report dependency, not a
        // permission grant: evidence-only findings never add it or acquire the
        // producer's output ownership.
        let typed_repair = findings.into_iter().flatten().any(|finding| {
            finding["node"]
                .as_str()
                .is_some_and(|node| base_node(node) == id)
                && !finding_outputs(finding).is_empty()
        });
        if typed_repair {
            deps.push(id.clone());
            // On a later review cycle the binding may already point at the
            // previous repair node (for example `_fix_1_map`). Keep that
            // report in the new worker's predecessor set before the binding
            // is moved to this cycle's repair node. This is report lineage,
            // not an additional publication permission.
            let requested = findings
                .into_iter()
                .flatten()
                .filter(|finding| !finding_outputs(finding).is_empty())
                .filter(|finding| {
                    finding["node"]
                        .as_str()
                        .is_some_and(|node| base_node(node) == id)
                })
                .flat_map(finding_outputs)
                .collect::<Vec<_>>();
            for binding in plan["typed_output_bindings"]
                .as_array()
                .into_iter()
                .flatten()
            {
                let Some(owner) = binding["node"].as_str() else {
                    continue;
                };
                if owner == id
                    || !requested
                        .iter()
                        .any(|output| value_matches_binding(output, binding))
                {
                    continue;
                }
                if !deps.contains(&owner.to_owned()) {
                    deps.push(owner.to_owned());
                }
            }
        }
        if fallback.is_some() {
            for (parent, ..) in rows {
                if graph.parents[id].contains(parent) {
                    deps.push(format!("_fix_{cycle}_{parent}"));
                }
            }
        } else {
            deps.extend(graph.dependencies(id, cycle, &grouped));
        }
        let mut objective = if fallback.is_some() {
            format!(
                "Address review findings within the assigned scope: {}",
                result["summary"].as_str().unwrap_or("")
            )
        } else {
            objectives[id].clone()
        };
        if let Some(evidence) = evidence_groups.get(id.as_str()) {
            objective.push_str(EVIDENCE_GUIDANCE);
            objective.push_str(&evidence_requests(evidence));
        }
        if let Some(guidance) = guidance {
            objective.push_str(COORDINATOR_GUIDANCE);
            objective.push_str(guidance);
        }
        let fix = format!("_fix_{cycle}_{id}");
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
            VALUES (?,?,?,'worker-general',?,?,?,'execution','pending')",(task,revision,&fix,objective,json!(deps).to_string(),json!(scope).to_string()))?;
        super::plan::record_node_routing_tx(db, task, &fix, &inherited)?;
        fixes.push(fix);
    }
    // A repair/evidence node is the publisher for the same typed output as its
    // original execution node. Move the durable binding before the next
    // assignment is issued; leaving it on the completed producer makes the new
    // node look foreign to write_report even though it is the runtime-selected
    // continuation of that producer.
    let selected_outputs = |source: &str, binding: &Value| {
        let requested: Vec<&Value> = findings
            .into_iter()
            .flatten()
            .filter(|finding| !finding_outputs(finding).is_empty())
            .filter(|finding| {
                finding["node"]
                    .as_str()
                    .is_some_and(|node| base_node(node) == source)
            })
            .flat_map(finding_outputs)
            .collect();
        // A repair without an explicit typed output claim must not acquire
        // every producer permission. Rebind only the exact output named by
        // this finding; unrelated outputs remain with their original owner.
        requested
            .iter()
            .any(|output| value_matches_binding(output, binding))
    };
    let rebound = if let Some(bindings) = plan
        .get_mut("typed_output_bindings")
        .and_then(Value::as_array_mut)
    {
        let mut changed = false;
        for binding in bindings {
            let Some(original) = binding["node"].as_str().map(base_node).map(str::to_owned) else {
                continue;
            };
            if !selected_outputs(&original, binding) {
                continue;
            }
            // Continuing the original node preserves ownership. Only a
            // separate, explicitly scheduled publisher can receive the binding.
            let replacement = fixes
                .iter()
                .find(|candidate| repair_rebinds_output(candidate, &original));
            if let Some(replacement) = replacement {
                binding["node"] = json!(replacement);
                changed = true;
            }
        }
        changed
    } else {
        false
    };
    if rebound {
        // record_node_routing_tx above writes routing into plan_json. Re-read
        // that current value before changing bindings so the ownership update
        // cannot overwrite newly recorded route/competency metadata.
        let raw: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |row| row.get(0),
        )?;
        let mut current: Value = serde_json::from_str(&raw)?;
        current["typed_output_bindings"] = plan["typed_output_bindings"].clone();
        let updated = current.to_string();
        db.execute(
            "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
            (&updated, task),
        )?;
    }
    let mut routes = finding_routes(
        db,
        task,
        revision,
        revision,
        findings.map_or(&[], Vec::as_slice),
    )?;
    for route in &mut routes {
        if route["evidence_only"] == true {
            route["repair_nodes"] = json!(evidence_destinations
                .get(route["source_node"].as_str().unwrap_or_default())
                .cloned()
                .unwrap_or_default());
            continue;
        }
        let scheduled: Vec<String> = if fallback.is_none() {
            route["current_plan_nodes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|node| format!("_fix_{cycle}_{node}"))
                .filter(|node| fixes.contains(node))
                .collect()
        } else {
            Vec::new()
        };
        route["repair_nodes"] = json!(scheduled);
    }
    event_tx(
        db,
        task,
        "REVIEW_CHANGES_REQUESTED",
        json!({"review":review,"revision":revision,"fixes":fixes,"targeted":fallback.is_none(),"fallback":fallback,
            "findings":result["findings"],"finding_routes":routes}),
    )?;
    if guidance.is_some() {
        event_tx(
            db,
            task,
            "TARGETED_REVIEW_REPAIR_ASSIGNED",
            json!({"revision":revision,"review":review,"cycle":cycle,"fixes":fixes}),
        )?;
    }
    domain::state_tx(db, task, TaskState::Executing, None)
}
