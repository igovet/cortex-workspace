use super::*;

/// A failed worker may identify work that belongs to another role.  This is a
/// localized handoff, rather than a failure of the whole graph.  Keep the
/// failed node and its dependents held, while allowing independent ready nodes
/// to be claimed by the scheduler during the coordinator turn.
pub fn has_local_handoff_failure(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(local_failed(db, task)?.is_some())
}

fn local_failed(db: &Connection, task: &str) -> CoreResult<Option<Failed>> {
    let parked = parked(db, task)?;
    let mut first = None;
    for failed in failed_nodes(db, task)? {
        if parked.iter().any(|(node, _, _)| node == &failed.node) {
            continue;
        }
        let classification = classified(db, task, &failed.assignment)?;
        if !matches!(
            classification.as_ref().and_then(|c| c["rule"].as_str()),
            Some("blocker_other_role_work" | "access_requires_diagnosis")
        ) && !classification
            .as_ref()
            .is_some_and(|c| c["class"] == EXTERNAL_OUTAGE && c["coordinator_required"] == true)
        {
            return Ok(None);
        }
        let spent: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_tasks t USING(task_id)
             WHERE e.task_id=? AND json_extract(e.payload_json,'$.revision')=t.revision
             AND json_extract(e.payload_json,'$.node')=? AND
             ((type='ASSIGNMENT_RETRIED' AND json_extract(e.payload_json,'$.handoff')=1)
               OR (type='HANDOFF_COORDINATOR_FALLBACK' AND json_extract(e.payload_json,'$.assignment_ref')=?)))",
            (task, &failed.node, &failed.assignment), |r| r.get(0))?;
        if spent {
            return Ok(None);
        }
        if first.is_none() {
            first = Some(failed);
        }
    }
    Ok(first)
}

/// Move the coordinator to a handoff turn while retaining independent pending
/// nodes. This is intentionally separate from `return_to_coordinator_tx`, whose
/// normal recovery semantics cancel every live assignment.
pub fn return_handoff_to_coordinator_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(false);
    }
    let Some(candidate) = local_failed(db, task)? else {
        return Ok(false);
    };
    let failed = db.query_row(
        "SELECT n.node_id,n.assignment_ref,n.role,n.objective,n.scope_json,n.result_json FROM runtime_nodes n
         WHERE n.task_id=? AND n.revision=? AND n.status='failed' AND n.node_id=? AND n.assignment_ref=? AND n.stage='execution'",
        (task, revision, &candidate.node, &candidate.assignment),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?)),
    )?;
    let already: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='HANDOFF_COORDINATOR_REQUIRED'
         AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?
         AND json_extract(payload_json,'$.assignment_ref')=?)",
        (task, revision, &failed.0, &failed.1), |r| r.get(0))?;
    if already {
        return Ok(false);
    }
    let scope_value: Value =
        serde_json::from_str(&failed.4).map_err(|_| CoreError::Refused("handoff_scope_invalid"))?;
    let result_value = failed
        .5
        .as_deref()
        .map(|raw| serde_json::from_str::<Value>(raw))
        .transpose()?
        .unwrap_or(Value::Null);
    let mut blocker = result_value.get("blocker").cloned().unwrap_or(Value::Null);
    if blocker.is_null() {
        let refused = crate::deliverables::unresolved_ownership_refusal(db, task, &failed.1)?;
        if !refused.is_empty() {
            blocker = crate::deliverables::ownership_blocker(&refused);
        }
    }
    event_tx(
        db,
        task,
        "HANDOFF_COORDINATOR_REQUIRED",
        json!({
            "reason":"worker_handoff", "revision":revision, "node": failed.0,
            "assignment_ref": failed.1, "channel_role":"coordinator", "role":failed.2,
            "objective":failed.3, "scope":scope_value,
            "blocker":blocker, "classification":classified(db, task, &failed.1)?
        }),
    )?;
    Ok(true)
}

/// Durable coordinator handoff trigger. Host session admission must bind the
/// coordinator channel to this exact node and assignment before exposing the
/// handoff tool.
#[derive(Debug, Clone)]
pub struct HandoffTrigger {
    pub revision: i64,
    pub node: String,
    pub assignment: String,
    pub role: String,
    pub objective: String,
    pub scope: Value,
    pub blocker: Value,
    pub classification: Value,
    pub read_only: bool,
}

pub fn handoff_trigger(db: &Connection, task: &str) -> CoreResult<Option<HandoffTrigger>> {
    db.query_row(
        "SELECT json_extract(e.payload_json,'$.revision'),json_extract(e.payload_json,'$.node'),
                json_extract(e.payload_json,'$.assignment_ref'),json_extract(e.payload_json,'$.role'),
                json_extract(e.payload_json,'$.objective'),json_extract(e.payload_json,'$.scope'),
                json_extract(e.payload_json,'$.blocker'),json_extract(e.payload_json,'$.classification')
         FROM runtime_events e JOIN runtime_tasks t ON t.task_id=e.task_id
         JOIN runtime_nodes n ON n.task_id=e.task_id AND n.node_id=json_extract(e.payload_json,'$.node')
           AND n.revision=json_extract(e.payload_json,'$.revision')
         WHERE e.task_id=? AND e.type='HANDOFF_COORDINATOR_REQUIRED' AND t.state='EXECUTING'
           AND n.revision=t.revision AND n.stage='execution' AND n.status='failed'
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
           AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=t.task_id
             AND x.type='HANDOFF_COORDINATOR_FALLBACK' AND json_extract(x.payload_json,'$.revision')=t.revision
             AND json_extract(x.payload_json,'$.node')=n.node_id AND json_extract(x.payload_json,'$.assignment_ref')=n.assignment_ref)
         ORDER BY e.id DESC LIMIT 1",
        [task],
        |r| {
            let revision: i64 = r.get(0)?;
            Ok((revision, r.get::<_, String>(1)?, r.get(2)?, r.get::<_, String>(3)?, r.get(4)?, r.get::<_, String>(5)?, r.get::<_, Option<String>>(6)?, r.get::<_, Option<String>>(7)?))
        },
    ).optional()?.map(|(revision, node, assignment, role, objective, scope, blocker, classification)| {
        let read_only = crate::scheduler::policy::node_read_only(db, task, revision, &node, &role, "execution")?;
        Ok(HandoffTrigger { revision, node, assignment, role, objective, read_only, scope: serde_json::from_str(&scope)?,
            blocker: blocker.as_deref().map(serde_json::from_str).transpose()?.unwrap_or(Value::Null),
            classification: classification.as_deref().map(serde_json::from_str).transpose()?.unwrap_or(Value::Null) })
    }).transpose()
}

pub fn handoff_effects_settled(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    let occupied: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capacity_reservations
         WHERE task_id=? AND assignment_ref=? AND state!='released')",
        (task, assignment),
        |r| r.get(0),
    )?;
    Ok(!occupied && !crate::lifecycle::effects::claim_blocked(db, task, assignment, None)?)
}

/// Finish an unavailable or interrupted turn without replaying it. Only an
/// outstanding outage diagnosis can fall back to a scheduled recheck.
pub fn fallback_handoff_tx(
    db: &Transaction<'_>,
    task: &str,
    expected: &HandoffTrigger,
    reason: &str,
    failure: Option<&str>,
) -> CoreResult<()> {
    let Some(trigger) = handoff_trigger(db, task)?.filter(|t| {
        t.revision == expected.revision
            && t.node == expected.node
            && t.assignment == expected.assignment
    }) else {
        return Ok(());
    };
    let obstacle = if trigger.classification["class"] == EXTERNAL_OUTAGE {
        Some(park_outage_tx(db, task, &trigger)?)
    } else {
        None
    };
    event_tx(
        db,
        task,
        "HANDOFF_COORDINATOR_FALLBACK",
        json!({
            "reason":reason,"failure":failure,"revision":trigger.revision,
            "node":trigger.node,"assignment_ref":trigger.assignment,"obstacle":obstacle
        }),
    )?;
    Ok(())
}

fn park_outage_tx(
    db: &Transaction<'_>,
    task: &str,
    trigger: &HandoffTrigger,
) -> CoreResult<String> {
    // Re-read runtime evidence. A coordinator cannot supply a probe destination.
    let found = classify(&node_signals(db, task, &trigger.assignment)?);
    let source = &trigger.classification;
    if source["class"] != EXTERNAL_OUTAGE
        || source["coordinator_required"] != true
        || found.class != EXTERNAL_OUTAGE
        || source["rule"] != found.rule
        || source["host"].as_str() != found.host.as_deref()
    {
        return refuse("handoff_outage_evidence_required");
    }
    let obstacle = open_obstacle_tx(db, task, &found, Some(&trigger.node), trigger.revision)?
        .ok_or(CoreError::Refused("handoff_not_current"))?;
    let mut classification = found.to_json();
    classification["node"] = json!(trigger.node);
    classification["revision"] = json!(trigger.revision);
    classification["assignment_ref"] = json!(trigger.assignment);
    classification["obstacle"] = json!(obstacle);
    event_tx(db, task, "FAILURE_CLASSIFIED", classification)?;
    Ok(obstacle)
}

fn contains_scope(allowed: &str, requested: &str) -> bool {
    let allowed = crate::scheduler::policy::canonical(allowed);
    if matches!(allowed.as_str(), "." | "**" | "**/*") || requested == allowed {
        return true;
    }
    let base = allowed.strip_suffix("/**").unwrap_or(&allowed);
    !base.contains(['*', '?', '['])
        && requested
            .strip_prefix(base)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::contains_scope;

    #[test]
    fn handoff_scope_preserves_global_but_not_single_level_wildcards() {
        assert!(contains_scope("**/*", "root.rs"));
        assert!(contains_scope("**/*", "src/deep/module.rs"));
        assert!(contains_scope("**/*", "src/**"));
        assert!(contains_scope("src/*", "src/*"));
        assert!(!contains_scope("src/*", "src/deep"));
        assert!(!contains_scope("src/*", "src/deep/module.rs"));
    }
}

/// Apply one coordinator-approved role handoff to the failed node at the same
/// plan revision. The request ledger makes retries idempotent and the exact
/// failed assignment prevents replaying a replaced or unknown attempt.
pub fn coordinator_handoff_retry_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    arguments: &Value,
) -> CoreResult<Value> {
    super::super::request_tx(db, task, channel, key, "handoff_retry", arguments, || {
        let node = arguments["node"].as_str().unwrap_or_default();
        let previous = arguments["previous_assignment"]
            .as_str()
            .unwrap_or_default();
        let requested_role = arguments["role"].as_str().unwrap_or_default();
        let objective = arguments["objective"].as_str().unwrap_or_default().trim();
        let replan_reason = arguments["replan_reason"].as_str().map(str::trim);
        let owner_action_reason = arguments["owner_action_reason"].as_str().map(str::trim);
        let wait_reason = arguments["wait_reason"].as_str().map(str::trim);
        let scope = arguments["scope"]
            .as_array()
            .ok_or(CoreError::Refused("handoff_scope_required"))?;
        if node.is_empty()
            || previous.is_empty()
            || objective.is_empty()
            || scope.is_empty()
            || (owner_action_reason.is_some() && wait_reason.is_some())
            || owner_action_reason.or(wait_reason).is_some_and(|reason| {
                reason.is_empty()
                    || reason.chars().count() > 1000
                    || replan_reason.is_some()
                    || !requested_role.is_empty()
            })
            || (owner_action_reason.is_none()
                && wait_reason.is_none()
                && replan_reason.map_or(requested_role.is_empty(), |reason| {
                    reason.is_empty() || reason.chars().count() > 1000 || !requested_role.is_empty()
                }))
        {
            return refuse("handoff_proposal_invalid");
        }
        let (state, revision, current_role, current_scope, previous_report): (String, i64, String, String, Option<String>) = db.query_row(
            "SELECT t.state,n.revision,n.role,n.scope_json,json_extract(n.result_json,'$.report_ref') FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=? AND n.node_id=? AND n.stage='execution' AND n.status='failed' AND n.assignment_ref=? AND n.revision=t.revision",
            (task, node, previous), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        ).optional()?.ok_or(CoreError::Refused("handoff_not_current"))?;
        if state != "EXECUTING" {
            return refuse("handoff_not_current");
        }
        let admitted: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e
             JOIN trusted_channels c ON c.channel_id=json_extract(e.payload_json,'$.channel_id') AND c.task_id=e.task_id
             JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
             WHERE e.task_id=? AND e.type='HANDOFF_COORDINATOR_STARTED'
               AND json_extract(e.payload_json,'$.revision')=? AND json_extract(e.payload_json,'$.node')=?
               AND json_extract(e.payload_json,'$.assignment_ref')=? AND c.channel_id=?
               AND c.role='coordinator' AND c.revoked_at IS NULL)",
            (task, revision, node, previous, channel), |r| r.get(0))?;
        let Some(trigger) = handoff_trigger(db, task)?
            .filter(|t| admitted && t.node == node && t.assignment == previous)
        else {
            return refuse("handoff_not_admitted");
        };
        let repeated: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED'
             AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?
             AND json_extract(payload_json,'$.handoff')=1)",
            (task, revision, node), |r| r.get(0))?;
        if repeated {
            return refuse("handoff_already_retried");
        }
        let current: Vec<String> = serde_json::from_str(&current_scope)
            .map_err(|_| CoreError::Refused("handoff_scope_invalid"))?;
        let mut requested = Vec::with_capacity(scope.len());
        for value in scope {
            let path = value
                .as_str()
                .filter(|p| !p.is_empty() && p.chars().count() <= 512)
                .ok_or(CoreError::Refused("handoff_scope_invalid"))?;
            if path.starts_with('/')
                || path.contains(['\\', '\0'])
                || path.split('/').any(|p| p == "..")
            {
                return refuse("handoff_scope_invalid");
            }
            requested.push(crate::scheduler::policy::canonical(path));
        }
        if !handoff_effects_settled(db, task, previous)? {
            return refuse("handoff_effect_unsettled");
        }
        let outage = trigger.classification["class"] == EXTERNAL_OUTAGE;
        if let Some(reason) = wait_reason {
            let obstacle = park_outage_tx(db, task, &trigger)?;
            event_tx(
                db,
                task,
                "HANDOFF_COORDINATOR_FALLBACK",
                json!({
                    "reason":"outage_confirmed","detail":reason,"revision":revision,"node":node,
                    "assignment_ref":previous,"channel_id":channel,"obstacle":obstacle
                }),
            )?;
            return Ok(
                json!({"node":node,"revision":revision,"status":"waiting_external","handoff":false,"obstacle":obstacle}),
            );
        }
        if let Some(reason) = owner_action_reason {
            if trigger.classification["rule"] != "access_requires_diagnosis" {
                return refuse("handoff_access_evidence_required");
            }
            let service = trigger.classification["service"]
                .as_str()
                .filter(|s| access_service_ok(s) && *s != "unknown")
                .ok_or(CoreError::Refused("handoff_access_evidence_required"))?;
            let mut found = Classification::new(
                ACCESS,
                "access_coordinator_confirmed",
                clip(reason, DETAIL_CHARS),
            );
            found.service = Some(service.to_owned());
            let obstacle = open_obstacle_tx(db, task, &found, Some(node), revision)?;
            let mut classification = found.to_json();
            classification.as_object_mut().unwrap().extend(
                json!({
                    "node":node,"revision":revision,"assignment_ref":previous,"obstacle":obstacle,
                    "channel_id":channel,"diagnosis":reason
                })
                .as_object()
                .unwrap()
                .clone(),
            );
            event_tx(db, task, "FAILURE_CLASSIFIED", classification)?;
            event_tx(
                db,
                task,
                "HANDOFF_COORDINATOR_FALLBACK",
                json!({
                    "reason":"access_confirmed","revision":revision,"node":node,
                    "assignment_ref":previous,"channel_id":channel,"obstacle":obstacle
                }),
            )?;
            return Ok(
                json!({"node":node,"revision":revision,"status":"waiting_access","handoff":false,"obstacle":obstacle}),
            );
        }
        if (outage || trigger.classification["rule"] == "access_requires_diagnosis")
            && objective == trigger.objective.trim()
        {
            return refuse("handoff_approach_unchanged");
        }
        let mut conflicts = crate::deliverables::conflicting_outputs(db, task, previous)?;
        if !conflicts.is_empty() {
            let owned = crate::deliverables::assigned_outputs(db, task, revision, node)?
                .unwrap_or_default();
            conflicts.retain(|output| !owned.contains(output));
            if !conflicts.is_empty() {
                event_tx(
                    db,
                    task,
                    "HANDOFF_COORDINATOR_FALLBACK",
                    json!({
                        "reason":"deliverable_output_requires_producer","outputs":conflicts,
                        "revision":revision,"node":node,"assignment_ref":previous,"channel_id":channel,
                        "previous_report":previous_report,"blocker":trigger.blocker
                    }),
                )?;
                return Ok(
                    json!({"node":node,"revision":revision,"status":"coordinator_recovery","handoff":false,
                    "reason":"deliverable_output_requires_producer","required_outputs":conflicts}),
                );
            }
        }
        let outside_scope = requested
            .iter()
            .any(|path| !current.iter().any(|allowed| contains_scope(allowed, path)));
        if let Some(detail) = replan_reason {
            if !outside_scope
                && !outage
                && !trigger.read_only
                && trigger.classification["rule"] != "access_requires_diagnosis"
            {
                return refuse("handoff_replan_scope_unchanged");
            }
            event_tx(
                db,
                task,
                "HANDOFF_COORDINATOR_FALLBACK",
                json!({
                    "reason":"repair_requires_different_write_scope","detail":detail,
                    "revision":revision,"node":node,"assignment_ref":previous,"channel_id":channel,
                    "previous_report":previous_report,"objective":objective,"needed_scope":requested,
                    "current_scope":current,"read_only":trigger.read_only,"blocker":trigger.blocker
                }),
            )?;
            return Ok(
                json!({"node":node,"revision":revision,"status":"coordinator_recovery","handoff":false}),
            );
        }
        if outside_scope {
            return refuse("handoff_scope_outside_assignment");
        }
        let role = crate::lifecycle::plan::role(requested_role)?;
        if !crate::lifecycle::plan::PLANNABLE_ROLES
            .contains(&role.strip_prefix("worker-").unwrap_or(&role))
        {
            return refuse("handoff_role_not_plannable");
        }
        let current_role_name = current_role
            .strip_prefix("worker-")
            .unwrap_or(&current_role);
        let replacement_role = role.strip_prefix("worker-").unwrap_or(&role);
        if current_role_name == replacement_role
            && objective == trigger.objective.trim()
            && requested.iter().collect::<std::collections::BTreeSet<_>>()
                == current.iter().collect()
        {
            return refuse("handoff_approach_unchanged");
        }
        // Planned nodes update their accepted-plan entry. Review repairs are
        // already represented by their execution row and recorded provenance.
        let raw_plan: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        let mut plan: Value = serde_json::from_str(&raw_plan)
            .map_err(|_| CoreError::Refused("handoff_plan_invalid"))?;
        let plan_node = plan["tasks"]
            .as_array_mut()
            .and_then(|tasks| tasks.iter_mut().find(|item| item["id"] == node));
        let planned = plan_node.is_some();
        let replacement_read_only = crate::scheduler::policy::read_only(&role, "execution");
        let proposal = json!({"id":node,"role":role,"objective":objective,"scope":requested,
            "read_only":trigger.read_only || replacement_read_only});
        super::super::worker_retry::require_changed_route(db, task, [&proposal])?;
        if let Some(plan_node) = plan_node {
            if crate::scheduler::policy::plan_node_read_only(plan_node) || trigger.read_only {
                plan_node["read_only"] = json!(true);
            }
            plan_node["role"] = json!(role);
            plan_node["objective"] = json!(objective);
            plan_node["scope"] = json!(requested);
            crate::lifecycle::plan::validate_worker_access(plan_node, false)?;
        } else {
            let created_by_review: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.fixes') f
                 WHERE e.task_id=? AND e.type='REVIEW_CHANGES_REQUESTED'
                 AND json_extract(e.payload_json,'$.revision')=? AND f.value=?)",
                (task, revision, node), |r| r.get(0),
            )?;
            if !created_by_review {
                return refuse("handoff_plan_node_missing");
            }
            if trigger.read_only && !replacement_read_only {
                return refuse("handoff_read_only");
            }
        }
        if !trigger.read_only && !replacement_read_only {
            if super::super::sprint_planning::enabled(db, task)? {
                return refuse("read_only_task_writer_refused");
            }
            let denials = super::super::steering::denials(db, task)?;
            if denials.iter().any(|p| {
                requested
                    .iter()
                    .any(|s| crate::scheduler::policy::overlaps(s, p))
            }) {
                return refuse("write_denied");
            }
        }
        if planned {
            super::super::sprint_planning::require_read_only_plan(db, task, &plan)?;
        }
        let changed = db.execute(
            "UPDATE runtime_nodes SET role=?,objective=?,scope_json=?,status='pending',assignment_ref=NULL,result_json=NULL
             WHERE task_id=? AND revision=? AND node_id=? AND status='failed' AND assignment_ref=?",
            (&role, &objective, serde_json::to_string(&requested)?, task, revision, node, previous),
        )?;
        if changed != 1 {
            return refuse("handoff_not_current");
        }
        if planned {
            let plan_json = plan.to_string();
            db.execute(
                "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
                (&plan_json, task),
            )?;
            let strategy = crate::strategy::select_plan(db, task, &plan)?;
            let mut amendment = json!({
                "revision":revision, "plan":plan, "strategy":strategy, "source":"worker_handoff",
                "source_request":key, "nodes":{"changed":[node]}, "plan_digest":crate::digest(plan_json.as_bytes())
            });
            if plan.get("verification_requires_outcomes").is_some()
                || super::super::plan::outcome_order_contract(db, task, revision)? == Some(true)
            {
                amendment["outcome_order_contract"] = json!(1);
            }
            event_tx(db, task, "PLAN_AMENDED", amendment)?;
        }
        let retry: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=?",
            (task, node, revision), |r| r.get(0))?;
        event_tx(
            db,
            task,
            "ASSIGNMENT_RETRIED",
            json!({
                "node":node,"revision":revision,"retry":retry+1,"previous_assignment":previous,
                "previous_report":previous_report,"failure_class":if outage {EXTERNAL_OUTAGE} else if trigger.classification["rule"] == "access_requires_diagnosis" {"missing_access"} else {"other_role_work"},
                "obstacle_retry":outage || trigger.classification["rule"] == "access_requires_diagnosis","handoff":true,"channel_id":channel,
                "from_role":current_role,"role":role,"objective":objective,"scope":requested
            }),
        )?;
        Ok(json!({"node":node,"revision":revision,"status":"pending","handoff":true}))
    })
}
