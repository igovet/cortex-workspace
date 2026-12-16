//! An earlier service may have parked an interrupted review because a command
//! receipt was still unsettled. Recover the exact ending for the coordinator
//! while leaving the cancelled review and its spent authority in place.
use super::*;

/// A restart with an unconfirmed command needs receipt reconciliation before a
/// decision about its retired reviewer. Keep unrelated technical stops on
/// their ordinary coordinator consultation route.
pub(super) fn park_tx(db: &Transaction<'_>, task: &str, reason: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Reviewing
        || reason != "native_outside_outcome_unknown"
        || super::has_live_processes(db, task)?
    {
        return Ok(false);
    }
    let Some((_, end)) = latest(db, task, "ATTEMPT_ENDED")? else {
        return Ok(false);
    };
    if end["failure_class"] != "runtime_restart" {
        return Ok(false);
    }
    let eligible: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n
           JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
           JOIN trusted_channels c ON c.task_id=n.task_id AND c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id
           JOIN capacity_reservations r ON r.task_id=n.task_id AND r.attempt_id=p.attempt_id AND r.assignment_ref=n.assignment_ref
           WHERE n.task_id=?1 AND n.revision=?2 AND n.stage='review' AND n.status='running'
             AND n.result_json IS NULL AND n.assignment_ref=?3 AND p.attempt_id=?4
             AND p.status='terminated' AND c.assignment_id=n.assignment_ref AND c.revoked_at IS NOT NULL
             AND r.state='released' AND r.release_observation='process_exited'
             AND NOT EXISTS(SELECT 1 FROM runtime_nodes other WHERE other.task_id=n.task_id
               AND other.rowid<>n.rowid AND other.status IN ('running','pending'))
             AND NOT EXISTS(SELECT 1 FROM task_events e WHERE e.task_id=n.task_id AND e.event_type='worker_result'
               AND e.superseded=0 AND e.assignment_ref IN (n.assignment_ref,p.attempt_id)))",
        (task, revision, end["assignment_ref"].as_str(), end["attempt"].as_str()),
        |row| row.get(0),
    )?;
    if !eligible {
        return Ok(false);
    }
    let unknown = effects::current_effects(db, task)?;
    if unknown.is_empty() {
        return Ok(false);
    }
    let mut details = super::evidence(db, task, revision, reason)?;
    details["strategy"] = json!("reconcile_effects");
    details["instruction"] = json!("Reconcile the uncertain effects from existing evidence before deciding how to complete the interrupted independent review.");
    details["uncertain"] = json!(true);
    details["unknown_effects"] = json!(unknown);
    details["switch_coordinator"] = json!(false);
    domain::cancel_nodes_tx(db, task, domain::CancellationCause::AutomaticStop)?;
    event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
    domain::state_tx(db, task, TaskState::Recovering, Some(PENDING))?;
    Ok(true)
}

pub(super) fn ending(
    db: &Connection,
    task: &str,
    event: i64,
    revision: i64,
    evidence: &Value,
) -> CoreResult<Option<Value>> {
    if !matches!(
        evidence["strategy"].as_str(),
        Some("repair" | "reconcile_effects")
    ) || evidence["reason"] != "native_outside_outcome_unknown"
        || evidence["revision"] != revision
        || evidence["uncertain"] != true
        || !evidence["pause_kind"].is_null()
    {
        return Ok(None);
    }
    let Some((stop, cancellation)) = latest(db, task, "LIVE_ASSIGNMENTS_CANCELLED")? else {
        return Ok(None);
    };
    let node = &cancellation["nodes"][0];
    let Some(assignment) = node["assignment_ref"].as_str() else {
        return Ok(None);
    };
    if stop >= event
        || cancellation["reason"] != "automatic_stop"
        || cancellation["nodes"].as_array().map(Vec::len) != Some(1)
        || cancellation["assignment_refs"] != json!([assignment])
        || node["revision"] != revision
        || node["previous_status"] != "running"
    {
        return Ok(None);
    }
    let Some((end, ending)) = latest(db, task, "ATTEMPT_ENDED")? else {
        return Ok(None);
    };
    let Some((recovery, restart)) = latest(db, task, "NATIVE_RECOVERY_REQUIRED")? else {
        return Ok(None);
    };
    if end >= stop
        || recovery <= event
        || ending["failure_class"] != "runtime_restart"
        || ending["assignment_ref"] != assignment
        || restart["previous"] != "REVIEWING"
        || restart["reason"] != evidence["reason"]
        || restart["continued"] != true
        || restart["replayed"] != false
    {
        return Ok(None);
    }
    let valid: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
          JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
          JOIN trusted_channels c ON c.task_id=n.task_id AND c.channel_id=p.channel_id
            AND c.assignment_id=n.assignment_ref AND c.attempt_id=p.attempt_id
          JOIN capacity_reservations r ON r.task_id=n.task_id AND r.attempt_id=p.attempt_id
            AND r.assignment_ref=n.assignment_ref AND r.state='released' AND r.release_observation='process_exited'
          WHERE n.task_id=?1 AND n.revision=?2 AND n.node_id=?3 AND n.assignment_ref=?4
            AND n.stage='review' AND n.status='cancelled' AND n.result_json IS NULL
            AND p.status='terminated' AND p.attempt_id=?5 AND c.revoked_at IS NOT NULL
            AND t.state='RECOVERING' AND t.blocker=?6)
         AND NOT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?1 AND revision=?2 AND node_id<>?3
            AND (status<>'completed' OR result_json IS NULL))
         AND NOT EXISTS(SELECT 1 FROM task_events WHERE task_id=?1 AND event_type='worker_result'
            AND superseded=0 AND assignment_ref IN (?4,?5))
         AND NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?7 AND
            (actor<>'runtime' OR type NOT IN ('NATIVE_RECOVERY_REQUIRED','FAILURE_CLASSIFIED',
             'LIVE_ASSIGNMENTS_CANCELLED','LOOP_OBSERVED','AUTOMATIC_CONTINUATION',
             'TASK_STATE_CHANGED','RUNTIME_UNCERTAINTY_RECORDED')
             OR (type='TASK_STATE_CHANGED' AND NOT (
                (id<?8 AND json_extract(payload_json,'$.previous') IS 'PAUSED'
                  AND json_extract(payload_json,'$.state') IS 'PAUSED'
                  AND json_extract(payload_json,'$.blocker') IS 'native_outside_outcome_unknown')
                OR (id>?9 AND json_extract(payload_json,'$.previous') IS 'REVIEWING'
                  AND json_extract(payload_json,'$.state') IS 'RECOVERING'
                  AND json_extract(payload_json,'$.blocker') IS ?6)))))",
        (task,revision,node["node_id"].as_str(),assignment,ending["attempt"].as_str(),PENDING,end,stop,event),
        |row| row.get(0),
    )?;
    if !valid {
        return Ok(None);
    }
    // Never infer that an old unknown command succeeded. Require every such
    // effect to predate this revision and remain bound to its original actor.
    let mut prior = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM trusted_channels c JOIN runtime_events e ON e.task_id=c.task_id
          WHERE c.task_id=?1 AND c.channel_id=?2 AND c.revoked_at IS NOT NULL
            AND e.type='ASSIGNMENT_CREATED' AND e.actor='runtime' AND e.id<?3
            AND json_extract(e.payload_json,'$.assignment_ref')=c.assignment_id
            AND json_extract(e.payload_json,'$.revision') BETWEEN 1 AND ?4-1)",
    )?;
    for effect in evidence["uncertainty"].as_array().into_iter().flatten() {
        if !matches!(
            effect["operation"].as_str(),
            Some("outside_command" | "command_run")
        ) || !evidence["unknown_effects"]
            .as_array()
            .is_some_and(|items| items.contains(effect))
            || !prior.query_row((task, effect["actor"].as_str(), end, revision), |row| {
                row.get::<_, bool>(0)
            })?
        {
            return Ok(None);
        }
    }
    Ok(Some(
        json!({"node":node["node_id"],"revision":revision,"assignment_ref":assignment,
        "attempt_id":ending["attempt"],"cause":ending["cause"],"failure_class":ending["failure_class"],
        "ending":ending["ending"],"parked_by_runtime":true}),
    ))
}
