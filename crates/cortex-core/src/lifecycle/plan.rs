//! Transactional plan intake. Schema validation happens at the authenticated gateway.
use super::{domain, event_tx, request_tx, MAX_NODES};
use crate::{
    error::refuse,
    scheduler::{self, policy},
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeSet;
mod handoff;
pub use handoff::{coordinator_handed_off, handoff_coordinator_tx};
mod outcome_source;
pub(crate) mod recovery_execution;
pub use recovery_execution::{record_execution_inputs_tx, reopened_execution, ReopenedManifest};
mod service_order;
const CONSULTATION: &str = "_consultation";
const RESERVED_ROLES: [&str; 3] = ["code-reviewer", "build-verification", "senior-consultant"];
pub const PLANNABLE_ROLES: [&str; 2] = ["explorer", "general"];
/// A plan's deliverable. An answer plan only investigates: its workers are read-only,
/// no review, verification or synthesis runs, and the coordinator answers the owner
/// from the finished workers' reports. Changes (the default) keep every gate.
pub const ANSWER: &str = "answer";
pub const CHANGES: &str = "changes";
/// Answer plans one owner message may start: the first, then one more that names
/// the piece the first could not establish.
pub const MAX_ANSWER_PLANS: i64 = 2;
/// Recorded when every worker of an answer plan finished (no review or verification runs).
pub const ANSWER_PLAN_FINISHED: &str = "ANSWER_PLAN_FINISHED";
/// The coordinator's continuation reason after an answer plan finished.
pub const ANSWER_PLAN_RESULTS_READY: &str = "answer_plan_results_ready";

/// The deliverable a plan declares (`changes` when it names none).
pub fn deliverable_of(plan: &Value) -> CoreResult<&'static str> {
    match plan.get("deliverable") {
        None | Some(Value::Null) => Ok(CHANGES),
        Some(v) if v == ANSWER => Ok(ANSWER),
        Some(v) if v == CHANGES => Ok(CHANGES),
        _ => refuse("invalid_plan_deliverable"),
    }
}

/// Whether the plan in force of the task is an answer plan.
pub fn answer_plan(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(plan_in_force(db, task)?.is_some_and(|plan| plan["deliverable"] == ANSWER))
}

/// Answer plans accepted since the owner last spoke or the task was reopened.
pub(crate) fn answer_plans_since_owner_input(db: &Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='PLAN_ACCEPTED'
         AND json_extract(payload_json,'$.plan.deliverable')='answer'
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type IN ('USER_STEERING','TASK_REOPENED','USER_ANSWER_RECEIVED')),0)",
        [task],
        |r| r.get(0),
    )?)
}

/// Complexity used for a runtime-created review of a submitted sprint plan.
/// Reviews inherit the most demanding task in the plan; missing or malformed
/// values deliberately keep the normal default used by the public schema.
pub(crate) fn review_complexity(tasks: &Value) -> &'static str {
    let rank = |value: &str| match value {
        "low" => 0,
        "normal" => 1,
        "high" => 2,
        _ => 1,
    };
    let best = tasks
        .as_array()
        .into_iter()
        .flatten()
        .map(|task| task["complexity"].as_str().unwrap_or("normal"))
        .map(rank)
        .max()
        .unwrap_or(1);
    ["low", "normal", "high"][best]
}

/// Retained role identities keep their original tool catalogue, routing and
/// access checks. Only instruction assembly resolves a role to a base profile.
pub fn legacy_profile(role: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match role {
        "worker-accessibility-auditor" => ("worker-explorer", &["accessibility"]),
        "worker-accessibility-fixer" => ("worker-general", &["accessibility"]),
        "worker-architect" => ("worker-explorer", &["architecture"]),
        "worker-backend-dev" => ("worker-general", &["backend"]),
        "worker-data-engineer" => ("worker-general", &["data"]),
        "worker-database-architect" => ("worker-explorer", &["database"]),
        "worker-debugger" => ("worker-general", &["debugging"]),
        "worker-devops-engineer" => ("worker-general", &["operations"]),
        "worker-frontend-dev" => ("worker-general", &["frontend"]),
        "worker-fullstack-dev" => ("worker-general", &["backend", "frontend"]),
        "worker-mobile-dev" => ("worker-general", &["mobile"]),
        "worker-performance-engineer" => ("worker-explorer", &["performance"]),
        "worker-planner" => ("worker-explorer", &["planning"]),
        "worker-qa-engineer" => ("worker-general", &["testing"]),
        "worker-refactorer" => ("worker-general", &["refactoring"]),
        "worker-security-auditor" => ("worker-explorer", &["security"]),
        "worker-technical-writer" => ("worker-general", &["documentation"]),
        "worker-ux-designer" => ("worker-explorer", &["ux"]),
        _ => return None,
    })
}

pub const COMPETENCIES: &[&str] = &[
    "accessibility",
    "architecture",
    "backend",
    "data",
    "database",
    "debugging",
    "documentation",
    "frontend",
    "mobile",
    "operations",
    "performance",
    "planning",
    "refactoring",
    "security",
    "testing",
    "ux",
];

fn validated_competencies(value: &Value) -> CoreResult<BTreeSet<&str>> {
    let items = value
        .as_array()
        .filter(|items| items.len() <= 4)
        .ok_or(CoreError::Refused("invalid_plan_competencies"))?;
    let mut ids = BTreeSet::new();
    for item in items {
        let id = item
            .as_str()
            .filter(|id| COMPETENCIES.contains(id))
            .ok_or(CoreError::Refused("invalid_plan_competencies"))?;
        if !ids.insert(id) {
            return refuse("invalid_plan_competencies");
        }
    }
    Ok(ids)
}

fn validate_competency_decision(node: &Value) -> CoreResult<()> {
    let selected = node
        .get("competencies")
        .ok_or(CoreError::Refused("plan_competencies_required"))?;
    let modules = validated_competencies(selected)?;
    if modules.is_empty() && node.get("base_sufficiency_reason").is_none() {
        return refuse("plan_base_sufficiency_reason_required");
    }
    Ok(())
}

/// Exact authored selection, with absence preserved for pre-contract plans.
pub fn competency_decision(node: &Value) -> Option<Value> {
    let selected = node.get("competencies")?;
    let mut decision = json!({"competencies":selected});
    if let Some(reason) = node.get("base_sufficiency_reason") {
        decision["base_sufficiency_reason"] = reason.clone();
    }
    if let Some(source) = node.get("competency_decision_source") {
        decision["source"] = source.clone();
    }
    Some(decision)
}

pub fn assignment_competencies(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Vec<String>> {
    let source: Option<(String, String, Option<String>)> = db
        .query_row(
            "SELECT n.node_id,n.role,t.plan_json FROM runtime_nodes n JOIN runtime_tasks t
          ON t.task_id=n.task_id AND t.revision=n.revision
          WHERE n.task_id=? AND n.assignment_ref=? AND n.stage='execution'",
            (task, assignment),
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((node, role, plan)) = source else {
        return Ok(Vec::new());
    };
    let plan = serde_json::from_str(plan.as_deref().unwrap_or("{}"))?;
    let data = node_routing(&plan, &node);
    data.get("competencies").map_or_else(
        || {
            Ok(legacy_profile(&role)
                .map_or(&[][..], |(_, ids)| ids)
                .iter()
                .map(|id| (*id).to_owned())
                .collect())
        },
        |items| {
            Ok(validated_competencies(items)?
                .into_iter()
                .map(str::to_owned)
                .collect())
        },
    )
}

fn unprefixed_role(role: &str) -> &str {
    role.strip_prefix("worker-").unwrap_or(role)
}

pub fn role(value: &str) -> CoreResult<String> {
    if RESERVED_ROLES.contains(&unprefixed_role(value)) {
        return refuse("runtime_reserved_role");
    }
    let role = if value.starts_with("worker-") {
        value.to_owned()
    } else {
        format!("worker-{value}")
    };
    if ![
        "accessibility-auditor",
        "accessibility-fixer",
        "architect",
        "backend-dev",
        "data-engineer",
        "database-architect",
        "debugger",
        "devops-engineer",
        "explorer",
        "frontend-dev",
        "fullstack-dev",
        "general",
        "mobile-dev",
        "performance-engineer",
        "planner",
        "qa-engineer",
        "refactorer",
        "security-auditor",
        "technical-writer",
        "ux-designer",
    ]
    .iter()
    .any(|r| role == format!("worker-{r}"))
    {
        return refuse("unknown_worker_role");
    }
    Ok(role)
}
pub fn verification(v: &Value) -> CoreResult<Vec<Vec<String>>> {
    let commands = v
        .as_array()
        .filter(|a| (1..=16).contains(&a.len()))
        .ok_or(CoreError::Refused("verification_required"))?;
    let mut entries = Vec::new();
    let mut parsed = Vec::with_capacity(commands.len());
    for (index, v) in commands.iter().enumerate() {
        let result: CoreResult<Vec<String>> = (|| {
            let a = v
                .as_array()
                .filter(|a| (1..=64).contains(&a.len()))
                .ok_or(CoreError::Refused("invalid_verification_command"))?;
            a.iter()
                .map(|v| {
                    let s = v
                        .as_str()
                        .filter(|s| !s.is_empty() && s.chars().count() <= 4096 && !s.contains('\0'))
                        .ok_or(CoreError::Refused("invalid_verification_command"))?;
                    if ["<", ">", ">>", "|", "&&", "||", ";", "(", ")"].contains(&s)
                        || s.contains("$(")
                        || s.contains('`')
                    {
                        return refuse("verification_shell_syntax");
                    }
                    Ok(s.to_owned())
                })
                .collect()
        })();
        match result {
            Ok(argv) => parsed.push(argv),
            Err(error) => entries.push((index, error.code())),
        }
    }
    if let Some((_, code)) = entries.first() {
        return Err(CoreError::VerificationEntries {
            code: *code,
            entries,
        });
    }
    Ok(parsed)
}

/// Routing fields a node carries into model/route selection.
pub const ROUTING_FIELDS: [&str; 5] = [
    "complexity",
    "work_kind",
    "provider",
    "model",
    "model_reason",
];

/// Whether the coordinator explicitly requested pipelined reviews of completed
/// execution nodes while sibling nodes are still running. Final independent
/// review is always required and does not consult this switch.
pub fn intermediate_reviews_enabled(plan: &Value) -> bool {
    plan.get("review_policy")
        .and_then(Value::as_object)
        .and_then(|policy| policy.get("intermediate"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}
/// Routing view of a node: a planned node's own entry, or the routing recorded for
/// a runtime-created node (fix, review). Unknown nodes route with defaults.
pub fn node_routing(plan: &Value, node: &str) -> Value {
    plan["tasks"]
        .as_array()
        .and_then(|tasks| tasks.iter().find(|n| n["id"] == node))
        .cloned()
        .or_else(|| plan["routing"].get(node).cloned())
        .unwrap_or_else(|| json!({}))
}
/// Keep only the routing fields of a planned node.
pub fn routing_fields(node: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ROUTING_FIELDS {
        if let Some(v) = node.get(key).filter(|v| !v.is_null()) {
            out.insert(key.to_owned(), v.clone());
        }
    }
    Value::Object(out)
}
/// Store routing for a runtime-created node beside the accepted plan, so routing
/// finds it by node id. A replan replaces `plan_json`, which scopes it to its revision.
pub fn record_node_routing_tx(
    db: &Transaction<'_>,
    task: &str,
    node: &str,
    routing: &Value,
) -> CoreResult<()> {
    let raw: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let Some(raw) = raw else { return Ok(()) };
    let mut plan: Value = serde_json::from_str(&raw)?;
    let Some(object) = plan.as_object_mut() else {
        return Ok(());
    };
    let entry = object.entry("routing").or_insert_with(|| json!({}));
    if let Some(entry) = entry.as_object_mut() {
        entry.insert(node.to_owned(), routing.clone());
    }
    db.execute(
        "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
        (plan.to_string(), task),
    )?;
    Ok(())
}
/// Most goal outcomes one plan names.
pub const MAX_OUTCOMES: usize = 32;
pub(crate) fn outcome_id(v: &Value) -> Option<&str> {
    v.as_str().filter(|id| {
        id.len() <= 64
            && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    })
}
fn blank(v: &Value) -> bool {
    v.as_str().is_none_or(|s| s.trim().is_empty())
}
pub fn check_outcome_limit(existing: usize, proposed: usize) -> CoreResult<()> {
    if proposed > MAX_OUTCOMES {
        return Err(CoreError::PlanOutcomeLimit {
            existing,
            proposed,
            maximum: MAX_OUTCOMES,
        });
    }
    Ok(())
}

/// The required results of the goal a plan names (`plan.outcomes`), each delivered
/// by a node (`delivers`) or explicitly deferred with its reason. A deferred
/// outcome stays part of the goal: completion still needs it done.
fn validate_outcomes(
    plan: &Value,
    allow_legacy_verification: bool,
    finish_handoff: bool,
) -> CoreResult<BTreeSet<String>> {
    let outcomes = plan["outcomes"]
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or(CoreError::Refused("plan_outcomes_required"))?;
    check_outcome_limit(0, outcomes.len())?;
    let mut ids = BTreeSet::new();
    let mut deferred = BTreeSet::new();
    for outcome in outcomes {
        let fields = outcome
            .as_object()
            .ok_or(CoreError::Refused("invalid_plan_outcome"))?;
        if fields.keys().any(|k| {
            ![
                "id",
                "statement",
                "deferred",
                "deferred_by",
                "after_verification",
                "ready_action",
            ]
            .contains(&k.as_str())
        }) {
            return refuse("invalid_plan_outcome");
        }
        let id = outcome_id(&outcome["id"]).ok_or(CoreError::Refused("invalid_plan_outcome"))?;
        // An entry without a statement refers to an outcome of the plan in force by its
        // id; acceptance fills the recorded statement (`carry_outcomes`).
        let statement = outcome.get("statement").filter(|v| !v.is_null());
        if !ids.insert(id.to_owned()) || statement.is_some_and(blank) {
            return refuse("invalid_plan_outcome");
        }
        match outcome.get("deferred").filter(|v| !v.is_null()) {
            Some(reason) if blank(reason) => {
                return refuse("plan_outcome_deferral_reason_required")
            }
            Some(_) => {
                deferred.insert(id.to_owned());
            }
            None => {}
        }
        if let Some(after) = outcome.get("after_verification") {
            if after != true
                || !deferred.contains(id)
                || plan["verification"].as_array().is_none_or(Vec::is_empty)
            {
                return refuse("plan_outcome_verification_order");
            }
        }
    }
    let requires = match plan.get("verification_requires_outcomes") {
        Some(value) => {
            let values = value
                .as_array()
                .ok_or(CoreError::Refused("invalid_verification_outcomes"))?;
            let mut required = BTreeSet::new();
            for value in values {
                let id =
                    outcome_id(value).ok_or(CoreError::Refused("invalid_verification_outcomes"))?;
                if !ids.contains(id) || !required.insert(id.to_owned()) {
                    return refuse("invalid_verification_outcomes");
                }
            }
            required
        }
        None if !allow_legacy_verification
            && outcomes
                .iter()
                .any(|outcome| outcome["after_verification"] == true) =>
        {
            return refuse("verification_outcomes_required");
        }
        None => BTreeSet::new(),
    };
    if outcomes.iter().any(|outcome| {
        outcome["after_verification"] == true
            && outcome["id"]
                .as_str()
                .is_some_and(|id| requires.contains(id))
    }) {
        return refuse("plan_outcome_verification_order");
    }
    let mut delivered = BTreeSet::new();
    for node in plan["tasks"].as_array().into_iter().flatten() {
        let Some(list) = node.get("delivers").filter(|v| !v.is_null()) else {
            continue;
        };
        let list = list
            .as_array()
            .ok_or(CoreError::Refused("invalid_plan_node"))?;
        let mut own = BTreeSet::new();
        for id in list {
            let id = outcome_id(id).ok_or(CoreError::Refused("plan_outcome_unknown"))?;
            if !ids.contains(id) {
                return refuse("plan_outcome_unknown");
            }
            if !own.insert(id) {
                return refuse("invalid_plan_node");
            }
            delivered.insert(id.to_owned());
        }
    }
    // An outcome carried forward from the approved review of the plan in force needs no
    // delivering task, and is never also delivered or deferred. Its binding to that
    // review is checked against the retained records at acceptance (`bind_carried_tx`).
    let carried = carried_ids(plan, &ids)?;
    if carried
        .iter()
        .any(|id| delivered.contains(id) || deferred.contains(id))
    {
        return refuse("plan_carry_forward_conflict");
    }
    for id in &ids {
        match (
            delivered.contains(id) || carried.contains(id),
            deferred.contains(id),
        ) {
            (false, false) => return refuse("plan_outcome_uncovered"),
            (true, true) => return refuse("plan_outcome_deferral_conflict"),
            _ => {}
        }
    }
    if delivered.is_empty()
        && !finish_handoff
        && outcomes
            .iter()
            .any(|outcome| outcome["after_verification"] == true)
    {
        return refuse("plan_outcome_verification_order");
    }
    Ok(ids)
}
/// The plan field that carries forward outcomes the independent review of the plan in
/// force already approved as delivered. A submitted entry is `{id, report_ref}`; the
/// runtime stores it with `report_digest`, `review_node` and `plan_revision`.
pub const CARRIED: &str = "carried_outcomes";
const CARRIED_KEYS: [&str; 5] = [
    "id",
    "report_ref",
    "report_digest",
    "review_node",
    "plan_revision",
];

fn report_id(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        s.len() == 14
            && s.starts_with("r_")
            && s.as_bytes()[2..]
                .iter()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
    })
}

/// The outcome ids a plan carries forward. Structure only: each entry names an outcome
/// of this plan once and the report id of the approving review; the binding to the
/// retained review is checked at acceptance ([`bind_carried_tx`]).
fn carried_ids(plan: &Value, ids: &BTreeSet<String>) -> CoreResult<BTreeSet<String>> {
    let invalid = || CoreError::Refused("invalid_plan_carry_forward");
    let Some(list) = plan.get(CARRIED).filter(|v| !v.is_null()) else {
        return Ok(BTreeSet::new());
    };
    let list = list
        .as_array()
        .filter(|a| a.len() <= MAX_OUTCOMES)
        .ok_or_else(invalid)?;
    let mut out = BTreeSet::new();
    for entry in list {
        let fields = entry.as_object().ok_or_else(invalid)?;
        if fields.keys().any(|k| !CARRIED_KEYS.contains(&k.as_str())) {
            return Err(invalid());
        }
        let id = outcome_id(&entry["id"]).ok_or_else(invalid)?;
        // An absent report_ref is allowed: the runtime binds the id to its own record.
        let report_ok = entry
            .get("report_ref")
            .is_none_or(|r| r.is_null() || report_id(r).is_some());
        if !report_ok || !out.insert(id.to_owned()) {
            return Err(invalid());
        }
        if !ids.contains(id) {
            return refuse("plan_outcome_unknown");
        }
    }
    Ok(out)
}

/// The outcomes of the plan in force that a replacement plan may carry forward, each
/// `{id, report_ref, report_digest, review_node, plan_revision}`: the outcomes the
/// latest independent review of the plan in force approved as delivered, bound to that
/// review's exact published report, plus the outcomes the plan in force itself carried
/// forward from an earlier approving review ([`inherited_carried`]). Empty when neither
/// exists (never inferred from an absent or unpublished review).
pub fn carry_forward_candidates(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT node_id,result_json FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage='review' AND status='completed'
               AND result_json IS NOT NULL ORDER BY rowid DESC LIMIT 1",
            (task, revision),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let latest = row
        .filter(|(node, _)| {
            !super::sprint_planning::is_plan_review(node)
                && !super::sprint_impact::is_revision_review(node)
        })
        .map(|(node, raw)| Ok::<_, CoreError>((node, serde_json::from_str::<Value>(&raw)?)))
        .transpose()?;
    let mut candidates = match &latest {
        Some((node, result)) => approved_deliveries(db, task, revision, node, result)?,
        None => Vec::new(),
    };
    for entry in inherited_carried(db, task, latest.as_ref().map(|(_, r)| r))? {
        if !candidates.iter().any(|c| c["id"] == entry["id"]) {
            candidates.push(entry);
        }
    }
    Ok(candidates)
}

/// The latest edition digest of one of the task's published reports.
fn report_digest(db: &Connection, task: &str, report: &str) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT e.digest FROM reports r JOIN editions e ON e.report_id=r.id
             WHERE r.task_id=? AND r.id=? AND r.kind='report' ORDER BY e.sequence DESC LIMIT 1",
            (task, report),
            |r| r.get(0),
        )
        .optional()?)
}

/// The outcomes one approving review delivered, bound to its retained report.
fn approved_deliveries(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    result: &Value,
) -> CoreResult<Vec<Value>> {
    let Some(report) = report_id(&result["report_ref"]).map(str::to_owned) else {
        return Ok(Vec::new());
    };
    if result["verdict"] != "APPROVE" {
        return Ok(Vec::new());
    }
    let Some(digest) = report_digest(db, task, &report)? else {
        return Ok(Vec::new());
    };
    if result["report_digest"]
        .as_str()
        .is_some_and(|recorded| recorded != digest)
    {
        return Ok(Vec::new());
    }
    let coverage = result["goal_coverage"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    Ok(task_outcomes(db, task)?
        .unwrap_or_default()
        .iter()
        .filter(|outcome| outcome["after_verification"] != true)
        .filter(|outcome| {
            let mut answers = coverage.iter().filter(|c| c["id"] == outcome["id"]);
            matches!((answers.next(), answers.next()),
                (Some(answer), None) if answer["delivered"] == true)
        })
        .map(|outcome| {
            json!({"id":outcome["id"],"report_ref":report,"report_digest":digest,
                "review_node":node,"plan_revision":revision})
        })
        .collect())
}

/// The carried outcomes of the plan in force, still bound to the approving review
/// they were carried from. A plan replaced before its own review finished keeps them
/// carryable (owner store 2026-12-11: a replan after an unreviewed carry-forward plan
/// was refused `plan_carry_forward_unbound` ten times and re-delivered approved work).
/// An entry is dropped when its report changed since, when its outcome no longer
/// exists, or when a review of the plan in force judged it not delivered (`latest`).
fn inherited_carried(
    db: &Connection,
    task: &str,
    latest: Option<&Value>,
) -> CoreResult<Vec<Value>> {
    let Some(plan) = plan_in_force(db, task)? else {
        return Ok(Vec::new());
    };
    let outcomes = task_outcomes(db, task)?.unwrap_or_default();
    let mut kept = Vec::new();
    for entry in plan[CARRIED].as_array().into_iter().flatten() {
        let (Some(report), Some(recorded)) = (
            report_id(&entry["report_ref"]),
            entry["report_digest"].as_str(),
        ) else {
            continue;
        };
        if !outcomes
            .iter()
            .any(|o| o["id"] == entry["id"] && o["after_verification"] != true)
        {
            continue;
        }
        let judged_undelivered = latest.is_some_and(|result| {
            result["goal_coverage"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["id"] == entry["id"] && c["delivered"] != true)
        });
        if judged_undelivered || report_digest(db, task, report)?.as_deref() != Some(recorded) {
            continue;
        }
        kept.push(entry.clone());
    }
    Ok(kept)
}

/// Replace each submitted carry-forward entry by the runtime's own record of it. The
/// outcome id decides: it is unique among the approved deliveries of the plan in force,
/// so a stale, foreign or missing `report_ref` is corrected to the approving review's
/// own report instead of refusing a mechanical copy. An id the latest approving review
/// did not deliver is refused (`plan_carry_forward_unbound`); nothing is carried on trust.
fn bind_carried_tx(db: &Connection, task: &str, plan: &mut Value) -> CoreResult<()> {
    let list = plan[CARRIED].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        if let Some(fields) = plan.as_object_mut() {
            fields.remove(CARRIED);
        }
        return Ok(());
    }
    let candidates = carry_forward_candidates(db, task)?;
    let mut bound = Vec::new();
    for entry in &list {
        let found = candidates
            .iter()
            .find(|c| c["id"] == entry["id"])
            .ok_or(CoreError::Refused("plan_carry_forward_unbound"))?;
        bound.push(found.clone());
    }
    plan[CARRIED] = json!(bound);
    Ok(())
}
/// What a plan refused for `plan_outcome_uncovered`, `plan_outcome_unknown`,
/// `plan_outcome_deferral_conflict` or `plan_outcome_deferral_reason_required`
/// must fix, each item named: outcomes no task delivers and none defers
/// (`uncovered`), `delivers` ids that no outcome defines (`unknown_delivers`, with
/// the task), outcomes both delivered and deferred (`delivered_and_deferred`) and
/// deferred outcomes without a usable reason (`deferral_reason_missing`).
pub fn outcome_diagnosis(plan: &Value) -> Value {
    let outcomes: Vec<&Value> = plan["outcomes"].as_array().into_iter().flatten().collect();
    let ids: Vec<&str> = outcomes.iter().filter_map(|o| o["id"].as_str()).collect();
    let mut delivered: BTreeSet<&str> = BTreeSet::new();
    let mut unknown = Vec::new();
    for node in plan["tasks"].as_array().into_iter().flatten() {
        for id in node["delivers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
        {
            if ids.contains(&id) {
                delivered.insert(id);
            } else {
                unknown.push(json!({"task":node["id"],"id":id}));
            }
        }
    }
    for id in plan[CARRIED]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| e["id"].as_str())
    {
        if ids.contains(&id) {
            delivered.insert(id);
        }
    }
    let deferred = |o: &Value| o.get("deferred").is_some_and(|d| !d.is_null());
    let pick = |f: &dyn Fn(&Value, &str) -> bool| -> Vec<Value> {
        outcomes
            .iter()
            .filter_map(|o| o["id"].as_str().filter(|id| f(o, id)).map(|id| json!(id)))
            .collect()
    };
    json!({
        "uncovered":pick(&|o, id| !delivered.contains(id) && !deferred(o)),
        "unknown_delivers":unknown,
        "delivered_and_deferred":pick(&|o, id| delivered.contains(id) && deferred(o)),
        "deferral_reason_missing":pick(&|o, _| deferred(o) && blank(&o["deferred"])),
        "defined_outcome_ids":ids,
    })
}
/// Which `plan_outcome_verification_order` condition a plan violates, in the order
/// [`validate_outcomes`] checks them: `reason`, the plan `field` to change, the
/// outcome ids involved and how to correct it. Only the plan's own ids are echoed.
pub fn verification_order_diagnosis(plan: &Value) -> Value {
    let outcomes: Vec<&Value> = plan["outcomes"].as_array().into_iter().flatten().collect();
    let id = |o: &Value| o["id"].as_str().map(str::to_owned);
    let deferred = |o: &Value| o.get("deferred").is_some_and(|d| !d.is_null());
    let has_verification = plan["verification"]
        .as_array()
        .is_some_and(|v| !v.is_empty());
    let marked: Vec<&&Value> = outcomes
        .iter()
        .filter(|o| o.get("after_verification").is_some())
        .collect();
    let ids = |list: &[&&Value]| list.iter().filter_map(|o| id(o)).collect::<Vec<_>>();
    let not_true: Vec<&&Value> = marked
        .iter()
        .copied()
        .filter(|o| o["after_verification"] != true)
        .collect();
    if !not_true.is_empty() {
        return json!({"reason":"after_verification_not_true","field":"plan.outcomes[].after_verification",
            "outcome_ids":ids(&not_true),
            "correction":"after_verification is either true or omitted. Remove it from these outcomes, or set it to true on a deferred outcome."});
    }
    let not_deferred: Vec<&&Value> = marked.iter().copied().filter(|o| !deferred(o)).collect();
    if !not_deferred.is_empty() {
        return json!({"reason":"after_verification_not_deferred","field":"plan.outcomes[].deferred",
            "outcome_ids":ids(&not_deferred),
            "correction":"Only a deferred outcome waits for verification. Give these outcomes a deferred reason, or remove after_verification and deliver them in tasks[].delivers."});
    }
    if !marked.is_empty() && !has_verification {
        return json!({"reason":"after_verification_without_verification","field":"plan.verification",
            "outcome_ids":ids(&marked),
            "correction":"An outcome deferred until after verification needs this plan's verification commands. Add the checks of the current phase to plan.verification, or remove after_verification."});
    }
    let required: BTreeSet<&str> = plan["verification_requires_outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let conflicting: Vec<&&Value> = marked
        .iter()
        .copied()
        .filter(|o| o["id"].as_str().is_some_and(|id| required.contains(id)))
        .collect();
    if !conflicting.is_empty() {
        return json!({"reason":"deferred_outcome_required_by_verification",
            "field":"plan.verification_requires_outcomes","outcome_ids":ids(&conflicting),
            "conflicting_fields":["plan.outcomes[].after_verification","plan.verification_requires_outcomes"],
            "correction":"These outcomes are deferred until after verification and also listed as inputs of that verification. Remove their ids from verification_requires_outcomes, or deliver them in this plan (tasks[].delivers) without after_verification."});
    }
    let delivered = plan["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|t| t["delivers"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .any(|d| outcomes.iter().any(|o| o["id"] == d));
    if !marked.is_empty() && !delivered {
        return json!({"reason":"no_current_delivery","field":"plan.tasks[].delivers",
            "outcome_ids":ids(&marked),"delivered_outcome_count":0,
            "correction":"A plan that defers outcomes until after verification must deliver at least one outcome now: the verification checks the current phase's work. List at least one outcome id in a task's delivers (carried_outcomes do not count), or remove after_verification and defer the outcomes to a later plan."});
    }
    json!({"reason":"unclassified","field":"plan.outcomes"})
}
/// The goal outcomes of a stored plan, or None for a plan accepted before plans
/// named them (legacy) or no plan at all.
pub fn stored_outcomes(plan: &Value) -> Option<Vec<Value>> {
    plan["outcomes"]
        .as_array()
        .filter(|a| !a.is_empty())
        .cloned()
}
/// The goal outcomes of the task's plan in force (see [`stored_outcomes`]).
pub fn task_outcomes(db: &rusqlite::Connection, task: &str) -> CoreResult<Option<Vec<Value>>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(raw
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|plan| stored_outcomes(&plan)))
}
fn same_statement(a: &Value, b: &Value) -> bool {
    let norm = |v: &Value| {
        v.as_str()
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    norm(a) == norm(b)
}
/// Every outcome of the plan in force stays in its replacement with the same
/// statement: a replan, a steering amendment or a continuation may add outcomes (an
/// owner message can add one), never drop or reword one.
pub fn require_kept_outcomes(previous: &Value, next: &Value) -> CoreResult<()> {
    if dropped_outcomes(previous, next).is_empty() {
        Ok(())
    } else {
        refuse("plan_outcome_dropped")
    }
}
/// A read-only investigation can add its own reply outcomes. Returning to
/// changes retires only those, never the changes the investigation inherited.
/// Intersect with the current plan so an applied owner exclusion stays applied.
fn replacement_baseline(
    db: &Connection,
    task: &str,
    mut previous: Value,
    next: &Value,
) -> CoreResult<Value> {
    if previous["deliverable"] == ANSWER && next["deliverable"] != ANSWER {
        let mut query = db.prepare(
            "WITH changes AS (
                SELECT payload_json FROM runtime_events WHERE task_id=?1 AND actor='runtime'
                  AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
                  AND json_type(payload_json,'$.plan')='object'
                  AND json_extract(payload_json,'$.plan.deliverable') IS NOT 'answer'
                ORDER BY id DESC LIMIT 1
             ) SELECT json_extract(o.value,'$.id') FROM changes,
                 json_each(changes.payload_json,'$.plan.outcomes') o",
        )?;
        let inherited = query
            .query_map([task], |row| row.get::<_, String>(0))?
            .collect::<Result<BTreeSet<_>, _>>()?;
        if let Some(outcomes) = previous["outcomes"].as_array_mut() {
            outcomes.retain(|o| o["id"].as_str().is_some_and(|id| inherited.contains(id)));
        }
    }
    Ok(previous)
}

/// Current outcome retention baseline after an explicit scope selection.
pub fn outcome_retention_baseline(
    db: &Connection,
    task: &str,
    next: &Value,
) -> CoreResult<Option<Value>> {
    let Some(previous) = plan_in_force(db, task)? else {
        return Ok(None);
    };
    let previous = replacement_baseline(db, task, previous, next)?;
    Ok(Some(match super::scope_reduction::current(db, task)? {
        Some(scope) => super::scope_reduction::without_excluded(&previous, &scope),
        None => previous,
    }))
}
/// The outcomes of the plan in force (`previous`) that `next` does not keep with the
/// same id and statement, verbatim (id, statement, deferred), so a refusal can name
/// exactly what the replacement must carry. An id-only entry of `next` keeps its
/// outcome (see [`carry_outcomes`]).
pub fn dropped_outcomes(previous: &Value, next: &Value) -> Vec<Value> {
    let Some(before) = stored_outcomes(previous) else {
        return Vec::new();
    };
    let after = next["outcomes"].as_array().cloned().unwrap_or_default();
    before
        .into_iter()
        .filter(|outcome| {
            !after.iter().any(|o| {
                o["id"] == outcome["id"]
                    && (o.get("statement").is_none_or(Value::is_null)
                        || same_statement(&o["statement"], &outcome["statement"]))
            })
        })
        .map(|o| verbatim(&o))
        .collect()
}
/// One outcome as the coordinator must carry it: id, exact statement and, when the
/// plan deferred it, the recorded reason.
pub fn verbatim(outcome: &Value) -> Value {
    let mut v = json!({"id":outcome["id"],"statement":outcome["statement"]});
    if outcome.get("deferred").is_some_and(|d| !d.is_null()) {
        v["deferred"] = outcome["deferred"].clone();
    }
    if outcome["deferred_by"] == RUNTIME_DEFERRED {
        v["deferred_by"] = json!(RUNTIME_DEFERRED);
    }
    if outcome["after_verification"] == true {
        v["after_verification"] = json!(true);
    }
    if let Some(action) = outcome.get("ready_action") {
        v["ready_action"] = action.clone();
    }
    v
}

pub(super) fn after_verification(plan: &Value) -> Vec<Value> {
    plan["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|outcome| outcome["after_verification"] == true)
        .map(verbatim)
        .collect()
}

pub(super) fn verified_outcomes_pending(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='VERIFIED_OUTCOMES_PENDING'
          AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))",
        [task], |row| row.get(0),
    )?)
}

/// An amendment without a marker inherits the accepted contract of its revision.
pub(super) fn outcome_order_contract(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<bool>> {
    Ok(db.query_row(
        "SELECT max(json_extract(payload_json,'$.outcome_order_contract') IS NOT NULL)
         FROM runtime_events WHERE task_id=?1 AND actor='runtime'
          AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
          AND json_extract(payload_json,'$.revision')=?2",
        (task, revision),
        |row| row.get(0),
    )?)
}

pub(super) fn legacy_deferred_after_review(
    db: &Connection,
    task: &str,
    revision: i64,
    plan: &Value,
    undelivered: &[Value],
) -> CoreResult<Vec<Value>> {
    let Ok(commands) = verification(&plan["verification"]) else {
        return Ok(Vec::new());
    };
    if undelivered.is_empty()
        || plan.get("verification_requires_outcomes").is_some()
        || plan["outcomes"]
            .as_array()
            .is_none_or(|outcomes| outcomes.len() <= undelivered.len())
        || commands
            .iter()
            .any(|argv| super::completion::trivial_command(argv))
    {
        return Ok(Vec::new());
    }
    if outcome_order_contract(db, task, revision)? != Some(false) {
        return Ok(Vec::new());
    }
    let deferred: Vec<_> = plan["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            item["deferred_by"] != RUNTIME_DEFERRED
                && item["deferred"]
                    .as_str()
                    .is_some_and(|reason| !reason.trim().is_empty())
                && undelivered
                    .iter()
                    .any(|outstanding| outstanding["id"] == item["id"])
        })
        .map(verbatim)
        .collect();
    Ok(if deferred.len() == undelivered.len() {
        deferred
    } else {
        Vec::new()
    })
}

pub(super) fn reviewed_deferred_outcomes(
    db: &Connection,
    task: &str,
    revision: i64,
    review_event: Option<i64>,
) -> CoreResult<Vec<Value>> {
    let outcomes: Option<String> = db.query_row(
        "SELECT json_extract(payload_json,'$.outcomes') FROM runtime_events
         WHERE task_id=?1 AND type='OUTCOMES_AWAITING_VERIFICATION'
         AND json_extract(payload_json,'$.revision')=?2 AND json_extract(payload_json,'$.report_ref')=
             (SELECT json_extract(payload_json,'$.result.report_ref') FROM runtime_events
               WHERE task_id=?1 AND id=?3 AND type='WORKER_COMPLETED')
         ORDER BY id DESC LIMIT 1",
        (task, revision, review_event), |row| row.get(0),
    ).optional()?;
    Ok(outcomes
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default())
}

fn require_verification_order(
    db: &Connection,
    task: &str,
    previous: &Value,
    next: &Value,
) -> CoreResult<()> {
    let removing = after_verification(previous).into_iter().any(|outcome| {
        !next["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|item| item["id"] == outcome["id"] && item["after_verification"] == true)
    });
    if !removing {
        return Ok(());
    }
    let ready: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_tasks t USING(task_id)
          WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='VERIFIED_OUTCOMES_PENDING'
          AND json_extract(e.payload_json,'$.revision')=t.revision
          AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
            AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED','TASK_REOPENED','VERIFICATION_REVISED')),0))",
        [task], |row| row.get(0),
    )?;
    if !ready {
        return refuse("plan_outcome_verification_pending");
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn intermediate_reviews_are_explicitly_coordinator_selected() {
    assert!(!intermediate_reviews_enabled(
        &serde_json::json!({"tasks": []})
    ));
    assert!(!intermediate_reviews_enabled(
        &serde_json::json!({"review_policy": {"intermediate": false}})
    ));
    assert!(intermediate_reviews_enabled(
        &serde_json::json!({"review_policy": {"intermediate": true}})
    ));
}

#[test]
fn legacy_verification_order_inherits_accepted_provenance_across_unmarked_amendments() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, actor TEXT, type TEXT, payload_json TEXT);").unwrap();
    for (task, events) in [
        ("legacy", [r#"{"revision":1}"#, r#"{"revision":1}"#]),
        (
            "new",
            [
                r#"{"revision":1,"outcome_order_contract":1}"#,
                r#"{"revision":1}"#,
            ],
        ),
    ] {
        for (kind, payload) in ["PLAN_ACCEPTED", "PLAN_AMENDED"].into_iter().zip(events) {
            db.execute("INSERT INTO runtime_events(task_id,actor,type,payload_json) VALUES (?,'runtime',?,?)",
                (task, kind, payload)).unwrap();
        }
    }
    let mut plan = json!({"verification":[["cargo","test"]],
        "outcomes":[{"id":"prepare","statement":"Prepare"}, {"id":"publish","statement":"Publish","deferred":"After checks"}]});
    let undelivered = [json!({"id":"publish"})];
    assert_eq!(
        legacy_deferred_after_review(&db, "legacy", 1, &plan, &undelivered)
            .unwrap()
            .len(),
        1
    );
    assert!(
        legacy_deferred_after_review(&db, "new", 1, &plan, &undelivered)
            .unwrap()
            .is_empty()
    );
    plan["verification_requires_outcomes"] = json!(["prepare"]);
    assert!(
        legacy_deferred_after_review(&db, "legacy", 1, &plan, &undelivered)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn review_complexity_preserves_highest_plan_task() {
    assert_eq!(
        review_complexity(&json!([{"complexity":"low"},{"complexity":"high"}])),
        "high"
    );
    assert_eq!(
        review_complexity(&json!([{"complexity":"low"},{"complexity":"normal"}])),
        "normal"
    );
    assert_eq!(
        review_complexity(&json!([{"complexity":"low"},{}])),
        "normal"
    );
    assert_eq!(review_complexity(&json!([])), "normal");
}

#[test]
fn steerable_plan_retains_coordinator_execution_controls() {
    let stored = json!({
        "tasks": [],
        "verification": [],
        "execution_mode": "collaborative",
        "max_parallel_workers": 2,
        "runtime_fusion": false,
        "review_policy": {"intermediate": true}
    });
    let editable = steerable_plan(&stored).unwrap();
    assert_eq!(editable["execution_mode"], "collaborative");
    assert_eq!(editable["max_parallel_workers"], 2);
    assert_eq!(editable["runtime_fusion"], false);
    assert_eq!(editable["review_policy"]["intermediate"], true);
}
/// The ids of `plan`'s outcome entries that carry no statement and name no outcome
/// of the plan in force (`plan_outcome_statement_required`).
pub fn unknown_references(previous: Option<&Value>, plan: &Value) -> Vec<Value> {
    let before = previous.and_then(stored_outcomes).unwrap_or_default();
    plan["outcomes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|o| o.get("statement").is_none_or(Value::is_null))
        .filter(|o| !before.iter().any(|p| p["id"] == o["id"]))
        .map(|o| o["id"].clone())
        .collect()
}
/// Carry-over by reference: an outcome entry with its id and no statement keeps
/// that outcome of the plan in force, and the runtime fills the recorded statement,
/// so a replan never needs the model to retype it. An id-only entry that names no
/// outcome of the plan in force is refused (`plan_outcome_statement_required`). A
/// supplied statement is kept as written; [`require_kept_outcomes`] refuses one that
/// rewords a kept outcome.
pub fn carry_outcomes(previous: Option<&Value>, plan: &Value) -> CoreResult<Value> {
    if !plan["outcomes"].is_array() {
        return Ok(plan.clone());
    }
    if !unknown_references(previous, plan).is_empty() {
        return refuse("plan_outcome_statement_required");
    }
    let before = previous.and_then(stored_outcomes).unwrap_or_default();
    let mut filled = plan.clone();
    for o in filled["outcomes"].as_array_mut().into_iter().flatten() {
        let Some(fields) = o.as_object_mut() else {
            continue;
        };
        // `deferred_by` is the runtime's record, never the model's: it is derived here.
        fields.remove("deferred_by");
        let prior = before.iter().find(|p| p["id"] == fields["id"]);
        if fields.get("statement").is_none_or(Value::is_null) {
            if let Some(prior) = prior {
                fields.insert("statement".into(), prior["statement"].clone());
            }
        }
        if let Some(action) = prior.and_then(|outcome| outcome.get("ready_action")) {
            if fields
                .get("ready_action")
                .is_some_and(|present| present != action)
            {
                return refuse("outcome_ready_action_target_changed");
            }
            fields.insert("ready_action".into(), action.clone());
        }
        // An outcome the runtime kept stays marked while a plan still defers it.
        if fields.get("deferred").is_some_and(|d| !d.is_null())
            && prior.is_some_and(|p| p["deferred_by"] == RUNTIME_DEFERRED)
        {
            fields.insert("deferred_by".into(), json!(RUNTIME_DEFERRED));
        }
    }
    Ok(filled)
}
/// The `deferred_by` value of an outcome the runtime kept when a plan dropped it
/// ([`refused_outcomes_tx`]). Like every deferred outcome it is still owed: only a
/// final result reporting it done, or the owner's close as is, completes the task.
pub const RUNTIME_DEFERRED: &str = "runtime";
/// Identical `plan_outcome_dropped` refusals of one coordinator before the runtime
/// keeps the missing outcomes itself (see [`refused_outcomes_tx`]).
pub const OUTCOME_REFUSAL_LIMIT: usize = 3;
/// One plan refused because it dropped or reworded outcomes of the plan in force.
pub const OUTCOME_REFUSED: &str = "PLAN_OUTCOME_REFUSED";
const KEPT_REASON: &str = "Kept by the runtime: the replacement plan did not carry this outcome of the plan in force; a later plan delivers it.";
/// `plan` with every outcome of the plan in force it dropped or reworded restored
/// verbatim: a reworded entry gets the recorded statement back (its delivery is
/// kept), a dropped one is appended as deferred, so it stays owed.
pub fn keep_dropped(previous: &Value, plan: &Value) -> Value {
    let missing = dropped_outcomes(previous, plan);
    let mut kept = plan.clone();
    if !kept["outcomes"].is_array() {
        kept["outcomes"] = json!([]);
    }
    let list = kept["outcomes"].as_array_mut().unwrap();
    for m in missing {
        match list
            .iter_mut()
            .find(|o| o["id"] == m["id"] && o.is_object())
        {
            Some(o) => o["statement"] = m["statement"].clone(),
            None => {
                list.push(json!({"id":m["id"],"statement":m["statement"],"deferred":KEPT_REASON}))
            }
        }
    }
    kept
}
/// After a plan was refused with `plan_outcome_dropped` (in its own, rolled back
/// transaction): record the refusal and, once the same outcomes were refused
/// [`OUTCOME_REFUSAL_LIMIT`] times since the plan in force was accepted or the owner
/// last spoke, accept the plan with those outcomes kept by the runtime
/// ([`keep_dropped`]) and record `LOOP_BROKEN`, so a coordinator that cannot carry
/// them never spins. Nothing of the goal is dropped: a kept outcome stays owed.
/// Returns the acceptance, or None when only the refusal was recorded.
pub fn refused_outcomes_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    plan: &Value,
) -> CoreResult<Option<Value>> {
    let Some(previous) = outcome_retention_baseline(db, task, plan)? else {
        return Ok(None);
    };
    let plan = carried_plan(db, task, plan)?;
    let mut missing: Vec<String> = dropped_outcomes(&previous, &plan)
        .iter()
        .filter_map(|o| o["id"].as_str().map(str::to_owned))
        .collect();
    if missing.is_empty() {
        return Ok(None);
    }
    missing.sort();
    let window: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type IN
         ('PLAN_ACCEPTED','USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED','LOOP_BROKEN')",
        [task],
        |r| r.get(0),
    )?;
    let same: usize = db
        .prepare("SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? AND id>?")?
        .query_map((task, OUTCOME_REFUSED, window), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter_map(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|p| p["missing"] == json!(missing))
        .count();
    event_tx(
        db,
        task,
        OUTCOME_REFUSED,
        json!({"missing":missing,"count":same + 1}),
    )?;
    if same + 1 < OUTCOME_REFUSAL_LIMIT {
        return Ok(None);
    }
    let kept = keep_dropped(&previous, &plan);
    let relief_key = format!("outcomes-kept:{}", &crate::digest(key.as_bytes())[..32]);
    // A plan the relief still cannot accept (for another reason) keeps its refusal.
    // Its partial writes are undone, while the recorded refusal stays.
    db.execute_batch("SAVEPOINT outcome_relief")?;
    let accepted = match accept_routed_tx(db, task, actor, &relief_key, &kept, &json!([])) {
        Ok(v) => {
            db.execute_batch("RELEASE outcome_relief")?;
            v
        }
        Err(e) => {
            db.execute_batch("ROLLBACK TO outcome_relief; RELEASE outcome_relief")?;
            return match e {
                CoreError::Refused(_) => Ok(None),
                e => Err(e),
            };
        }
    };
    // Outcomes the plan left out entirely are marked as deferred by the runtime, apart
    // from those the coordinator deferred itself with a reason. Still owed.
    let appended: Vec<&String> = missing
        .iter()
        .filter(|id| {
            !plan["outcomes"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|o| o["id"] == id.as_str())
        })
        .collect();
    if !appended.is_empty() {
        if let Some(mut stored) = plan_in_force(db, task)? {
            for o in stored["outcomes"].as_array_mut().into_iter().flatten() {
                if appended.iter().any(|id| o["id"] == id.as_str()) {
                    o["deferred_by"] = json!(RUNTIME_DEFERRED);
                }
            }
            db.execute(
                "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
                (stored.to_string(), task),
            )?;
        }
    }
    event_tx(
        db,
        task,
        "LOOP_BROKEN",
        json!({
        "key":super::loop_guard::key("plan_outcome_refusal", "", &missing.join("|")),
        "kind":"plan_outcome_refusal","code":"plan_outcome_dropped","count":OUTCOME_REFUSAL_LIMIT,
        "action":"outcomes_kept","kept":missing}),
    )?;
    let mut reply = accepted;
    reply["outcomes_kept_by_runtime"] = json!(missing);
    Ok(Some(reply))
}
/// Recorded when the runtime appended required verification commands a plan left out.
pub const VERIFICATION_KEPT: &str = "PLAN_VERIFICATION_KEPT";
/// Why a verification command is owed by the next plan (`required_verification`).
pub const OWED_GOAL_NOT_MET: &str = "goal_not_met";
pub const OWED_FAILED_CHECK: &str = "failed_check";
pub const OWED_PEER_CHECK: &str = "peer_check";
/// The verification commands the next plan owes, each argv verbatim with the reason:
/// those of an approved stage that missed the goal before verification ran
/// (`goal_not_met`) and the unresolved failed checks (`failed_check`). They are
/// runtime-owned obligations: a coordinator cannot waive them by leaving them out.
pub fn required_verification(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<Vec<(Value, &'static str)>> {
    Ok(required_verification_split(db, task)?.0)
}
/// The owed commands, and the owed commands the owner retired by naming the path they
/// run together with a removal intent (`owner_retirement`). Peer checks are never retired.
pub(super) fn required_verification_split(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<(
    Vec<(Value, &'static str)>,
    Vec<super::owner_retirement::Retired>,
)> {
    let mut out: Vec<(Value, &'static str)> = Vec::new();
    let scope = super::scope_reduction::current(db, task)?;
    let sets = [
        (
            super::peer_verification::outstanding(db, task)?,
            OWED_PEER_CHECK,
        ),
        (
            super::review::owed_goal_commands(db, task)?,
            OWED_GOAL_NOT_MET,
        ),
        (
            super::automatic::owed_failed_checks(db, task)?,
            OWED_FAILED_CHECK,
        ),
        (
            super::completion::unaccepted_commands(db, task)?,
            OWED_FAILED_CHECK,
        ),
    ];
    for (commands, why) in sets {
        for argv in commands {
            if why != OWED_PEER_CHECK
                && scope
                    .as_ref()
                    .is_some_and(|scope| super::scope_reduction::retire_check(scope, &argv))
            {
                continue;
            }
            if !out.iter().any(|(a, _)| *a == argv) {
                out.push((argv, why));
            }
        }
    }
    let candidates: Vec<Value> = out
        .iter()
        .filter(|(_, why)| *why != OWED_PEER_CHECK)
        .map(|(argv, _)| argv.clone())
        .collect();
    let retired = super::owner_retirement::retired_among(db, task, &candidates)?;
    out.retain(|(argv, _)| !retired.iter().any(|r| r.argv == *argv));
    Ok((out, retired))
}
/// The owed commands the owner retired, as the coordinator reads them in
/// `plan_summary.verification_retired_by_owner`.
pub fn retired_verification_view(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<Value>> {
    Ok(required_verification_split(db, task)?
        .1
        .into_iter()
        .map(|r| json!({"argv":r.argv,"matched_token":r.token,"owner_event":r.owner_event}))
        .collect())
}
/// The required verification commands as the coordinator reads them in
/// `plan_summary.required_verification` (argv arrays and reasons).
pub fn required_verification_view(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<Value>> {
    Ok(required_verification(db, task)?
        .into_iter()
        .map(|(argv, why)| json!({"argv":argv,"reason":why}))
        .collect())
}
/// `plan` with every required verification command it leaves out appended itself
/// (never refused: the commands are runtime-owned). Returns the appended commands.
fn keep_required_verification(
    db: &Transaction<'_>,
    task: &str,
    plan: &mut Value,
) -> CoreResult<Vec<Value>> {
    let mut kept = Vec::new();
    let list = plan["verification"].as_array().cloned().unwrap_or_default();
    let mut list = list;
    let (owed, retired) = required_verification_split(db, task)?;
    // A command the owner retired is never appended (nor kept from the plan's own list
    // when it is one of those owed commands); the retirement is recorded.
    super::owner_retirement::record_tx(db, task, &retired, "not_appended")?;
    list.retain(|argv| !retired.iter().any(|r| r.argv == *argv));
    for (argv, why) in owed {
        if !list.contains(&argv) {
            list.push(argv.clone());
            kept.push(json!({"argv":argv,"reason":why}));
        }
    }
    if !kept.is_empty() {
        plan["verification"] = json!(list);
    }
    Ok(kept)
}
/// The plan in force of `task`, if any.
pub(crate) fn plan_in_force(db: &rusqlite::Connection, task: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(raw.and_then(|raw| serde_json::from_str::<Value>(&raw).ok()))
}

pub(crate) fn plan_competency_decisions(plan: &Value) -> Vec<Value> {
    plan["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| {
            let mut decision = competency_decision(node)?;
            decision["node"] = node["id"].clone();
            decision["role"] = node["role"].clone();
            if let Some(objective) = node["objective"].as_str() {
                decision["objective_excerpt"] =
                    json!(objective.chars().take(500).collect::<String>());
            }
            Some(decision)
        })
        .collect()
}
/// The plan the coordinator submitted with every id-only outcome reference of the
/// plan in force filled with its recorded statement.
pub fn carried_plan(db: &rusqlite::Connection, task: &str, plan: &Value) -> CoreResult<Value> {
    carry_outcomes(plan_in_force(db, task)?.as_ref(), plan)
}
pub fn validate(plan: &Value) -> CoreResult<Value> {
    validate_inner(plan, false, None, false)
}

/// Check the exact worker scopes the runtime will accept, including any
/// authenticated Finish handoff. Admission repeats the check in the writer.
pub fn validate_submission(db: &Connection, task: &str, plan: &Value) -> CoreResult<Value> {
    validate_observed_submission(db, task, plan, None)
}

pub fn validate_observed_submission(
    db: &Connection,
    task: &str,
    plan: &Value,
    manifest: Option<&ReopenedManifest>,
) -> CoreResult<Value> {
    let inputs = recovery_execution::compare(db, task, manifest)?;
    validate_compared_submission(db, task, plan, &inputs)
}

fn validate_compared_submission(
    db: &Connection,
    task: &str,
    plan: &Value,
    inputs: &recovery_execution::Comparison,
) -> CoreResult<Value> {
    let previous = plan_in_force(db, task)?;
    let mut carried = carry_outcomes(previous.as_ref(), plan)?;
    let finish = service_order::restore(db, task, &mut carried)?;
    if let Some(previous) = previous.as_ref() {
        recovery_execution::restore(db, task, previous, &mut carried, inputs)?;
    }
    let canonical = super::sprint_planning::validate_plan(db, task, &carried, |p| {
        validate_inner(p, false, None, finish)
    })?;
    if let Some(previous) = previous.as_ref().filter(|_| !inputs.unknown.is_empty()) {
        let (_, revision) = domain::task_tx(db, task)?;
        recovery_execution::require_comparable(db, task, revision, previous, &canonical, inputs)?;
    }
    Ok(canonical)
}

/// A tool requirement narrows who can do the work. It never grants access.
/// The service checks the names against the actual execution catalogue.
pub fn validate_worker_access(node: &Value, answer: bool) -> CoreResult<()> {
    let restricted = policy::plan_node_read_only(node);
    if restricted && node["read_only"] == false {
        return refuse("worker_requires_write_access");
    }
    let Some(tools) = node.get("required_tools") else {
        return Ok(());
    };
    let mut names = BTreeSet::new();
    for tool in tools
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 16)
        .ok_or(CoreError::Refused("invalid_required_tools"))?
    {
        let name = tool
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            })
            .ok_or(CoreError::Refused("invalid_required_tools"))?;
        if !names.insert(name) {
            return refuse("invalid_required_tools");
        }
        if (answer || restricted)
            && matches!(
                name,
                "project_write"
                    | "project_edit"
                    | "project_mkdir"
                    | "project_delete"
                    | "project_skill_link"
                    | "outside_write"
                    | "access_request"
            )
        {
            return refuse("worker_requires_write_access");
        }
    }
    Ok(())
}

// Recognize direct instructions to call coordinator-only sprint reads. A
// worker can still investigate or implement a feature that mentions the tool.
fn directs_worker_to_sprint_read(objective: &str) -> bool {
    let tokens: Vec<_> = objective
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|token| !token.is_empty() && !token.eq_ignore_ascii_case("the"))
        .collect();
    tokens.windows(2).enumerate().any(|(index, pair)| {
        let tool = pair[1].rsplit("__").next().unwrap_or(pair[1]);
        matches!(tool, "sprint_graph" | "sprint_task_result")
            && ["use", "call", "invoke", "using", "via", "through"]
                .iter()
                .any(|verb| pair[0].eq_ignore_ascii_case(verb))
            && !index.checked_sub(1).is_some_and(|before| {
                ["not", "never"]
                    .iter()
                    .any(|negation| tokens[before].eq_ignore_ascii_case(negation))
            })
    })
}

fn validate_inner(
    plan: &Value,
    allow_legacy_verification: bool,
    prior_plan: Option<&Value>,
    finish_handoff: bool,
) -> CoreResult<Value> {
    let obj = plan
        .as_object()
        .ok_or(CoreError::Refused("invalid_plan_fields"))?;
    let deliverable = deliverable_of(plan)?;
    let answer = deliverable == ANSWER;
    if answer {
        // An answer plan changes nothing, so the runtime has nothing to verify.
        if plan["verification"]
            .as_array()
            .is_some_and(|v| !v.is_empty())
            || plan
                .get("verification")
                .is_some_and(|v| !v.is_array() && !v.is_null())
        {
            return refuse("answer_plan_verification_unexpected");
        }
    }
    if let Some(piece) = obj.get("missing_piece") {
        if !answer {
            return refuse("plan_missing_piece_unexpected");
        }
        if blank(piece) {
            return refuse("invalid_plan_missing_piece");
        }
    }
    if obj
        .get("runtime_fusion")
        .is_some_and(|value| !value.is_boolean())
    {
        return refuse("invalid_plan_fields");
    }
    if obj.get("execution_mode").is_some_and(|value| {
        value
            .as_str()
            .is_none_or(|mode| !matches!(mode, "fast" | "collaborative" | "deep"))
    }) {
        return refuse("invalid_plan_fields");
    }
    if obj.get("max_parallel_workers").is_some_and(|value| {
        value
            .as_u64()
            .is_none_or(|limit| !(1..=MAX_NODES as u64).contains(&limit))
    }) {
        return refuse("invalid_plan_fields");
    }
    if !obj.contains_key("tasks")
        || (!obj.contains_key("verification") && !answer)
        || obj.keys().any(|k| {
            ![
                "tasks",
                "verification",
                "deliverable",
                "missing_piece",
                "outcomes",
                "verification_requires_outcomes",
                "review_policy",
                super::scope_reduction::CHECK_BINDINGS,
                "private_handoff_review",
                CARRIED,
                // Explicit coordinator opt-in for the legacy runtime node
                // fusion optimisation.  The runtime must preserve the graph
                // submitted by the coordinator by default.
                "runtime_fusion",
                "execution_mode",
                "max_parallel_workers",
            ]
            .contains(&k.as_str())
        })
    {
        return refuse("invalid_plan_fields");
    }
    if let Some(policy) = obj.get("review_policy") {
        let Some(policy) = policy.as_object() else {
            return refuse("invalid_review_policy");
        };
        if policy
            .keys()
            .any(|key| !matches!(key.as_str(), "intermediate" | "nodes"))
            || policy
                .get("intermediate")
                .is_some_and(|value| !value.is_boolean())
        {
            return refuse("invalid_review_policy");
        }
    }
    super::review::private_handoff::validate_plan(plan)?;
    // Preserve the existing refusal precedence (syntax, compound, trivial), while
    // reporting independent failures without exposing any command arguments.
    let no_commands = json!([]);
    let verification_value = if answer {
        &no_commands
    } else {
        &plan["verification"]
    };
    let parsed = if answer {
        Ok(Vec::new())
    } else {
        verification(verification_value)
    };
    let parse_code = parsed.as_ref().err().map(CoreError::code);
    if parse_code == Some("verification_required") {
        return Err(parsed.unwrap_err());
    }
    let commands = verification_value.as_array().expect("validated array");
    let mut entries = Vec::new();
    for (index, command) in commands.iter().enumerate() {
        let single = verification(&json!([command]));
        let reason = match single {
            Err(error) => Some(error.code()),
            Ok(argv) if super::completion::compound_checks(&argv[0]).is_some() => {
                Some("verification_compound_command")
            }
            Ok(argv) if super::completion::trivial_command(&argv[0]) => {
                Some("verification_trivial_command")
            }
            Ok(_) => None,
        };
        if let Some(reason) = reason {
            entries.push((index, reason));
        }
    }
    if !entries.is_empty() {
        let code = parse_code.unwrap_or_else(|| {
            if entries
                .iter()
                .any(|(_, reason)| *reason == "verification_compound_command")
            {
                "verification_compound_command"
            } else {
                "verification_trivial_command"
            }
        });
        return Err(CoreError::VerificationEntries { code, entries });
    }
    let tasks = plan["tasks"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= MAX_NODES)
        .ok_or(CoreError::Refused("invalid_plan_size"))?;
    let mut normalized = plan.clone();
    if answer {
        normalized["verification"] = json!([]);
    }
    let mut graph = Vec::new();
    for (index, n) in tasks.iter().enumerate() {
        let fields = n
            .as_object()
            .ok_or(CoreError::Refused("invalid_plan_node"))?;
        if fields.keys().any(|k| {
            ![
                "id",
                "role",
                "objective",
                "dependencies",
                "scope",
                "complexity",
                "provider",
                "model",
                "model_reason",
                "work_kind",
                "read_only",
                "delivers",
                "typed_outputs",
                "competencies",
                "base_sufficiency_reason",
                "required_reports",
                "required_tools",
                "visual_evidence",
                "test_first_baseline",
                "isolate",
                "context",
                // Optional coordinator ordering hint. Lower values run first.
                "priority",
            ]
            .contains(&k.as_str())
        }) {
            return refuse("invalid_plan_node");
        }
        if n.get("read_only").is_some_and(|v| !v.is_boolean()) {
            return refuse("invalid_plan_node");
        }
        if n.get("priority").is_some_and(|v| {
            v.as_i64()
                .is_none_or(|priority| !(0..=1_000_000).contains(&priority))
        }) {
            return refuse("invalid_plan_node");
        }
        // Additive coordinator marker that keeps this node out of runtime node fusion.
        if n.get("isolate")
            .is_some_and(|v| !v.is_boolean() && !v.is_null())
        {
            return refuse("invalid_plan_node");
        }
        // Additive marker of a test-first baseline node (null is treated as omitted).
        if n.get("test_first_baseline")
            .is_some_and(|v| !v.is_boolean() && !v.is_null())
        {
            return refuse("invalid_plan_node");
        }
        if let Some(outputs) = n.get("typed_outputs") {
            let values: Vec<crate::deliverables::Output> = serde_json::from_value(outputs.clone())
                .map_err(|_| CoreError::Refused("invalid_typed_outputs"))?;
            if values.len() > crate::deliverables::MAX_ITEMS {
                return refuse("invalid_typed_outputs");
            }
        }
        if let Some(model) = n.get("model") {
            let model = model
                .as_str()
                .ok_or(CoreError::Refused("invalid_plan_node"))?;
            if model != "auto" && blank(&n["model_reason"]) {
                return refuse("model_reason_required");
            }
        } else if n.get("model_reason").is_some() {
            return refuse("invalid_plan_node");
        }
        let id = n["id"]
            .as_str()
            .ok_or(CoreError::Refused("duplicate_or_invalid_node"))?;
        if id.len() > 64
            || !id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        {
            return refuse("duplicate_or_invalid_node");
        }
        let role = role(
            n["role"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_plan_node"))?,
        )?;
        let objective = n["objective"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(CoreError::Refused("invalid_node_objective"))?;
        if directs_worker_to_sprint_read(objective)
            && !prior_plan.is_some_and(|prior| {
                prior["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|node| node["id"] == id && node["objective"] == objective)
            })
        {
            return refuse("worker_requires_coordinator_sprint_read");
        }
        let scopes = n["scope"]
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 64)
            .ok_or(CoreError::Refused("invalid_assignment_scope"))?;
        let mut canonical = Vec::new();
        for s in scopes {
            let s = s
                .as_str()
                .filter(|s| !s.is_empty() && s.chars().count() <= 512)
                .ok_or(CoreError::Refused("invalid_assignment_scope"))?;
            // Cortex private state and Git control paths may be named: a scope grants no
            // write there, each write is decided by the runtime (owner decision 2026-11-25).
            if s.starts_with('/') || s.contains(['\\', '\0']) || s.split('/').any(|p| p == "..") {
                return refuse("forbidden_assignment_scope");
            }
            let p = policy::canonical(s);
            if !canonical.contains(&p) {
                canonical.push(p);
            }
        }
        let deps = n["dependencies"]
            .as_array()
            .ok_or(CoreError::Refused("invalid_dependencies"))?
            .iter()
            .map(|d| {
                d.as_str()
                    .map(str::to_owned)
                    .ok_or(CoreError::Refused("invalid_dependencies"))
            })
            .collect::<CoreResult<Vec<_>>>()?;
        if deps.iter().collect::<BTreeSet<_>>().len() != deps.len() {
            return refuse("invalid_dependencies");
        }
        crate::required_reports::validate(n, index)?;
        crate::plan_context::validate(n, index)?;
        crate::visual_evidence::validate(n)?;
        normalized["tasks"][index]["scope"] = json!(canonical);
        normalized["tasks"][index]["role"] = json!(role);
        let current = &normalized["tasks"][index];
        if !prior_plan.is_some_and(|prior| {
            prior["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|old| old == current)
        }) {
            validate_worker_access(current, answer)?;
        }
        if let Some(items) = n.get("competencies") {
            let ids = validated_competencies(items)?;
            normalized["tasks"][index]["competencies"] = json!(ids);
        }
        if let Some(reason) = n.get("base_sufficiency_reason") {
            if n.get("competencies").is_none() || blank(reason) {
                return refuse("invalid_plan_base_sufficiency_reason");
            }
        }
        graph.push(scheduler::Node {
            id: id.into(),
            stage: "execution".into(),
            status: "pending".into(),
            dependencies: deps,
        });
    }
    scheduler::dependency_ready(&graph, "execution")?;
    if let Some(selected) = plan["review_policy"].get("nodes") {
        let nodes = selected
            .as_array()
            .ok_or(CoreError::Refused("invalid_review_policy"))?;
        let mut unique = BTreeSet::new();
        if !intermediate_reviews_enabled(plan)
            || nodes.len() > MAX_NODES
            || nodes.iter().any(|node| {
                node.as_str()
                    .is_none_or(|id| !unique.insert(id) || !graph.iter().any(|n| n.id == id))
            })
        {
            return refuse("invalid_review_policy");
        }
    }
    let ids = validate_outcomes(plan, allow_legacy_verification, finish_handoff)?;
    super::scope_reduction::validate_bindings(plan, &ids)?;
    super::outcome_readiness::validate_plan(plan)?;
    if !intermediate_reviews_enabled(plan)
        && plan["outcomes"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|o| o.get("ready_action").is_some())
    {
        return refuse("invalid_review_policy");
    }
    // Prerequisites form a set. Reordering their IDs preserves the plan digest
    // and the locked verification contract during a later amendment.
    if let Some(inputs) = normalized
        .get_mut("verification_requires_outcomes")
        .and_then(Value::as_array_mut)
    {
        inputs.sort_unstable_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    Ok(normalized)
}
pub fn accept_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    plan: &Value,
) -> CoreResult<Value> {
    accept_routed_tx(db, task, actor, key, plan, &json!([]))
}
fn plan_nodes(plan: &Value) -> CoreResult<&[Value]> {
    plan["tasks"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or(CoreError::Refused("invalid_plan_fields"))
}

fn runtime_node_ids(nodes: &[Value]) -> BTreeSet<&str> {
    nodes
        .iter()
        .filter_map(|node| {
            let id = node["id"].as_str()?;
            let role = node["role"].as_str().map(unprefixed_role);
            (id.starts_with('_') || role.is_some_and(|r| RESERVED_ROLES.contains(&r))).then_some(id)
        })
        .collect()
}

/// The editable view of the active plan. The digest still covers the complete stored plan.
pub fn steerable_plan(stored: &Value) -> CoreResult<Value> {
    let prior = plan_nodes(stored)?;
    let runtime_ids = runtime_node_ids(prior);
    let mut tasks = Vec::new();
    for node in prior {
        if node["id"]
            .as_str()
            .is_some_and(|id| runtime_ids.contains(id))
        {
            continue;
        }
        let mut node = node.clone();
        if let Some(role) = node["role"].as_str().map(unprefixed_role) {
            node["role"] = json!(role);
        }
        node["dependencies"]
            .as_array_mut()
            .ok_or(CoreError::Refused("invalid_dependencies"))?
            .retain(|dep| !dep.as_str().is_some_and(|id| runtime_ids.contains(id)));
        tasks.push(node);
    }
    let mut editable = json!({"tasks":tasks,"verification":stored["verification"]});
    for key in [
        "deliverable",
        "missing_piece",
        "runtime_fusion",
        "execution_mode",
        "max_parallel_workers",
        "review_policy",
    ] {
        if let Some(value) = stored.get(key) {
            editable[key] = value.clone();
        }
    }
    if let Some(required) = stored.get("verification_requires_outcomes") {
        editable["verification_requires_outcomes"] = required.clone();
    }
    if let Some(bindings) = stored.get(super::scope_reduction::CHECK_BINDINGS) {
        editable[super::scope_reduction::CHECK_BINDINGS] = bindings.clone();
    }
    if let Some(check) = stored.get("private_handoff_review") {
        editable["private_handoff_review"] = check.clone();
    }
    if let Some(carried) = stored.get(CARRIED) {
        editable[CARRIED] = carried.clone();
    }
    if let Some(outcomes) = stored_outcomes(stored) {
        editable["outcomes"] = json!(outcomes);
    }
    Ok(editable)
}

/// Overlay runtime-owned nodes and edges from the digest-bound plan, never from
/// the proposal. Newly added work must wait for the same consultation and
/// diagnosis as the original work. Compare and persist the restored graph.
fn restore_runtime_nodes(prior: &[Value], supplied: &mut Vec<Value>) -> CoreResult<()> {
    let runtime_ids = runtime_node_ids(prior);
    if runtime_ids.is_empty() {
        return Ok(());
    }
    for node in supplied.iter_mut() {
        let previous = prior.iter().find(|p| p["id"] == node["id"]);
        let deps = node["dependencies"].as_array_mut().unwrap(); // Validated proposal.
        if let Some(previous) = previous {
            let old_deps = previous["dependencies"]
                .as_array()
                .ok_or(CoreError::Refused("invalid_dependencies"))?;
            for (i, dep) in old_deps.iter().enumerate() {
                if dep.as_str().is_some_and(|id| runtime_ids.contains(id)) {
                    deps.insert(i.min(deps.len()), dep.clone());
                }
            }
        } else {
            for gate in [super::diagnosis::NODE, CONSULTATION] {
                if runtime_ids.contains(gate) {
                    deps.insert(0, json!(gate));
                }
            }
        }
    }
    for (i, node) in prior.iter().enumerate() {
        if node["id"]
            .as_str()
            .is_some_and(|id| runtime_ids.contains(id))
        {
            supplied.insert(i.min(supplied.len()), node.clone());
        }
    }
    Ok(())
}

/// Nodes that cannot be amended even if their current status has returned to
/// pending. Retry history and the original claim both belong to that node id.
pub fn locked_execution_nodes(
    db: &rusqlite::Connection,
    task: &str,
    revision: i64,
) -> CoreResult<BTreeSet<String>> {
    let mut statement = db.prepare(
        "SELECT n.node_id FROM runtime_nodes n WHERE n.task_id=? AND n.revision=? AND (
            n.stage!='execution' OR n.status!='pending' OR n.assignment_ref IS NOT NULL
            OR n.result_json IS NOT NULL OR EXISTS(
                SELECT 1 FROM runtime_events e WHERE e.task_id=n.task_id AND e.type='ASSIGNMENT_CREATED'
                AND json_extract(e.payload_json,'$.node')=n.node_id
                AND json_extract(e.payload_json,'$.revision')=n.revision))",
    )?;
    let rows = statement.query_map((task, revision), |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Validate the actual scheduler graph, including runtime-created fixes and
/// review nodes absent from the editable plan. Overlay proposed edits before
/// writing them, or read the transaction's current rows after a runtime amendment.
pub(super) fn validate_amended_graph(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    proposal: Option<(&[Value], &[Value])>,
) -> CoreResult<()> {
    let (prior, supplied) = proposal.unwrap_or((&[], &[]));
    let mut graph: Vec<_> = scheduler::revision_nodes(db, task, revision)?
        .into_iter()
        .map(|(node, _)| node)
        .collect();
    if prior.iter().any(|p| !graph.iter().any(|n| p["id"] == n.id)) {
        return refuse("active_plan_graph_mismatch");
    }
    graph.retain(|n| {
        !prior
            .iter()
            .any(|p| p["id"] == n.id && !supplied.contains(p))
    });
    for n in supplied.iter().filter(|n| !prior.contains(n)) {
        graph.push(scheduler::Node {
            id: n["id"].as_str().unwrap().into(),
            stage: "execution".into(),
            status: "pending".into(),
            dependencies: serde_json::from_value(n["dependencies"].clone())?,
        });
    }
    super::waits::dependency::apply_edges(db, task, revision, &mut graph)?;
    scheduler::dependency_ready(&graph, "execution")?;
    Ok(())
}

/// Build a proposal from the digest-bound plan. Omission means no change; only
/// an explicit cancellation can remove an editable node. Ordinary plan validation
/// below still checks outcome coverage, dependencies and all locked work.
fn overlay_active_changes(stored: &Value, changes: &Value) -> CoreResult<Value> {
    let mut plan = steerable_plan(stored)?;
    if let Some(policy) = changes.get("review_policy") {
        plan["review_policy"] = policy.clone();
    }
    if let Some(limit) = changes.get("max_parallel_workers") {
        plan["max_parallel_workers"] = limit.clone();
    }
    let runtime_ids = runtime_node_ids(plan_nodes(stored)?);
    let tasks = plan["tasks"].as_array_mut().unwrap();
    let mut touched = BTreeSet::new();
    for id in changes["cancel_tasks"].as_array().into_iter().flatten() {
        let id = id.as_str().ok_or(CoreError::Refused("invalid_arguments"))?;
        if !touched.insert(id) {
            return refuse("active_plan_duplicate_change");
        }
        let index = tasks
            .iter()
            .position(|n| n["id"] == id)
            .ok_or(CoreError::Refused("active_plan_unknown_task"))?;
        tasks.remove(index);
    }
    for node in changes["upsert_tasks"].as_array().into_iter().flatten() {
        let id = node["id"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_arguments"))?;
        if !touched.insert(id) {
            return refuse("active_plan_duplicate_change");
        }
        if runtime_ids.contains(id) {
            return refuse("active_plan_node_already_claimed");
        }
        let mut next = node.clone();
        if let Some(previous) = tasks.iter_mut().find(|n| n["id"] == id) {
            // Omitted routing is retained; explicit routing changes are refused below.
            for field in ROUTING_FIELDS {
                if next.get(field).is_none() {
                    if let Some(value) = previous.get(field) {
                        next[field] = value.clone();
                    }
                }
            }
            *previous = next;
        } else {
            if next.get("model").is_none() {
                next["model"] = json!("auto");
            }
            tasks.push(next);
        }
    }
    let deliveries: BTreeSet<String> = tasks
        .iter()
        .flat_map(|node| node["delivers"].as_array().into_iter().flatten())
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect();
    // A task that now delivers a carried outcome takes it back from the carry-forward.
    if let Some(carried) = plan.get_mut(CARRIED).and_then(Value::as_array_mut) {
        carried.retain(|e| !e["id"].as_str().is_some_and(|id| deliveries.contains(id)));
    }
    if let Some(outcomes) = plan.get_mut("outcomes").and_then(Value::as_array_mut) {
        // A previously deferred outcome is still owed. A new delivery lets the
        // amendment schedule it without rewriting its statement.
        for outcome in outcomes {
            if outcome["id"]
                .as_str()
                .is_some_and(|id| deliveries.contains(id))
            {
                if let Some(fields) = outcome.as_object_mut() {
                    fields.remove("deferred");
                    fields.remove("after_verification");
                }
            }
        }
    }
    if let Some(added) = changes["add_outcomes"].as_array() {
        let outcomes = plan
            .as_object_mut()
            .unwrap()
            .entry("outcomes")
            .or_insert_with(|| json!([]));
        let outcomes = outcomes.as_array_mut().unwrap();
        for outcome in added {
            if outcomes.iter().any(|o| o["id"] == outcome["id"]) {
                return refuse("active_plan_outcome_already_exists");
            }
            outcomes.push(outcome.clone());
        }
    }
    Ok(plan)
}

/// Replace only work that has never been claimed, on the same execution revision.
/// Keeping both the node rows and active custody unchanged preserves channel and
/// result authority. The current digest and claim status are checked in the writer transaction.
pub fn amend_active_tx(db: &Transaction<'_>, task: &str, args: &Value) -> CoreResult<Value> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing || super::automatic::held(db, task)? {
        return refuse("active_plan_not_expected");
    }
    let raw: String = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if args["expected_plan"] != crate::digest(raw.as_bytes()) {
        return refuse("active_plan_changed");
    }
    let mut old: Value = serde_json::from_str(&raw)?;
    let scope = if args["plan"].is_object() {
        super::scope_reduction::current(db, task)?.filter(|scope| {
            scope["confirmation"] == "direct_owner_message"
                && scope["source_request"] == args["source_request"]
        })
    } else {
        None
    };
    let original_plan = old.clone();
    let mut proposal = if let Some(changes) = args.get("changes") {
        overlay_active_changes(&old, changes)?
    } else {
        args["plan"].clone()
    };
    if !proposal.is_object() {
        return refuse("invalid_plan_fields");
    }
    // Amendments keep the coordinator's declared execution boundary unless the
    // coordinator explicitly changes it. Runtime inference must not silently
    // change depth or re-enable node fusion during a partial edit.
    for key in [
        "execution_mode",
        "max_parallel_workers",
        "runtime_fusion",
        "review_policy",
    ] {
        if proposal.get(key).is_none() {
            if let Some(value) = old.get(key) {
                proposal[key] = value.clone();
            }
        }
    }
    // A full replacement that says nothing about carried outcomes keeps those of the
    // plan in force; an explicit empty list (or a task now delivering one) releases them.
    if proposal.is_object() && proposal.get(CARRIED).is_none() {
        if let Some(kept) = old.get(CARRIED) {
            let entries = kept
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| {
                    scope
                        .as_ref()
                        .is_none_or(|scope| !super::scope_reduction::excludes(scope, &entry["id"]))
                })
                .cloned()
                .collect::<Vec<_>>();
            proposal[CARRIED] = json!(entries);
        }
    }
    // The deliverable belongs to the accepted plan; an amendment never changes it.
    if proposal.is_object() {
        match old.get("deliverable") {
            Some(kind) => proposal["deliverable"] = kind.clone(),
            None => {
                proposal.as_object_mut().unwrap().remove("deliverable");
            }
        }
    }
    check_outcome_limit(
        old["outcomes"].as_array().map_or(0, Vec::len),
        proposal["outcomes"].as_array().map_or(0, Vec::len),
    )?;
    super::scope_reduction::keep_exclusions(db, task, &old, &proposal)?;
    let mut carried = carry_outcomes(Some(&old), &proposal)?;
    let finish = service_order::restore(db, task, &mut carried)?;
    // Only a targeted amendment of an existing legacy plan may retain an
    // undeclared relationship, and only while outcomes and checks are identical.
    // Never invent an empty declaration for that unknown relationship.
    let legacy_unchanged = args.get("changes").is_some()
        && old.get("verification_requires_outcomes").is_none()
        && carried.get("verification_requires_outcomes").is_none()
        && old["outcomes"] == carried["outcomes"]
        && old["verification"] == carried["verification"];
    let mut next = super::sprint_planning::validate_plan(db, task, &carried, |plan| {
        validate_inner(plan, legacy_unchanged, Some(&old), finish)
    })?;
    if next["deliverable"] == ANSWER {
        for node in next["tasks"].as_array_mut().into_iter().flatten() {
            node["read_only"] = json!(true);
        }
    }
    if next.get("typed_output_bindings").is_none() {
        if let Some(previous) = old.get("typed_output_bindings") {
            next["typed_output_bindings"] = previous.clone();
        }
    }
    crate::deliverables::bind_plan_outputs(db, task, &mut next)?;
    crate::required_reports::validate_existing(db, task, &next)?;
    let reduced;
    let baseline = if let Some(scope) = &scope {
        super::scope_reduction::apply_replacement(&old, scope, &mut next)?;
        reduced = super::scope_reduction::active_baseline(&old, scope);
        // Bindings that remain are runtime-owned. A full amendment can omit
        // the redundant field but must preserve it when supplying it.
        if next.get(super::scope_reduction::CHECK_BINDINGS).is_none() {
            if let Some(bindings) = reduced.get(super::scope_reduction::CHECK_BINDINGS) {
                next[super::scope_reduction::CHECK_BINDINGS] = bindings.clone();
            }
        }
        &reduced
    } else {
        &old
    };
    if baseline["verification"] != next["verification"]
        || baseline[super::scope_reduction::CHECK_BINDINGS]
            != next[super::scope_reduction::CHECK_BINDINGS]
    {
        return refuse("active_plan_verification_locked");
    }
    // Existing declarations remain bound to the checks in scope. A legacy plan
    // may add its first declaration, but an amendment cannot erase it.
    if let Some(previous) = baseline.get("verification_requires_outcomes") {
        if next.get("verification_requires_outcomes") != Some(previous) {
            return refuse("active_plan_verification_outcomes_locked");
        }
    }
    require_kept_outcomes(baseline, &next)?;
    require_verification_order(db, task, baseline, &next)?;
    super::sprint_planning::require_read_only_plan(db, task, &next)?;
    // An amendment may keep or release a carried outcome, never add one: the binding to
    // the approving review is made only at acceptance of a plan. The stored entries stay
    // the runtime's own records, whatever the proposal wrote.
    let old_carried = old[CARRIED].as_array().cloned().unwrap_or_default();
    let next_carried = next[CARRIED].as_array().cloned().unwrap_or_default();
    if next_carried.iter().any(|e| {
        !old_carried
            .iter()
            .any(|o| o["id"] == e["id"] && o["report_ref"] == e["report_ref"])
    }) {
        return refuse("plan_carry_forward_not_amendable");
    }
    let kept_carried: Vec<Value> = old_carried
        .into_iter()
        .filter(|o| next_carried.iter().any(|e| e["id"] == o["id"]))
        .collect();
    let prior = plan_nodes(&old)?;
    let locked = locked_execution_nodes(db, task, revision)?;
    // A claimed producer owns its output for the whole revision.  An amendment
    // cannot move that output to another node, even when the new plan supplies
    // an otherwise valid explicit binding.
    if let (Some(previous), Some(current)) = (
        old.get("typed_output_bindings").and_then(Value::as_array),
        next.get("typed_output_bindings").and_then(Value::as_array),
    ) {
        for binding in previous {
            let Some(node) = binding["node"].as_str() else {
                continue;
            };
            if !locked.contains(node) {
                continue;
            }
            let same = current.iter().any(|candidate| {
                candidate["name"] == binding["name"]
                    && candidate["version"] == binding["version"]
                    && candidate["kind"] == binding["kind"]
                    && candidate["node"] == node
            });
            if !same {
                return refuse("active_plan_node_already_claimed");
            }
        }
    }
    let supplied = next["tasks"].as_array_mut().unwrap();
    restore_runtime_nodes(prior, supplied)?;
    let cancelled: Vec<_> = prior
        .iter()
        .filter(|n| !supplied.iter().any(|s| s["id"] == n["id"]))
        .filter_map(|n| n["id"].as_str())
        .collect();
    let added: Vec<_> = supplied
        .iter()
        .filter(|n| !prior.iter().any(|p| p["id"] == n["id"]))
        .filter_map(|n| n["id"].as_str())
        .collect();
    let changed: Vec<_> = prior
        .iter()
        .filter(|n| supplied.iter().any(|s| s["id"] == n["id"] && s != *n))
        .filter_map(|n| n["id"].as_str())
        .collect();
    for id in cancelled.iter().chain(&changed) {
        if locked.contains(*id) {
            return refuse("active_plan_node_already_claimed");
        }
    }
    validate_amended_graph(db, task, revision, Some((prior, supplied)))?;
    super::worker_retry::require_changed_route(
        db,
        task,
        supplied.iter().filter(|node| !prior.contains(node)),
    )?;
    let mut changes = json!({"added":added,"changed":changed,"cancelled":cancelled});
    for id in cancelled {
        db.execute(
            "DELETE FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, id),
        )?;
    }
    let denials = super::steering::denials(db, task)?;
    for node in supplied.iter() {
        if prior.contains(node) {
            continue;
        }
        let id = node["id"].as_str().unwrap();
        let role = node["role"].as_str().unwrap();
        // An amendment cannot select or change a provider/model outside ordinary
        // plan intake. Unchanged route choices on an edited pending node are retained.
        let previous = prior.iter().find(|p| p["id"] == id);
        if !PLANNABLE_ROLES.contains(&unprefixed_role(role))
            && previous.is_none_or(|p| p["role"] != node["role"])
        {
            return refuse("plan_requires_base_role");
        }
        validate_competency_decision(node)?;
        let allowed_routing = previous
            .map(routing_fields)
            .unwrap_or_else(|| json!({"model":"auto"}));
        if routing_fields(node) != allowed_routing {
            return refuse("active_plan_routing_locked");
        }
        if !policy::plan_node_read_only(node)
            && node["scope"].as_array().unwrap().iter().any(|s| {
                denials
                    .iter()
                    .any(|p| policy::overlaps(s.as_str().unwrap(), p))
            })
        {
            return refuse("write_denied");
        }
        if previous.is_some() {
            db.execute(
                "UPDATE runtime_nodes SET role=?,objective=?,dependencies_json=?,scope_json=?
                 WHERE task_id=? AND revision=? AND node_id=?",
                (
                    role,
                    node["objective"].as_str(),
                    node["dependencies"].to_string(),
                    node["scope"].to_string(),
                    task,
                    revision,
                    id,
                ),
            )?;
        } else {
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','pending',NULL,NULL)",
                (
                    task,
                    revision,
                    id,
                    role,
                    node["objective"].as_str(),
                    node["dependencies"].to_string(),
                    node["scope"].to_string(),
                ),
            )?;
        }
    }
    if scope.is_some() {
        old["verification"] = next["verification"].take();
        if let Some(bindings) = next.get(super::scope_reduction::CHECK_BINDINGS) {
            old[super::scope_reduction::CHECK_BINDINGS] = bindings.clone();
        }
    }
    for key in [
        "execution_mode",
        "max_parallel_workers",
        "runtime_fusion",
        "review_policy",
    ] {
        if let Some(value) = next.get(key) {
            old[key] = value.clone();
        }
    }
    old["tasks"] = next["tasks"].take();
    old["outcomes"] = next["outcomes"].take();
    if kept_carried.is_empty() {
        if let Some(fields) = old.as_object_mut() {
            fields.remove(CARRIED);
        }
    } else {
        old[CARRIED] = json!(kept_carried);
    }
    if let Some(required) = next.get("verification_requires_outcomes") {
        old["verification_requires_outcomes"] = required.clone();
    }
    if let Some(bindings) = next.get("typed_output_bindings") {
        old["typed_output_bindings"] = bindings.clone();
    }
    super::outcome_readiness::invalidate_tx(
        db,
        task,
        &original_plan,
        args["source_request"].as_str().unwrap_or_default(),
        &args["invalidate_outcomes"],
        &mut old,
        &mut changes,
    )?;
    let updated = old.to_string();
    let digest = crate::digest(updated.as_bytes());
    if updated != raw {
        db.execute(
            "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
            (&updated, task),
        )?;
        if old["review_policy"] != original_plan["review_policy"] {
            super::node_review::apply_policy_tx(db, task, revision, &old)?;
        }
        let strategy = crate::strategy::select_plan(db, task, &old)?;
        let mut amendment = json!({"revision":revision,"plan":old,
            "source_request":args["source_request"],"plan_digest":digest,"nodes":changes,"strategy":strategy});
        if !legacy_unchanged || outcome_order_contract(db, task, revision)? != Some(false) {
            amendment["outcome_order_contract"] = json!(1);
        }
        event_tx(db, task, "PLAN_AMENDED", amendment)?;
        if let Some(mut scope) = scope {
            scope["applied_revision"] = json!(revision);
            event_tx(db, task, super::scope_reduction::APPLIED, scope)?;
        }
    }
    let warnings = policy::plan_scope_warnings(db, task, &old)?;
    Ok(
        json!({"accepted":true,"revision":revision,"plan_digest":digest,"changed":updated!=raw,"nodes":changes,"scope_warnings":warnings}),
    )
}

fn normalized_consultation_text(value: &Value) -> String {
    value
        .as_str()
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn consultation_subject(db: &Connection, task: &str, proposal: &Value) -> CoreResult<Value> {
    let mut reports = std::collections::BTreeMap::new();
    for id in proposal["report_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let digest = db
            .query_row(
                "SELECT e.digest FROM reports r JOIN editions e ON e.report_id=r.id
             WHERE r.task_id=? AND r.id=? AND r.kind='report' ORDER BY e.sequence DESC LIMIT 1",
                (task, id),
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(digest) = digest {
            reports.insert(id, digest);
        }
    }
    Ok(
        json!({"question":normalized_consultation_text(&proposal["question"]),
        "reason":normalized_consultation_text(&proposal["reason"]),"reports":reports}),
    )
}

/// A replay of the original request key is answered before this validation.
/// A new key needs a changed question, basis, retained report, or owner input.
pub(super) fn validate_consultation_request(
    db: &Connection,
    task: &str,
    revision: i64,
    proposal: &Value,
) -> CoreResult<Value> {
    let subject = consultation_subject(db, task, proposal)?;
    if subject["question"] == "" || subject["reason"] == "" {
        return refuse("consultation_question_and_reason_required");
    }
    let input: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type IN
          ('USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','TASK_REOPENED')",
        [task],
        |row| row.get(0),
    )?;
    let source: i64 = db.query_row(
        "SELECT coalesce(max(revision),0) FROM source_revisions WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    let identity = json!({"subject":subject,"owner_input":input,"source_revision":source});
    let mut stmt = db.prepare(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REPLAN_REQUEST_ACCEPTED'
         AND id>? AND json_extract(payload_json,'$.operation')='escalation_request'
         AND json_extract(payload_json,'$.requested_operation') IS NULL ORDER BY id DESC",
    )?;
    let rows = stmt.query_map((task, input), |row| row.get::<_, String>(0))?;
    for raw in rows {
        let previous: Value = serde_json::from_str(&raw?)?;
        let old = &previous["consultation_identity"];
        if old == &identity
            || (old.is_null() && consultation_subject(db, task, &previous["proposal"])? == subject)
        {
            return refuse("consultation_request_already_recorded");
        }
    }
    if explicit_consultation(db, task, revision)?.is_some() {
        return refuse("consultation_request_pending");
    }
    Ok(identity)
}

pub(super) fn consultation_consumed(
    db: &Connection,
    task: &str,
    id: i64,
    revision: i64,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='CONSULTATION_REQUIRED'
         AND id>? AND (? IN (json_extract(payload_json,'$.request_event'),
                             json_extract(payload_json,'$.recovery_request_event')) OR
           (json_extract(payload_json,'$.request_event') IS NULL
            AND json_extract(payload_json,'$.source_revision')=?)))",
        (task, id, id, revision), |row| row.get(0),
    )?)
}

fn explicit_consultation(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<(i64, Value)>> {
    let request = db.query_row(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='REPLAN_REQUEST_ACCEPTED'
         AND json_extract(payload_json,'$.revision')=?
         AND json_extract(payload_json,'$.operation')='escalation_request'
         AND json_extract(payload_json,'$.requested_operation') IS NULL
         ORDER BY id DESC LIMIT 1",
        (task, revision), |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    let Some((id, raw)) = request else {
        return Ok(None);
    };
    let event: Value = serde_json::from_str(&raw)?;
    if consultation_consumed(db, task, id, revision)? {
        return Ok(None);
    }
    Ok(Some((id, event)))
}

/// A previous completed consultation with an exact, published result and digest.
pub(crate) fn previous_consultation(
    db: &Connection,
    task: &str,
    through_revision: i64,
) -> CoreResult<Option<Value>> {
    Ok(db.query_row(
        "SELECT r.id,e.digest,e.sequence,n.revision
         FROM runtime_nodes n
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN reports r ON r.task_id=n.task_id AND r.id=json_extract(n.result_json,'$.report_ref') AND r.kind='report'
         JOIN editions e ON e.report_id=r.id AND e.digest=json_extract(n.result_json,'$.report_digest')
         WHERE n.task_id=? AND n.revision<=? AND n.node_id='_consultation'
         AND n.role='worker-senior-consultant' AND n.stage='execution' AND n.status='completed'
         AND EXISTS(SELECT 1 FROM task_events t WHERE t.task_id=n.task_id
           AND t.event_type='worker_result' AND t.assignment_ref IN (n.assignment_ref,p.attempt_id)
           AND json_extract(t.payload_json,'$.report_ref')=r.id)
         AND EXISTS(SELECT 1 FROM runtime_events w WHERE w.task_id=n.task_id AND w.type='WORKER_COMPLETED'
           AND json_extract(w.payload_json,'$.assignment_ref')=n.assignment_ref
           AND json_extract(w.payload_json,'$.attempt_id')=p.attempt_id
           AND json_extract(w.payload_json,'$.result.report_ref')=r.id
           AND json_extract(w.payload_json,'$.result.report_digest')=e.digest)
         ORDER BY n.revision DESC,e.sequence DESC LIMIT 1",
        (task, through_revision), |row| Ok(json!({"report_id":row.get::<_, String>(0)?,
            "node":CONSULTATION,"role":"senior-consultant","sha256":row.get::<_, String>(1)?,
            "artifact_revision":row.get::<_, i64>(2)?,"plan_revision":row.get::<_, i64>(3)?,"availability":"recorded"})),
    ).optional()?)
}

/// Runtime-derived previews are retained with the exact plan receipt, never recomputed on replay.
pub fn accept_routed_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    plan: &Value,
    model_hints: &Value,
) -> CoreResult<Value> {
    accept_observed_tx(db, task, actor, key, plan, model_hints, None)
}

pub fn accept_observed_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    plan: &Value,
    model_hints: &Value,
    manifest: Option<&ReopenedManifest>,
) -> CoreResult<Value> {
    accept_submission_tx(
        db,
        task,
        actor,
        key,
        &json!({"request_key":key,"plan":plan}),
        model_hints,
        manifest,
    )
}

/// Keep the old digest for ordinary submissions. A prospective decision is
/// part of the idempotent request, never a field of the worker plan.
pub fn accept_submission_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    submission: &Value,
    model_hints: &Value,
    manifest: Option<&ReopenedManifest>,
) -> CoreResult<Value> {
    let plan = &submission["plan"];
    let next = submission.get("next_phase");
    if submission["request_key"] != key
        || submission
            .as_object()
            .is_none_or(|o| o.len() != 2 + usize::from(next.is_some()))
        || next.is_some_and(|v| !matches!(v.as_str(), Some("review" | "verification")))
    {
        return refuse("invalid_arguments");
    }
    let payload = if next.is_some() { submission } else { plan };
    // A read-only sprint planning task's study names no commands: the runtime
    // verifies its deliverable, the submitted plan (see `sprint_planning`).
    // An id-only outcome entry keeps that outcome of the plan in force with its recorded
    // statement; the receipt still binds the plan exactly as submitted.
    request_tx(db, task, actor, key, "plan_submit", payload, || {
        let coordinator = super::completion::coordinator_channel(db, task, actor)?;
        if next.is_some() && !coordinator {
            return refuse("channel_authority_refused");
        }
        let inputs = recovery_execution::compare(db, task, manifest)?;
        let mut canonical = validate_compared_submission(db, task, plan, &inputs)?;
        let (state, revision) = domain::task_tx(db, task)?;
        if state != TaskState::Planning {
            return refuse("plan_not_expected");
        }
        // An answer plan is one investigation for the owner's question. Another one is
        // allowed only for a piece the first could not establish, and only once.
        if canonical["deliverable"] == ANSWER {
            if super::automatic::enabled(db, task)? {
                return refuse("automatic_answer_plan_not_allowed");
            }
            let earlier = answer_plans_since_owner_input(db, task)?;
            if earlier >= MAX_ANSWER_PLANS {
                return refuse("answer_plan_replan_limit");
            }
            if earlier >= 1 && canonical.get("missing_piece").is_none() {
                return refuse("answer_plan_missing_piece_required");
            }
            if earlier == 0 && canonical.get("missing_piece").is_some() {
                return refuse("plan_missing_piece_unexpected");
            }
            // Workers of an answer plan never write the project: the runtime marks every
            // node read-only, so no write reservation, project write or outside write exists.
            for node in canonical["tasks"].as_array_mut().unwrap() {
                node["read_only"] = json!(true);
            }
        }
        for node in canonical["tasks"].as_array().unwrap() {
            validate_competency_decision(node)?;
        }
        let live:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND kind='worker' AND state!='released')",[task],|r|r.get(0))?;
        if live {
            return refuse("workers_still_live_or_unknown");
        }
        crate::required_reports::validate_existing(db, task, &canonical)?;
        // A read-only sprint planning task dispatches only read-only specialists.
        super::sprint_planning::require_read_only_plan(db, task, &canonical)?;
        // The owner's write denials in force (lifted ones excluded).
        let denied = super::steering::denials(db, task)?;
        for n in canonical["tasks"].as_array().unwrap() {
            if policy::plan_node_read_only(n) {
                continue;
            }
            if n["scope"].as_array().unwrap().iter().any(|s| {
                denied
                    .iter()
                    .any(|p| policy::overlaps(s.as_str().unwrap(), p))
            }) {
                return refuse("write_denied");
            }
        }
        // An open owner decision is asked before the blocked work is planned again.
        super::obstacles::require_owner_question_tx(db, task)?;
        if let Some(hold) = crate::workspace::worktrees::assignments::hold_submission_tx(db, task)?
        {
            return Ok(hold);
        }
        // Required verification commands (failed checks, an approved stage that missed the
        // goal) are runtime-owned: a plan that leaves one out gets it appended, never refused.
        // Only on coordinator opt-in, fold tiny same-role steps into coherent
        // deliverables before ownership binding. Nodes of the plan in force stay as
        // submitted so retained work keeps its node.
        let submitted_tasks = canonical["tasks"].clone();
        // Fusion never applies to an answer plan (its nodes are runtime-marked
        // read-only), a sprint planning task or a sprint member with a declared contract.
        let ordinary_changes = canonical["deliverable"] != ANSWER
            && !super::sprint_planning::enabled(db, task)?
            && crate::deliverables::runtime_contract(db, task)?.is_none();
        let merges = if ordinary_changes && canonical["runtime_fusion"] == true {
            let mut keep: BTreeSet<String> = plan_in_force(db, task)?
                .iter()
                .flat_map(|p| p["tasks"].as_array().cloned().unwrap_or_default())
                .filter_map(|n| n["id"].as_str().map(str::to_owned))
                .collect();
            keep.extend(
                canonical["review_policy"]["nodes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|n| n.as_str().map(str::to_owned)),
            );
            super::plan_merge::normalize(&mut canonical, &keep)
        } else {
            Vec::new()
        };
        // Outcomes carried forward are bound to the approved review of the plan in force.
        bind_carried_tx(db, task, &mut canonical)?;
        // A producer's typed sprint outputs are runtime-owned deliverables.
        // Bind them to one execution node before the graph is persisted so a
        // multi-node plan cannot publish an ambiguous artifact.
        crate::deliverables::bind_plan_outputs(db, task, &mut canonical)?;
        let scope = super::scope_reduction::current(db, task)?;
        let previous = plan_in_force(db, task)?;
        if let (Some(scope), Some(previous)) = (&scope, &previous) {
            super::scope_reduction::apply_replacement(previous, scope, &mut canonical)?;
            // `apply_replacement` restores runtime-owned checks after the
            // submitted plan has been validated.  Reconcile bindings against
            // that final command list so a retired command (including one
            // beyond the submitted 16-command prefix) cannot survive only in
            // `verification_outcomes_by_command`.
            super::scope_reduction::prune_bindings(&mut canonical);
        }
        // An answer plan changes nothing, so no earlier check is owed to it.
        let kept_verification = if canonical["deliverable"] == ANSWER {
            Vec::new()
        } else {
            keep_required_verification(db, task, &mut canonical)?
        };
        super::scope_reduction::retain_bindings(db, task, &mut canonical)?;
        // Runtime additions (retained checks and scope-replacement checks) are
        // part of the final plan contract too; never persist a plan that has
        // escaped the advertised command bound or syntax validation.
        if canonical["deliverable"] != ANSWER
            && !super::sprint_planning::command_free_study(db, task, &canonical)?
        {
            verification(&canonical["verification"])?;
        }
        // The goal outcomes of the plan in force survive the replan, and a plan whose
        // approved work missed the goal keeps that plan's verification commands.
        if let Some(previous) = &previous {
            super::scope_reduction::keep_exclusions(db, task, previous, &canonical)?;
            // Only ordinary changes plans. Investigation outcomes have a separate
            // lifetime and sprint contracts can prescribe their own deliverables.
            if ordinary_changes && previous["deliverable"] != ANSWER {
                outcome_source::require_owner_additions(db, task, previous, &canonical)?;
            }
            let baseline = replacement_baseline(db, task, previous.clone(), &canonical)?;
            let previous = match &scope {
                Some(scope) => super::scope_reduction::without_excluded(&baseline, scope),
                None => baseline,
            };
            require_kept_outcomes(&previous, &canonical)?;
            require_verification_order(db, task, &previous, &canonical)?;
        }
        let revision = revision + 1;
        let mut proposed = canonical["tasks"].as_array().unwrap().clone();
        let retained = match &previous {
            Some(previous) => {
                recovery_execution::select(db, task, revision - 1, previous, &canonical, &inputs)?
            }
            None => Default::default(),
        };
        let pending = |node: &Value| {
            node["id"]
                .as_str()
                .is_none_or(|id| !retained.contains_key(id))
        };
        // A step restored for its report must never turn into an unrequested
        // dispatch if binding or normalization changed its eligibility.
        if proposed.iter().any(|node| {
            pending(node)
                && !plan["tasks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|n| n["id"] == node["id"])
        }) {
            return refuse("retained_execution_unbound");
        }
        // Keep the exact repeated-failure input attached to the coordinator's
        // plan without changing its assignments or dependency edges.
        let diagnosis = super::diagnosis::open(db, task)?;
        let explicit = explicit_consultation(db, task, revision - 1)?;
        let automatic = super::automatic::consultation(db, task, revision - 1)?;
        let (escalation, additional_recovery) = match (explicit, automatic) {
            (Some(explicit), recovery) => (Some(explicit), recovery),
            (None, recovery) => (recovery, None),
        };
        if let Some((request_event, escalation)) = escalation.as_ref() {
            let proposal = &escalation["proposal"];
            let mut objective = format!(
                "Answer this independent consultation question: {}\nReason: {}",
                proposal["question"]
                    .as_str()
                    .or_else(|| proposal["reason"].as_str())
                    .unwrap_or(""),
                proposal["reason"].as_str().unwrap_or("")
            );
            let mut reports = proposal["report_ids"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if let Some((_, recovery)) = &additional_recovery {
                objective.push_str("\nAutomatic recovery context: ");
                objective.push_str(recovery["proposal"]["reason"].as_str().unwrap_or(""));
                for report in recovery["proposal"]["report_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if !reports.contains(report) {
                        reports.push(report.clone());
                    }
                }
            }
            let prior=db.prepare("SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes WHERE task_id=? AND revision=? AND result_json IS NOT NULL ORDER BY rowid")?
                    .query_map((task,revision-1),|r|r.get::<_,Option<String>>(0))?.collect::<Result<Vec<_>,_>>()?;
            for report in prior.into_iter().flatten() {
                if !reports.contains(&json!(report)) {
                    reports.push(json!(report));
                }
            }
            let previous = previous_consultation(db, task, revision - 1)?;
            let mut packet = previous.into_iter().collect::<Vec<_>>();
            for report in reports {
                if packet.iter().any(|entry| entry["report_id"] == report) {
                    continue;
                }
                let metadata:Option<(String,i64)>=db.query_row("SELECT digest,sequence FROM editions e JOIN reports r ON r.id=e.report_id WHERE r.task_id=? AND r.id=? AND r.kind='report' ORDER BY sequence DESC LIMIT 1",
                        (task,report.as_str()),|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
                packet.push(if let Some((sha,sequence))=metadata { json!({"report_id":report,"sha256":sha,"artifact_revision":sequence,"availability":"recorded"}) }
                        else { json!({"report_id":report,"availability":"unavailable"}) });
            }
            for n in proposed.iter_mut().filter(|n| pending(n)) {
                n["dependencies"]
                    .as_array_mut()
                    .unwrap()
                    .insert(0, json!(CONSULTATION));
            }
            proposed.insert(0,json!({"id":CONSULTATION,"role":"worker-senior-consultant","objective":objective,"scope":["."],"dependencies":[]}));
            let mut receipt = json!({"role":"worker-senior-consultant","source_revision":revision-1,
                    "revision":revision,"node":CONSULTATION,"request_event":request_event,"dependency_reports":packet});
            if let Some((recovery_event, _)) = &additional_recovery {
                receipt["recovery_request_event"] = json!(recovery_event);
            }
            event_tx(db, task, "CONSULTATION_REQUIRED", receipt)?;
        }
        // The stored plan and PLAN_ACCEPTED carry exactly the nodes and edges that
        // were inserted, including a runtime-added `_consultation` node.
        let mut stored = canonical.clone();
        stored["tasks"] = json!(proposed);
        super::worker_retry::require_changed_route(
            db,
            task,
            stored["tasks"].as_array().unwrap().iter().filter(|node| {
                node["id"]
                    .as_str()
                    .is_some_and(|id| !retained.contains_key(id))
            }),
        )?;
        if !retained.is_empty() {
            stored[recovery_execution::KEY] = json!(retained
                .iter()
                .map(|(node, result)| (node, &result.source))
                .collect::<std::collections::BTreeMap<_, _>>());
        }
        // `review_cycle` restarts with the revision: it numbers this revision's review
        // and fix nodes and bounds its reviews, and every new revision needs its own
        // mandatory review. It is not the review budget: that belongs to the task
        // lineage across revisions and grants further fix rounds only while the
        // findings strictly shrink (`review::advance_tx`), so a continuation's new
        // plan never starts a fresh budget.
        db.execute(
            "UPDATE pending_questions SET status='superseded',answered_at=?
            WHERE task_id=? AND dedup_key LIKE 'obstacle:%' AND status='open'",
            (crate::now(), task),
        )?;
        db.execute("UPDATE runtime_tasks SET revision=?,plan_json=?,synthesis=NULL,review_cycle=0 WHERE task_id=?",
            (revision,stored.to_string(),task))?;
        for n in &proposed {
            let retained = n["id"].as_str().and_then(|id| retained.get(id));
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution',?,NULL,?)",
                (
                    task,
                    revision,
                    n["id"].as_str(),
                    n["role"].as_str(),
                    n["objective"].as_str(),
                    n["dependencies"].to_string(),
                    n["scope"].to_string(),
                    if retained.is_some() {
                        "completed"
                    } else {
                        "pending"
                    },
                    retained.map(|result| result.result.as_str()),
                ),
            )?;
        }
        // Depth reflects the work as planned, not the step size the runtime chose.
        let mut strategy = if merges.is_empty() {
            crate::strategy::select_plan(db, task, &stored)?
        } else {
            let mut planned = stored.clone();
            planned["tasks"] = submitted_tasks;
            crate::strategy::select_plan(db, task, &planned)?
        };
        if escalation.is_some() {
            strategy["consultation"] = json!("scheduled");
        }
        let warnings = policy::plan_scope_warnings(db, task, &stored)?;
        let mut accepted = json!({"revision":revision,"plan":stored,"strategy":strategy,"outcome_order_contract":1});
        if coordinator {
            accepted["coordinator_phases"] = json!(true);
        }
        if let Some(next) = next {
            accepted["next_phase"] = next.clone();
            accepted["channel_id"] = json!(actor);
            accepted["request_key"] = json!(key);
            accepted["request_digest"] = json!(super::request_digest("plan_submit", payload)?);
            accepted["proposal_digest"] = json!(super::request_digest("plan_submit", plan)?);
        }
        if let Some(diagnosis) = diagnosis {
            accepted["repeated_verification_failure_events"] = diagnosis["events"].clone();
        }
        if let Some(previous) = previous {
            accepted["nodes"] = recovery_execution::changes(
                db,
                task,
                revision - 1,
                &previous,
                &stored,
                &retained,
                &inputs,
            )?;
            inputs.record(db, task, revision - 1)?;
        }
        if crate::deliverables::runtime_contract(db, task)?.is_some_and(|contract| {
            contract["consumes"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
        }) {
            accepted["sprint_consumer_channel"] = json!(actor);
        }
        if !warnings.is_empty() {
            accepted["scope_warnings"] = json!(warnings);
        }
        if !merges.is_empty() {
            accepted["fused_nodes"] = json!(merges);
        }
        event_tx(db, task, "PLAN_ACCEPTED", accepted)?;
        if !merges.is_empty() {
            event_tx(
                db,
                task,
                super::plan_merge::FUSED,
                json!({"revision":revision,"merges":merges}),
            )?;
        }
        if let Some(mut scope) = scope {
            scope["applied_revision"] = json!(revision);
            event_tx(db, task, super::scope_reduction::APPLIED, scope)?;
        }
        if !kept_verification.is_empty() {
            event_tx(
                db,
                task,
                VERIFICATION_KEPT,
                json!({"revision":revision,"kept":kept_verification}),
            )?;
        }
        domain::state_tx(db, task, TaskState::PlanReady, None)?;
        let mut reply = json!({"revision":revision,"state":"PLAN_READY","model_hints":model_hints,
            "next_action":"End this turn now. Cortex schedules the accepted assignments.",
            "question_guidance":"Ask unresolved owner decisions before submitting the plan, while PLANNING, or when the runtime returns the task to RECONCILING."});
        if let Some(next) = next {
            reply["next_phase"] = next.clone();
        }
        if !retained.is_empty() {
            reply["retained_execution"] = json!(retained.keys().collect::<Vec<_>>());
        }
        if !warnings.is_empty() {
            reply["scope_warnings"] = json!(warnings);
        }
        if !kept_verification.is_empty() {
            reply["verification_kept_by_runtime"] = json!(kept_verification);
        }
        if !merges.is_empty() {
            reply["nodes_fused_by_runtime"] = json!(merges);
        }
        Ok(reply)
    })
}
