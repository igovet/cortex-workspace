//! Runtime evidence for a GitHub issue action scoped to one plan outcome.
use super::{completion::EvidenceSnapshot, event_tx, plan, scope_reduction::CHECK_BINDINGS};
use crate::{error::refuse, CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Spec {
    pub id: String,
    pub node: String,
    pub repository: String,
    pub issue: u64,
    pub checks: Vec<Vec<String>>,
}

impl Spec {
    pub fn close_argv(&self) -> Vec<String> {
        vec![
            "gh".into(),
            "issue".into(),
            "close".into(),
            self.issue.to_string(),
            "--repo".into(),
            format!("github.com/{}", self.repository),
        ]
    }

    pub fn view_argv(&self) -> Vec<String> {
        vec![
            "gh".into(),
            "issue".into(),
            "view".into(),
            self.issue.to_string(),
            "--repo".into(),
            format!("github.com/{}", self.repository),
            "--json".into(),
            "number,state,url".into(),
        ]
    }
}

fn from_plan(plan: &Value) -> CoreResult<Vec<Spec>> {
    let mut specs = Vec::new();
    let mut targets = BTreeSet::new();
    let mut producers = BTreeSet::new();
    for outcome in plan["outcomes"].as_array().into_iter().flatten() {
        let Some(action) = outcome.get("ready_action") else {
            continue;
        };
        let invalid = CoreError::Refused("invalid_outcome_ready_action");
        let id = outcome["id"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_outcome_ready_action"))?;
        let fields = action
            .as_object()
            .ok_or(CoreError::Refused("invalid_outcome_ready_action"))?;
        let repository = action["repository"]
            .as_str()
            .filter(|repo| valid_repository(repo))
            .ok_or(CoreError::Refused("invalid_outcome_ready_action"))?
            .to_ascii_lowercase();
        let issue = action["issue"]
            .as_u64()
            .filter(|issue| (1..=i32::MAX as u64).contains(issue))
            .ok_or(CoreError::Refused("invalid_outcome_ready_action"))?;
        let owners: Vec<_> = plan["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|node| {
                node["delivers"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&outcome["id"]))
            })
            .collect();
        if fields.len() != 2
            || !outcome["deferred"].is_null()
            || !targets.insert((repository.clone(), issue))
        {
            return Err(invalid);
        }
        let [owner] = owners.as_slice() else {
            return Err(invalid);
        };
        let node = owner["id"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_outcome_ready_action"))?;
        let checks = plan[CHECK_BINDINGS]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|binding| {
                binding["outcomes"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&outcome["id"]))
            })
            .map(|binding| serde_json::from_value::<Vec<String>>(binding["argv"].clone()))
            .collect::<Result<Vec<_>, _>>()?;
        if !producers.insert(node)
            || checks.is_empty()
            || checks
                .iter()
                .any(|argv| super::completion::trivial_command(argv))
        {
            return Err(invalid);
        }
        specs.push(Spec {
            id: id.into(),
            node: node.into(),
            repository,
            issue,
            checks,
        });
    }
    Ok(specs)
}

fn valid_repository(value: &str) -> bool {
    let Some((owner, repo)) = value.split_once('/') else {
        return false;
    };
    let valid = |part: &str, max: usize, punctuation: &[u8]| {
        !part.is_empty()
            && part.len() <= max
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || punctuation.contains(&b))
    };
    valid(owner, 39, b"-") && !owner.starts_with('-') && valid(repo, 100, b"._-")
}

pub(super) fn validate_plan(plan: &Value) -> CoreResult<()> {
    from_plan(plan).map(|_| ())
}

pub fn specs(db: &Connection, task: &str) -> CoreResult<Vec<Spec>> {
    plan::plan_in_force(db, task)?
        .as_ref()
        .map(from_plan)
        .transpose()
        .map(Option::unwrap_or_default)
}

// The report, assignment and completed event must all refer to the current
// repair. A steering invalidation discards only the specified outcome's proof.
pub fn execution(db: &Connection, task: &str, spec: &Spec) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String, String)> = db.query_row(
        "SELECT e.id,e.payload_json,n.result_json FROM runtime_tasks t
         JOIN runtime_nodes n ON n.task_id=t.task_id AND n.revision=t.revision
         JOIN runtime_events e ON e.task_id=n.task_id AND e.type='WORKER_COMPLETED'
            AND e.actor='runtime' AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE t.task_id=?1 AND n.node_id=?2 AND n.stage='execution' AND n.status='completed'
         AND e.id>coalesce((SELECT max(id) FROM runtime_events
            WHERE task_id=?1 AND actor='runtime' AND
                 (type='TASK_REOPENED' OR (type='OUTCOME_EVIDENCE_INVALIDATED'
                   AND json_extract(payload_json,'$.outcome')=?3))),0)
         ORDER BY e.id DESC LIMIT 1",
        (task, &spec.node, &spec.id), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
    ).optional()?;
    let Some((event, payload, stored)) = row else {
        return Ok(None);
    };
    let mut payload: Value = serde_json::from_str(&payload)?;
    let result: Value = serde_json::from_str(&stored)?;
    let report = result["report_ref"]
        .as_str()
        .zip(result["report_digest"].as_str());
    let Some((report, digest)) = report else {
        return Ok(None);
    };
    let retained: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM reports r JOIN editions e ON e.report_id=r.id
         WHERE r.task_id=? AND r.id=? AND e.digest=?
           AND e.sequence=(SELECT max(sequence) FROM editions WHERE report_id=r.id))",
        (task, report, digest),
        |r| r.get(0),
    )?;
    if !retained || payload["result"] != result {
        return Ok(None);
    }
    payload["execution_event"] = json!(event);
    Ok(Some((event, payload)))
}

/// The next evidence-only attempt inherits the runtime's exact preceding result.
pub fn verification_sources(
    db: &Connection,
    task: &str,
    spec: &Spec,
    execution: &Value,
) -> CoreResult<Vec<Value>> {
    let mut sources = vec![execution.clone()];
    let (_, revision) = super::domain::task_tx(db, task)?;
    let Some(continuation) = super::review::evidence_continuation(db, task, revision, &spec.node)?
    else {
        return Ok(sources);
    };
    let Some(previous) = continuation["previous_assignment"].as_str() else {
        return Ok(sources);
    };
    let raw: Option<String> = db.query_row(
        "SELECT e.payload_json FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
         AND e.type='WORKER_COMPLETED' AND json_extract(e.payload_json,'$.assignment_ref')=?2
         AND e.id < ?3 AND e.id>coalesce((SELECT max(id) FROM runtime_events
            WHERE task_id=?1 AND actor='runtime' AND (type='TASK_REOPENED' OR
                (type='OUTCOME_EVIDENCE_INVALIDATED' AND json_extract(payload_json,'$.outcome')=?4))),0)
         ORDER BY e.id DESC LIMIT 1",
        (task,previous,execution["execution_event"].as_i64(),&spec.id), |r| r.get(0)).optional()?;
    if let Some(raw) = raw {
        let event: Value = serde_json::from_str(&raw)?;
        if event["result"] == continuation["previous_result"] {
            sources.push(event);
        }
    }
    Ok(sources)
}

pub fn check_inputs(result: &Value) -> Vec<Vec<String>> {
    result["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|check| {
            let binding = if check["outcome"] == "failed" {
                &check["rerun_binding"]
            } else if check["verified_work_set"]["kind"] == "work_set" {
                &check["verified_work_set"]
            } else {
                &check["revision_binding"]
            };
            (binding["kind"] == "work_set")
                .then(|| serde_json::from_value(binding["work_set"].clone()).ok())
                .flatten()
        })
        .collect()
}

struct CheckEvidence {
    receipts: Vec<Value>,
    missing: Vec<Vec<String>>,
}

fn verified_checks(
    db: &Connection,
    task: &str,
    spec: &Spec,
    result: &Value,
    snapshot: &EvidenceSnapshot,
    work_sets: &BTreeMap<Vec<String>, String>,
) -> CoreResult<CheckEvidence> {
    let mut receipts = Vec::new();
    let mut missing = Vec::new();
    let mut references = BTreeSet::new();
    let Some(execution_event) = result["execution_event"].as_i64() else {
        return Ok(CheckEvidence { receipts, missing: spec.checks.clone() });
    };
    let Some(repair_paths) = super::outcome_review::paths(db, task, spec, execution_event)? else {
        return Ok(CheckEvidence { receipts, missing: spec.checks.clone() });
    };
    let sources = verification_sources(db, task, spec, result)?;
    let checks = sources.iter().flat_map(|source| {
        source["result"]["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(move |check| (source, check))
    });
    for argv in &spec.checks {
        let mut found = None;
        for (source, check) in checks.clone() {
            let (reference, binding) = match check["outcome"].as_str() {
                Some("passed") if check["evidence_strength"] == "verified" => {
                    (&check["tool_call_ref"], &check["revision_binding"])
                }
                Some("failed") if check["closed_as"] == "runtime_observed_inline_rerun" => {
                    (&check["closed_by"], &check["rerun_binding"])
                }
                _ => continue,
            };
            let Some(reference) = reference.as_str() else {
                continue;
            };
            let mut query = db.prepare(
                "SELECT r.result_json,r.actor,r.operation FROM runtime_requests r JOIN trusted_channels c
                 ON c.channel_id=r.actor AND c.task_id=r.task_id
                 WHERE r.task_id=? AND c.attempt_id=(SELECT attempt_id FROM delegation_provisioning
                   WHERE task_id=? AND idempotency_key=?)
                 AND r.operation IN ('command_run','outside_command')
                 AND json_extract(r.result_json,'$.tool_call_ref')=? LIMIT 2")?;
            let rows = query
                .query_map(
                    (task, task, source["assignment_ref"].as_str(), reference),
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    },
                )?
                .collect::<Result<Vec<_>, _>>()?;
            let [(raw, channel, operation)] = rows.as_slice() else {
                continue;
            };
            let stored: Value = serde_json::from_str(raw)?;
            let receipt = if operation == "outside_command" {
                let mut receipt = stored["reply"]["structuredContent"].clone();
                crate::workspace::worktrees::bind_outside_receipt(db, task, &mut receipt)?;
                receipt
            } else {
                stored
            };
            let matches = match crate::workspace::worktrees::assignments::worker_receipt_matches(
                db, task, channel, &receipt,
            )? {
                Some(matches) => matches,
                None => crate::workspace::worktrees::receipt_matches(db, task, &receipt, true)?,
            };
            if receipt["argv"] != json!(argv)
                || receipt["complete"] != true
                || receipt["exit_code"] != 0
                || !receipt["failure"].is_null()
                || !receipt["signal"].is_null()
                || receipt["truncated"] == true
                || receipt["output_truncated"] == true
                || references.contains(reference)
                || !matches
            {
                continue;
            }
            let stable = if check["verified_work_set"]["kind"] == "work_set" {
                &check["verified_work_set"]
            } else {
                binding
            };
            let work_set_matches = if stable["kind"] == "work_set" {
                let paths = serde_json::from_value::<Vec<String>>(stable["work_set"].clone())?;
                let record = super::worker_checks::work_set_record(db, task, reference)?;
                record
                    .as_ref()
                    .is_some_and(|record| super::worker_checks::work_set_binding(record) == *stable)
                    && repair_paths
                        .iter()
                        .all(|path| super::worker_checks::in_work_set(path, &paths))
                    && work_sets
                        .get(&paths)
                        .is_some_and(|d| stable["digest"] == *d)
            } else {
                false
            };
            let checkout_matches = binding["kind"] == "checkout"
                && !snapshot.incomplete
                && !snapshot.cap_reached
                && !snapshot.metadata_only
                && snapshot
                    .project_digest
                    .as_ref()
                    .is_some_and(|d| receipt["revision_digest"] == *d);
            if work_set_matches || checkout_matches {
                references.insert(reference);
                found = Some(json!({"argv":argv,"receipt":reference,
                    "binding":if work_set_matches {stable} else {binding}}));
                break;
            }
        }
        if let Some(found) = found {
            receipts.push(found);
        } else {
            missing.push(argv.clone());
        }
    }
    Ok(CheckEvidence { receipts, missing })
}

pub fn status(
    db: &Connection,
    task: &str,
    outcome: &str,
    snapshot: &EvidenceSnapshot,
    work_sets: &BTreeMap<Vec<String>, String>,
) -> CoreResult<Value> {
    let spec = specs(db, task)?
        .into_iter()
        .find(|spec| spec.id == outcome)
        .ok_or(CoreError::Refused("outcome_ready_action_unknown"))?;
    let Some((execution_event, event)) = execution(db, task, &spec)? else {
        return Ok(json!({"state":"repair_pending","outcome":outcome,"node":spec.node}));
    };
    let Some(review_event) =
        super::outcome_review::approved(db, task, &spec, snapshot, execution_event)?
    else {
        return Ok(
            json!({"state":"review_pending","outcome":outcome,"execution_event":execution_event,
                "report":event["result"]["report_ref"]}),
        );
    };
    let CheckEvidence { receipts, missing } = verified_checks(db, task, &spec, &event, snapshot, work_sets)?;
    if !missing.is_empty() {
        return Ok(
            json!({"state":"verification_pending","outcome":outcome,"execution_event":execution_event,
                "review_event":review_event,"missing_verification":missing,"verified_checks":receipts}),
        );
    }
    let source = owner_context(db, task)?.map(|(id, _)| id);
    let evidence = json!({"spec":spec,"execution_event":execution_event,"review_event":review_event,
        "report":event["result"]["report_ref"],"report_digest":event["result"]["report_digest"],
        "repair_source":event["result"]["project_digest"],"checks":receipts});
    let binding = crate::digest(&serde_json::to_vec(&evidence)?);
    let latest = latest_action(db, task, outcome)?;
    let settled = latest.as_ref().is_some_and(|(_, action)| {
        action["provider_state"] == "CLOSED" && action["binding"] == binding
    });
    let launch = latest
        .as_ref()
        .filter(|(_, action)| action["request_key"].is_string());
    let already_attempted = latest.as_ref().is_some_and(|(_, action)| {
        action["mutation_attempted"] == true
            && action["source_context"]
                .as_i64()
                .is_some_and(|then| source.is_none_or(|current| current <= then))
    });
    let state = if settled {
        "confirmed"
    } else if launch.is_some() {
        "reconciliation_required"
    } else if already_attempted {
        "provider_open"
    } else {
        "ready"
    };
    Ok(
        json!({"state":state,"outcome":outcome,"binding":binding,"evidence":evidence,"action":latest.map(|(id,action)| json!({"event":id,"record":action}))}),
    )
}

fn latest_action(db: &Connection, task: &str, outcome: &str) -> CoreResult<Option<(i64, Value)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=?1 AND actor='runtime'
         AND type IN ('OUTCOME_ACTION_AUTHORIZED','OUTCOME_ACTION_OBSERVED')
         AND json_extract(payload_json,'$.outcome')=?2
         AND id>coalesce((SELECT max(id) FROM runtime_events
                         WHERE task_id=?1 AND type='TASK_REOPENED'),0)
         ORDER BY id DESC LIMIT 1",
            (task, outcome),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(id, raw)| Ok((id, serde_json::from_str(&raw)?)))
        .transpose()
}

/// Called from the ordinary external command broker, in the same writer
/// transaction that admits a launch, after its exact one-shot owner decision.
pub fn authorize_tx(
    db: &Transaction<'_>,
    task: &str,
    outcome: &str,
    binding: &str,
    request_key: &str,
    channel: &str,
    owner_decision_event: i64,
    snapshot: &EvidenceSnapshot,
    work_sets: &BTreeMap<Vec<String>, String>,
) -> CoreResult<i64> {
    let state = status(db, task, outcome, snapshot, work_sets)?;
    if state["state"] != "ready" || state["binding"] != binding {
        return refuse("outcome_not_ready");
    }
    let evidence = &state["evidence"];
    let spec = specs(db, task)?
        .into_iter()
        .find(|spec| spec.id == outcome)
        .ok_or(CoreError::Refused("outcome_ready_action_unknown"))?;
    if authorization(db, task, &spec, binding)? != Some(owner_decision_event) {
        return refuse("outcome_owner_authorization_required");
    }
    event_tx(
        db,
        task,
        "OUTCOME_ACTION_AUTHORIZED",
        json!({"outcome":outcome,"binding":binding,"request_key":request_key,
            "channel_id":channel,"owner_decision_event":owner_decision_event,
            "source_context":owner_context(db,task)?.map(|(id,_)| id),
            "repository":evidence["spec"]["repository"],"issue":evidence["spec"]["issue"],
            "evidence":evidence}),
    )
}

pub fn provider_state(spec: &Spec, body: &str) -> Option<&'static str> {
    let issue: Value = serde_json::from_str(body).ok()?;
    let url = format!(
        "https://github.com/{}/issues/{}",
        spec.repository, spec.issue
    );
    if issue["number"] != spec.issue
        || !issue["url"]
            .as_str()
            .is_some_and(|observed| observed.eq_ignore_ascii_case(&url))
    {
        return None;
    }
    match issue["state"].as_str() {
        Some("OPEN") => Some("OPEN"),
        Some("CLOSED") => Some("CLOSED"),
        _ => None,
    }
}

/// A distinct readback of the exact provider item settles uncertainty. A read
/// reporting OPEN permits a new owner-authorized launch only after the previous
/// supervisor has settled. CLOSED is always retained as a provider fact.
pub fn observe_provider_tx(
    db: &Transaction<'_>,
    task: &str,
    outcome: &str,
    binding: &str,
    channel: &str,
    read_key: &str,
) -> CoreResult<Value> {
    let spec = specs(db, task)?
        .into_iter()
        .find(|s| s.id == outcome)
        .ok_or(CoreError::Refused("outcome_ready_action_unknown"))?;
    let prior = latest_action(db, task, outcome)?;
    let raw: String = db.query_row(
        "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
          AND operation='outside_command'",
        (task, channel, read_key),
        |r| r.get(0),
    )?;
    let receipt: Value = serde_json::from_str(&raw)?;
    let reference = receipt["tool_call_ref"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(CoreError::Refused("outcome_provider_unconfirmed"))?;
    if let Some((id, action)) = &prior {
        if action["read_receipt"] == reference {
            return Ok(json!({"event":id,"provider_state":action["provider_state"]}));
        }
    }
    let started: Option<i64> = db
        .query_row(
            "SELECT id FROM runtime_events WHERE task_id=? AND actor='runtime'
          AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.ref')=?
          ORDER BY id DESC LIMIT 1",
            (task, reference),
            |r| r.get(0),
        )
        .optional()?;
    if receipt["argv"] != json!(spec.view_argv())
        || receipt["complete"] != true
        || receipt["settled"] != true
        || receipt["exit_code"] != 0
        || !receipt["failure"].is_null()
        || !receipt["signal"].is_null()
        || receipt["output_truncated"] != false
        || receipt["output_complete"] != true
        || started.is_none_or(|start| prior.as_ref().is_some_and(|(id, _)| start <= *id))
    {
        return refuse("outcome_provider_unconfirmed");
    }
    let state = receipt["reply"]["structuredContent"]["output"]
        .as_str()
        .and_then(|body| provider_state(&spec, body))
        .ok_or(CoreError::Refused("outcome_provider_unconfirmed"))?;
    if let Some((_, action)) = &prior {
        if let Some((key, actor)) = action["request_key"]
            .as_str()
            .zip(action["channel_id"].as_str())
        {
            let settled: Option<i64> = db.query_row(
                "SELECT max(e.id) FROM runtime_requests r JOIN runtime_events e ON e.task_id=r.task_id
                 WHERE r.task_id=? AND r.actor=? AND r.request_key=? AND r.operation='outside_command'
                   AND (json_extract(r.result_json,'$.settled')=1 OR
                     (json_extract(r.result_json,'$.complete')=1 AND json_type(r.result_json,'$.reply')='object'))
                   AND e.actor='runtime' AND (
                     (e.type='NATIVE_OUTSIDE_SETTLED'
                      AND json_extract(e.payload_json,'$.request_key')=r.request_key
                      AND json_extract(e.payload_json,'$.channel_id')=r.actor)
                     OR (e.type='NATIVE_COMMAND_FINISHED'
                      AND json_extract(e.payload_json,'$.receipt.tool_call_ref')=
                          json_extract(r.result_json,'$.tool_call_ref')))",
                (task,actor,key), |r| r.get(0))?;
            if settled.is_none_or(|done| started.is_none_or(|start| done >= start)) {
                return refuse("outcome_action_in_flight");
            }
        }
    }
    let execution_event = execution(db, task, &spec)?.map(|(id, _)| id);
    let id = event_tx(
        db,
        task,
        "OUTCOME_ACTION_OBSERVED",
        json!({
            "outcome":outcome,"binding":binding,"provider_state":state,"read_receipt":reference,
            "execution_event":execution_event,
            "repository":spec.repository,"issue":spec.issue,
            "authorization":prior.as_ref().filter(|(_,action)| action["request_key"].is_string()).map(|(id,_)| *id)
               .or_else(|| prior.as_ref().and_then(|(_,action)| action["authorization"].as_i64())),
            "mutation_attempted":prior.as_ref().is_some_and(|(_,action)| action["request_key"].is_string() || action["mutation_attempted"] == true),
            "owner_decision_event":prior.as_ref().and_then(|(_,action)| action["owner_decision_event"].as_i64()),
            "source_context":prior.as_ref().and_then(|(_,action)| action["source_context"].as_i64()),
        }),
    )?;
    Ok(json!({"event":id,"provider_state":state}))
}

pub(super) fn invalidate_tx(
    db: &Transaction<'_>,
    task: &str,
    before: &Value,
    source: &str,
    items: &Value,
    next: &mut Value,
    changes: &mut Value,
) -> CoreResult<()> {
    let Some(items) = items.as_array() else {
        return Ok(());
    };
    let source_event: Option<i64> = db.query_row(
        "SELECT id FROM runtime_events WHERE actor='runtime' AND task_id=? AND type='USER_STEERING'
          AND json_extract(payload_json,'$.request')=? ORDER BY id DESC LIMIT 1",
        (task,source), |r| r.get(0)).optional()?;
    let source_event =
        source_event.ok_or(CoreError::Refused("active_steering_source_not_handed"))?;
    let specs = from_plan(before)?;
    let mut invalidated = BTreeSet::new();
    for item in items {
        let outcome = item["outcome"]
            .as_str()
            .filter(|s| invalidated.insert(*s))
            .ok_or(CoreError::Refused("invalid_outcome_invalidation"))?;
        let reason = item["reason"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 1000)
            .ok_or(CoreError::Refused("invalid_outcome_invalidation"))?;
        let spec = specs
            .iter()
            .find(|s| s.id == outcome)
            .ok_or(CoreError::Refused("outcome_ready_action_unknown"))?;
        let (state, revision) = super::domain::task_tx(db, task)?;
        let prior = execution(db, task, spec)?;
        let mut followup = None;
        if let Some((execution_event, prior)) = &prior {
            let assignment = prior["assignment_ref"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_outcome_invalidation"))?;
            let active_producer: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM capacity_reservations
                    WHERE task_id=? AND assignment_ref=? AND state!='released')",
                (task, assignment),
                |r| r.get(0),
            )?;
            if state != crate::TaskState::Executing
                || active_producer
                || provider_in_flight(db, task, Some(outcome))?
                || super::effects::claim_blocked(
                    db,
                    task,
                    assignment,
                    prior["attempt_id"].as_str(),
                )?
                || crate::deliverables::runtime_contract(db, task)?.is_some()
            {
                return refuse("outcome_invalidation_replan_required");
            }
            // Only future work can change inputs. Check the real graph, including
            // worker-linked dependencies and already claimed pending retries.
            let mut graph: Vec<_> = crate::scheduler::revision_nodes(db, task, revision)?
                .into_iter()
                .map(|(node, _)| node)
                .collect();
            super::waits::dependency::apply_edges(db, task, revision, &mut graph)?;
            let locked = plan::locked_execution_nodes(db, task, revision)?;
            let mut affected = BTreeSet::from([spec.node.clone()]);
            loop {
                let count = affected.len();
                for node in graph.iter().filter(|n| n.stage == "execution") {
                    if node.dependencies.iter().any(|d| affected.contains(d)) {
                        if locked.contains(&node.id) {
                            return refuse("outcome_invalidation_replan_required");
                        }
                        affected.insert(node.id.clone());
                    }
                }
                if affected.len() == count {
                    break;
                }
            }
            let id = format!("followup_{source_event}_{execution_event}");
            let nodes = next["tasks"]
                .as_array_mut()
                .ok_or(CoreError::Refused("invalid_plan_node"))?;
            let producer = nodes
                .iter_mut()
                .find(|node| node["id"] == spec.node)
                .ok_or(CoreError::Refused("active_plan_graph_mismatch"))?;
            let mut work = producer.clone();
            // The assignment and its report stay intact. Only the obligation
            // to supply fresh proof for this exact outcome moves to the new row.
            producer["delivers"]
                .as_array_mut()
                .ok_or(CoreError::Refused("invalid_outcome_invalidation"))?
                .retain(|value| value != outcome);
            work["id"] = json!(id);
            work["delivers"] = json!([outcome]);
            work["dependencies"] = json!([spec.node]);
            work["objective"] = json!(format!(
                "Update outcome {outcome} from completed step {}. Owner update: {reason}",
                spec.node
            ));
            let denials = super::steering::denials(db, task)?;
            if !crate::scheduler::policy::plan_node_read_only(&work)
                && work["scope"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .any(|path| {
                        denials
                            .iter()
                            .any(|d| crate::scheduler::policy::overlaps(path, d))
                    })
            {
                return refuse("write_denied");
            }
            super::worker_retry::require_changed_route(db, task, std::iter::once(&work))?;
            if graph.iter().any(|n| n.id == id) {
                return refuse("duplicate_or_invalid_node");
            }
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','pending',NULL,NULL)",
                (
                    task,
                    revision,
                    &id,
                    work["role"].as_str(),
                    work["objective"].as_str(),
                    work["dependencies"].to_string(),
                    work["scope"].to_string(),
                ),
            )?;
            for consumer in graph
                .iter()
                .filter(|n| n.stage == "execution" && n.dependencies.contains(&spec.node))
            {
                let current = nodes
                    .iter_mut()
                    .find(|n| n["id"] == consumer.id)
                    .ok_or(CoreError::Refused("outcome_invalidation_replan_required"))?;
                let deps = current["dependencies"]
                    .as_array_mut()
                    .ok_or(CoreError::Refused("invalid_dependencies"))?;
                deps.push(json!(id));
                if db.execute(
                    "UPDATE runtime_nodes SET dependencies_json=? WHERE task_id=? AND revision=?
                    AND node_id=? AND status='pending' AND assignment_ref IS NULL",
                    (
                        current["dependencies"].to_string(),
                        task,
                        revision,
                        &consumer.id,
                    ),
                )? != 1
                {
                    return refuse("active_plan_graph_mismatch");
                }
                let changed = changes["changed"].as_array_mut().unwrap();
                if !changed.contains(&current["id"])
                    && !changes["added"]
                        .as_array()
                        .unwrap()
                        .contains(&current["id"])
                {
                    changes["changed"]
                        .as_array_mut()
                        .unwrap()
                        .push(current["id"].clone());
                }
            }
            nodes.push(work);
            changes["added"].as_array_mut().unwrap().push(json!(id));
            plan::validate(&plan::steerable_plan(next)?)?;
            plan::validate_amended_graph(db, task, revision, None)?;
            followup = Some(id);
        }
        event_tx(
            db,
            task,
            "OUTCOME_EVIDENCE_INVALIDATED",
            json!({
                "revision":revision,"followup_node":followup,
                "outcome":outcome,"node":spec.node,"execution_event":prior.as_ref().map(|(id,_)|id),
                "previous_assignment":prior.as_ref().map(|(_,event)|&event["assignment_ref"]),
                "previous_report":prior.as_ref().map(|(_,event)|&event["result"]["report_ref"]),
                "source_request":source,"source_event":source_event,"reason":reason,
            }),
        )?;
    }
    Ok(())
}

/// Latest owner input that could change the current authorization.
pub fn owner_context(db: &Connection, task: &str) -> CoreResult<Option<(i64, String)>> {
    Ok(db.query_row(
        "SELECT e.id,CASE WHEN e.type='USER_STEERING' THEN json_extract(e.payload_json,'$.text')
                         WHEN e.type='TASK_CREATED' THEN t.goal ELSE '' END
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=? AND e.actor='runtime' AND e.type IN ('TASK_CREATED','TASK_REOPENED','USER_STEERING')
         AND (e.type!='USER_STEERING' OR json_type(e.payload_json,'$.text')='text')
         ORDER BY e.id DESC LIMIT 1", [task], |r| Ok((r.get(0)?,r.get(1)?)),
    ).optional()?)
}

pub fn owner_directive(db: &Connection, task: &str, issue: u64) -> CoreResult<Option<i64>> {
    Ok(owner_context(db, task)?.and_then(|(id, text)| {
        let clause = text
            .trim()
            .trim_end_matches(['.', '!'])
            .trim()
            .to_lowercase();
        (matches!(
            clause.as_str(),
            "закрой уже исправленные issues"
                | "закрой исправленные issues"
                | "закрой уже исправленные issue"
                | "close the fixed issues"
                | "close the already fixed issues"
                | "close the issues as they pass verification"
                | "close the already fixed issues as they pass verification"
        ) || exact_issue_directive(&clause, issue))
        .then_some(id)
    }))
}

fn owner_blocks_issue(db: &Connection, task: &str, issue: u64) -> CoreResult<bool> {
    Ok(owner_context(db, task)?.is_some_and(|(_, text)| {
        let clause = text
            .trim()
            .trim_end_matches(['.', '!'])
            .trim()
            .to_lowercase();
        let revoked = ["не закрывай ", "do not close ", "don't close "]
            .into_iter()
            .find_map(|prefix| clause.strip_prefix(prefix));
        revoked.is_some_and(|remainder| {
            matches!(
                remainder,
                "issues"
                    | "эти issues"
                    | "any issues"
                    | "the issues"
                    | "the fixed issues"
                    | "исправленные issues"
                    | "уже исправленные issues"
            ) || exact_issue_directive(&format!("close {remainder}"), issue)
        })
    }))
}

/// A direct instruction or a one-shot approval for the exact target and binding.
/// A model cannot create the owner approval event.
pub fn authorization(
    db: &Connection,
    task: &str,
    spec: &Spec,
    binding: &str,
) -> CoreResult<Option<i64>> {
    if owner_blocks_issue(db, task, spec.issue)? {
        return Ok(None);
    }
    if let Some(id) = owner_directive(db, task, spec.issue)? {
        return Ok(Some(id));
    }
    let Some((context, _)) = owner_context(db, task)? else {
        return Ok(None);
    };
    Ok(db.query_row(
        "SELECT id FROM runtime_events WHERE task_id=?1 AND actor='runtime'
         AND type='OUTCOME_OWNER_CONFIRMED' AND json_extract(payload_json,'$.outcome')=?2
         AND json_extract(payload_json,'$.binding')=?3 AND json_extract(payload_json,'$.source_context')=?4
         AND json_extract(payload_json,'$.repository')=?5 AND json_extract(payload_json,'$.issue')=?6
         ORDER BY id DESC LIMIT 1",
        (task,&spec.id,binding,context,&spec.repository,spec.issue as i64), |r| r.get(0),
    ).optional()?)
}

fn exact_issue_directive(text: &str, issue: u64) -> bool {
    let Some(rest) = [
        "закрой уже исправленные ",
        "закрой исправленные ",
        "закрой ",
        "close the already fixed issues ",
        "close the fixed issues ",
        "close issues ",
        "close ",
    ]
    .into_iter()
    .find_map(|prefix| text.strip_prefix(prefix)) else {
        return false;
    };
    let ids = rest
        .split(',')
        .map(|item| {
            let n = item.trim().strip_prefix('#')?;
            n.bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| n.parse::<u64>().ok())
                .flatten()
        })
        .collect::<Option<Vec<_>>>();
    ids.is_some_and(|ids| ids.len() <= 32 && ids.contains(&issue))
}

pub fn github_repository(remote: &str) -> Option<String> {
    let path = [
        "https://github.com/",
        "ssh://git@github.com/",
        "git@github.com:",
    ]
    .into_iter()
    .find_map(|prefix| remote.trim().strip_prefix(prefix))?;
    let path = path.strip_suffix(".git").unwrap_or(path);
    valid_repository(path).then(|| path.to_ascii_lowercase())
}

/// Check source authority again just before the supervisor can release a payload.
pub fn launch_current(
    db: &Connection,
    task: &str,
    channel: &str,
    key: &str,
    argv: &Value,
) -> CoreResult<Option<(Spec, String)>> {
    let request: String = db.query_row(
        "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
         AND operation='outside_command'",
        (task, channel, key),
        |r| r.get(0),
    )?;
    let request: Value = serde_json::from_str(&request)?;
    let directive = &request["ready_action"];
    for spec in specs(db, task)? {
        if directive["outcome"] != spec.id {
            continue;
        }
        let Some(binding) = directive["binding"].as_str() else {
            continue;
        };
        let source = authorization(db, task, &spec, binding)?;
        if source.is_none() || directive["source"].as_i64() != source {
            continue;
        }
        if argv == &json!(spec.view_argv()) {
            return Ok(None);
        }
        if argv != &json!(spec.close_argv()) {
            continue;
        }
        let Some((authorized, action)) = latest_action(db, task, &spec.id)? else {
            continue;
        };
        if action["request_key"] != key
            || action["channel_id"] != channel
            || action["owner_decision_event"].as_i64() != source
            || action["evidence"]["spec"] != json!(spec)
        {
            continue;
        }
        let changed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>?
             AND type='OUTCOME_EVIDENCE_INVALIDATED' AND json_extract(payload_json,'$.outcome')=?)",
            (task, authorized, &spec.id),
            |r| r.get(0),
        )?;
        if !changed
            && execution(db, task, &spec)?.map(|(id, _)| id)
                == action["evidence"]["execution_event"].as_i64()
        {
            return Ok(action["binding"]
                .as_str()
                .map(|binding| (spec, binding.to_owned())));
        }
    }
    refuse("outcome_owner_authorization_required")
}

pub fn awaiting_provider(db: &Connection, task: &str, spec: &Spec) -> CoreResult<bool> {
    if provider_in_flight(db, task, Some(&spec.id))? || owner_blocks_issue(db, task, spec.issue)? {
        return Ok(false);
    }
    let Some((source, _)) = owner_context(db, task)? else {
        return Ok(false);
    };
    let Some((execution_event, _)) = execution(db, task, spec)? else {
        return Ok(false);
    };
    let review: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
            AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id=? AND e.actor='runtime' AND e.type='WORKER_COMPLETED'
            AND n.stage='outcome_review' AND n.status='completed'
            AND json_extract(n.result_json,'$.verdict')='APPROVE')",
        [task],
        |r| r.get(0),
    )?;
    let failed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
           AND type='OUTCOME_PROVIDER_ERROR' AND json_extract(payload_json,'$.outcome')=?2
           AND json_extract(payload_json,'$.execution_event')=?3 AND json_extract(payload_json,'$.source_event')=?4)",
        (task,&spec.id,execution_event,source), |r| r.get(0))?;
    if !review || failed {
        return Ok(false);
    }
    let prior = latest_action(db, task, &spec.id)?;
    Ok(!prior.is_some_and(|(_, action)| {
        (action["provider_state"] == "OPEN"
            && action["mutation_attempted"] == true
            && action["source_context"]
                .as_i64()
                .is_some_and(|previous| previous >= source))
            || (action["provider_state"] == "CLOSED"
                && action["execution_event"] == execution_event)
    }))
}

/// The owner can leave an outcome explicitly unfinished. Every claim of
/// delivery, including an answer after steering, still needs provider evidence.
pub(super) fn require_provider_confirmation(
    db: &Connection,
    task: &str,
    owner_closed_outcomes: &[Value],
) -> CoreResult<()> {
    let mut gaps = Vec::new();
    for spec in specs(db, task)? {
        let mut matching = owner_closed_outcomes
            .iter()
            .filter(|outcome| outcome["id"] == spec.id);
        if matching
            .next()
            .is_some_and(|outcome| outcome["status"] == "not_done")
            && matching.next().is_none()
        {
            continue;
        }
        let current = execution(db, task, &spec)?.map(|(id, _)| id);
        let latest = latest_action(db, task, &spec.id)?;
        let confirmed = latest.as_ref().is_some_and(|(_, action)| {
            action["provider_state"] == "CLOSED"
                && action["repository"] == spec.repository
                && action["issue"] == spec.issue
                && current.is_some_and(|event| action["execution_event"] == event)
        });
        if !confirmed {
            gaps.push(json!({
                "id":spec.id,"node":spec.node,"execution_event":current,
                "last_provider_event":latest.as_ref().map(|(event, _)| event),
                "last_provider_state":latest.as_ref().map(|(_, action)| &action["provider_state"]),
                "required":"current_provider_confirmation"
            }));
        }
    }
    if gaps.is_empty() {
        return Ok(());
    }
    Err(CoreError::CompletionGap {
        code: "outcome_provider_unconfirmed",
        detail: json!({"outcome_gaps":gaps}),
    })
}

pub fn provider_in_flight(db: &Connection, task: &str, outcome: Option<&str>) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN trusted_channels c
           ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='OUTCOME_PROVIDER_STARTED'
           AND c.role='outcome-provider' AND c.revoked_at IS NULL
           AND (?2 IS NULL OR json_extract(e.payload_json,'$.outcome')=?2))",
        (task, outcome),
        |r| r.get(0),
    )?)
}

pub(crate) fn retained_summary(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let mut result = Vec::new();
    for spec in specs(db, task)? {
        let action = latest_action(db,task,&spec.id)?.map(|(id,action)| json!({
            "event":id,"provider_state":action["provider_state"],"execution_event":action["execution_event"],
            "receipt":action["read_receipt"],"request_pending":action["request_key"].is_string(),
        }));
        let issue: Option<(String, String)> = db
            .query_row(
                "SELECT type,payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
             AND type IN ('OUTCOME_EVIDENCE_INVALIDATED','OUTCOME_PROVIDER_ERROR')
             AND json_extract(payload_json,'$.outcome')=? ORDER BY id DESC LIMIT 1",
                (task, &spec.id),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let detail = issue
            .map(|(kind, raw)| -> CoreResult<_> {
                let item: Value = serde_json::from_str(&raw)?;
                Ok(
                    json!({"event":kind,"reason":item["reason"],"source_event":item["source_event"],
                "code":item["code"],"execution_event":item["execution_event"]}),
                )
            })
            .transpose()?;
        result.push(
            json!({"outcome":spec.id,"repository":spec.repository,"issue":spec.issue,
            "action":action,"latest_issue":detail}),
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_issue_authority_and_provider_target() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_tasks(task_id TEXT, goal TEXT);
          CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, actor TEXT, task_id TEXT, type TEXT, payload_json TEXT);
          INSERT INTO runtime_tasks VALUES('t','Закрой уже исправленные issues.');
          INSERT INTO runtime_events VALUES(1,'runtime','t','TASK_CREATED','{}');").unwrap();
        assert_eq!(owner_directive(&db, "t", 7).unwrap(), Some(1));
        let steer = |id, text| {
            db.execute(
                "INSERT INTO runtime_events VALUES(?,'runtime','t','USER_STEERING',?)",
                (id, json!({"text":text}).to_string()),
            )
            .unwrap()
        };
        steer(2, "Close issues #7, #9");
        assert_eq!(owner_directive(&db, "t", 7).unwrap(), Some(2));
        assert_eq!(owner_directive(&db, "t", 8).unwrap(), None);
        steer(3, "Don't say ‘close issues #7, #9’.");
        assert_eq!(owner_directive(&db, "t", 7).unwrap(), None);
        let spec = Spec {
            id: "x".into(),
            node: "repair".into(),
            repository: "a/b".into(),
            issue: 7,
            checks: vec![],
        };
        assert_eq!(
            github_repository("git@github.com:A/B.git"),
            Some("a/b".into())
        );
        assert_eq!(github_repository("https://example.test/a/b"), None);
        assert_eq!(
            provider_state(
                &spec,
                r#"{"number":7,"state":"CLOSED","url":"https://github.com/A/B/issues/7"}"#
            ),
            Some("CLOSED")
        );
        assert_eq!(
            provider_state(
                &spec,
                r#"{"number":7,"state":"CLOSED","url":"https://github.com/A/B/pull/7"}"#
            ),
            None
        );
        assert_eq!(
            provider_state(
                &spec,
                r#"{"number":7,"state":"CLOSED","url":"https://github.com/C/B/issues/7"}"#
            ),
            None
        );
    }

    #[test]
    fn plan_requires_an_independent_producer_and_a_meaningful_owned_check() {
        let valid = json!({
            "outcomes":[{"id":"one","ready_action":{"repository":"org/repo","issue":7}}],
            "tasks":[{"id":"repair","delivers":["one"]}],
            "verification_outcomes_by_command":[{"argv":["cargo","test","--","regression"],"outcomes":["one"]}]
        });
        validate_plan(&valid).unwrap();
        let mut no_check = valid.clone();
        no_check["verification_outcomes_by_command"][0]["argv"] = json!(["true"]);
        assert!(validate_plan(&no_check).is_err());
        let mut duplicate_target = valid;
        duplicate_target["outcomes"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "id":"two","ready_action":{"repository":"ORG/REPO","issue":7}
            }));
        assert!(validate_plan(&duplicate_target).is_err());
    }
}
