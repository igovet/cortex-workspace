//! A coordinator may replace the interrupted reviewer on the original plan.
//! Bind its choice to the retired process, reviewed checkout and completed work.
use super::*;
use crate::lifecycle::{completion::EvidenceSnapshot, loop_guard, steering};

fn input_event(db: &Connection, task: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
         AND type IN ('OWNER_TASK_PAUSED','OWNER_TASK_RESUMED','USER_STEERING','USER_ANSWER_RECEIVED',
             'WORKER_USER_ANSWER_RECEIVED','PLAN_AMENDED','PLAN_ACCEPTED','TASK_REOPENED')",
        [task], |r| r.get(0),
    )?)
}

fn packet(db: &Connection, task: &str, failure: &Value) -> CoreResult<Option<Value>> {
    let (Some(assignment), Some(attempt), Some(node), Some(revision)) = (
        failure["assignment_ref"].as_str(),
        failure["attempt_id"].as_str(),
        failure["node"].as_str(),
        failure["revision"].as_i64(),
    ) else {
        return Ok(None);
    };
    let class = failure["failure_class"].as_str().unwrap_or_default();
    let interrupted = match class {
        "owner_paused" => {
            failure["ending"]["origin"] == "owner" && failure["ending"]["owner_paused"] == true
        }
        "runtime_restart" => matches!(
            failure["cause"].as_str(),
            Some("service_restarted" | "native_service_stopped" | "native_task_interrupted")
        ),
        _ => false,
    };
    if !interrupted
        || !steering::pending(db, task)?.is_empty()
        || effects::assess(db, task, Purpose::Replay)? == effects::Verdict::Blocked
    {
        return Ok(None);
    }
    let corrected_ending = if class == "owner_paused" && failure["ending"]["pause_attribution"].is_object() {
        crate::scheduler::retry::interrupted_by_owner(db, task, assignment, attempt)?
            .filter(|proof| proof == &failure["ending"]["pause_attribution"])
            .and_then(|proof| proof["attempt_ended_event"].as_i64())
    } else {
        None
    };
    let started: Option<(i64, String, String)> = db.query_row(
        "SELECT s.id,s.payload_json,t.plan_json FROM runtime_tasks t
         JOIN runtime_nodes n USING(task_id,revision)
         JOIN delegation_provisioning p ON p.task_id=t.task_id AND p.idempotency_key=n.assignment_ref
         JOIN trusted_channels c ON c.task_id=t.task_id AND c.channel_id=p.channel_id
           AND c.assignment_id=n.assignment_ref AND c.attempt_id=p.attempt_id AND c.revoked_at IS NOT NULL
         JOIN capacity_reservations cap ON cap.task_id=t.task_id AND cap.assignment_ref=n.assignment_ref
           AND cap.attempt_id=p.attempt_id AND cap.kind='worker' AND cap.state='released'
           AND (cap.release_observation='process_exited' OR (?6='runtime_restart' AND cap.release_observation='previous_boot'))
         JOIN runtime_events s ON s.task_id=t.task_id AND s.type='REVIEW_STARTED' AND s.actor='runtime'
           AND json_extract(s.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE t.task_id=?1 AND t.revision=?2 AND t.plan_json IS NOT NULL
           AND n.node_id=?3 AND n.stage='review' AND n.role='worker-code-reviewer'
           AND n.status=?7 AND n.result_json IS NULL AND n.assignment_ref=?4
           AND p.attempt_id=?5 AND p.status='terminated'
           AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.actor='runtime'
             AND e.type='ATTEMPT_ENDED' AND e.id>s.id
             AND json_extract(e.payload_json,'$.assignment_ref')=?4 AND json_extract(e.payload_json,'$.attempt')=?5
             AND json_extract(e.payload_json,'$.cause')=?8
             AND (e.id=?9 OR (json_extract(e.payload_json,'$.failure_class')=?6
               AND (?6='runtime_restart' OR (json_extract(e.payload_json,'$.ending.origin')='owner'
                  AND json_extract(e.payload_json,'$.ending.owner_paused')=1)))))
           AND NOT EXISTS(SELECT 1 FROM runtime_nodes other WHERE other.task_id=?1
             AND other.revision=?2 AND other.node_id<>?3 AND (other.status<>'completed' OR other.result_json IS NULL))
           AND NOT EXISTS(SELECT 1 FROM task_events WHERE task_id=?1 AND event_type='worker_result'
             AND superseded=0 AND assignment_ref IN (?4,?5))
           AND NOT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open')
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>s.id
             AND e.type IN ('USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED',
                 'PLAN_AMENDED','PLAN_ACCEPTED','TASK_REOPENED'))
         ORDER BY s.id DESC LIMIT 1",
        (task,revision,node,assignment,attempt,class, if failure["parked_by_runtime"] == true {"cancelled"} else {"failed"}, failure["cause"].as_str(),corrected_ending), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()?;
    let Some((event, raw, plan)) = started else {
        return Ok(None);
    };
    let start: Value = serde_json::from_str(&raw)?;
    let checkout_digest = start["checkout_digest"]
        .as_str()
        .or_else(|| start["review_checkout"]["canonical_digest"].as_str())
        .or_else(|| {
            (start["binding"] == "checkout")
                .then(|| start["revision_digest"].as_str())
                .flatten()
        });
    // Older shared-checkout packets recorded just the digest of the review's
    // attributed files. A declared scope can grow, so it needs a checkout digest.
    let task_files = checkout_digest.is_none()
        && start["binding_scope"] == "task_files"
        && start["binding"] == "task_files";
    let digest = if task_files {
        start["revision_digest"].as_str()
    } else {
        checkout_digest
    };
    let Some(digest) = digest.filter(|s| s.len() == 64) else {
        return Ok(None);
    };
    let input_event = input_event(db, task)?;
    Ok(Some(
        json!({"assignment_ref":assignment,"attempt_id":attempt,"node":node,"revision":revision,
        "failure_class":class,"parked_by_runtime":failure["parked_by_runtime"] == true,
        "review_started":event,"input_event":input_event,"bound_digest":digest,"task_files":task_files,"ignored_digest":start.get("ignored_digest")
            .or_else(|| start["review_checkout"].get("canonical_ignored_digest")),
        "checkout":start["checkout"],"cwd":start["cwd"],
        "plan_digest":crate::digest(plan.as_bytes())}),
    ))
}

pub(in crate::lifecycle) fn offer_tx(
    db: &Transaction<'_>,
    task: &str,
    failure: &Value,
) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Reviewing
        && !(state == TaskState::Recovering && failure["parked_by_runtime"] == true)
    {
        return Ok(false);
    }
    let Some(packet) = packet(db, task, failure)? else {
        return Ok(false);
    };
    let key = format!("interrupted-review-{}", packet["review_started"]);
    let history = loop_guard::history(db, task, &key, false)?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    technical_question_tx(db, task, revision, failure["failure_class"].as_str().ok_or(CoreError::Refused("automatic_evidence_missing"))?, &history, &[],
        json!({"revision":revision,"strategy_owner":"coordinator","interrupted_review":packet,
            "worker_ending":failure,"available_recovery_strategies":[RESUME_REVIEW,"repair"]}),
        "The independent review was interrupted before its verdict. Choose whether to continue this review on its original plan or revise the remaining work.",
        1, ru)?;
    Ok(true)
}

fn matches_snapshot(
    db: &Connection,
    task: &str,
    expected: &Value,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<bool> {
    let receipt = snapshot.checkout_evidence.as_ref().unwrap_or(&Value::Null);
    let assignment = expected["assignment_ref"]
        .as_str()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let observed = if expected["task_files"] == true {
        let paths = crate::lifecycle::completion::review_bound_files(db, task, assignment)?;
        match paths {
            Some(paths)
                if !paths.is_empty()
                    && paths.iter().all(|p| {
                        snapshot.task_files.get(p).is_some_and(|v| {
                            v == "absent" || v.starts_with("file:") || v.starts_with("link:")
                        })
                    }) =>
            {
                Some(crate::lifecycle::completion::task_files_digest(
                    &paths, snapshot,
                )?)
            }
            _ => None,
        }
    } else {
        snapshot.project_digest.clone()
    };
    if snapshot.incomplete
        || snapshot.metadata_only
        || snapshot.cap_reached
        || observed.as_deref() != expected["bound_digest"].as_str()
        || (expected["ignored_digest"].is_string()
            && snapshot.ignored_digest.as_deref() != expected["ignored_digest"].as_str())
        || ["id", "root", "logical"]
            .iter()
            .any(|key| receipt["checkout"][*key] != expected["checkout"][*key])
        || receipt["cwd"] != expected["cwd"]
        || !crate::workspace::worktrees::receipt_matches(db, task, receipt, true)?
    {
        return Ok(false);
    }
    Ok(true)
}

pub(super) fn apply_tx(
    db: &Transaction<'_>,
    task: &str,
    evidence: &Value,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<bool> {
    let expected = &evidence["interrupted_review"];
    if packet(db, task, &evidence["worker_ending"])?.as_ref() != Some(expected)
        || !matches_snapshot(db, task, expected, snapshot)?
    {
        return Ok(false);
    }
    let assignment = expected["assignment_ref"]
        .as_str()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let revision = expected["revision"]
        .as_i64()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    domain::settle_recovery_tx(db, task, TaskState::Reviewing)?;
    if db.execute(
        "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE task_id=?
        AND revision=? AND assignment_ref=? AND status=? AND result_json IS NULL",
        (
            task,
            revision,
            assignment,
            if expected["parked_by_runtime"] == true {
                "cancelled"
            } else {
                "failed"
            },
        ),
    )? != 1
    {
        return Err(CoreError::Refused("lost_worker_result_changed"));
    }
    event_tx(
        db,
        task,
        "ASSIGNMENT_RETRIED",
        json!({
            "node":expected["node"],"revision":revision,"previous_assignment":assignment,
            "previous_attempt":expected["attempt_id"],"failure_class":expected["failure_class"],"interrupted_review":expected,
            "consultation_event":evidence["consultation_event"],"review_started":expected["review_started"],
            "retry_basis":{"changed_condition":if expected["failure_class"]=="owner_paused" {"coordinator_authorized_after_owner_resume"} else {"coordinator_authorized_after_service_restart"},
                "invalidated_result":{"kind":"assignment_binding","assignment_ref":assignment,"attempt_id":expected["attempt_id"]}}
        }),
    )?;
    Ok(true)
}

/// The packet is prepared after the replacement is claimed. Recheck its actual
/// snapshot before a worker can receive the packet or start a model turn.
pub fn admit_review_packet_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<bool> {
    let raw: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.interrupted_review') FROM runtime_events
        WHERE task_id=? AND type='ASSIGNMENT_RETRIED' AND actor='runtime'
          AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node')=?
        ORDER BY id DESC LIMIT 1",
            (task, revision, node),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(raw) = raw else { return Ok(true) };
    let expected: Value = serde_json::from_str(&raw)?;
    if expected["input_event"] == input_event(db, task)?
        && effects::assess(db, task, Purpose::Replay)? != effects::Verdict::Blocked
        && matches_snapshot(db, task, &expected, snapshot)?
    {
        return Ok(true);
    }
    let reason = "interrupted_review_inputs_changed";
    if !domain::return_to_coordinator_for_tx(
        db,
        task,
        reason,
        None,
        json!({"interrupted_review":expected}),
    )? {
        domain::stop_tx(db, task, reason)?;
    }
    Ok(false)
}
