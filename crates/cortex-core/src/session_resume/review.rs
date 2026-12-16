//! An interruption is the only review relation that carries history. In
//! particular, a repair, a new review cycle and a scoped outcome review have
//! no predecessor here, even if they cover the same paths.
use super::*;
use crate::lifecycle::{automatic, completion, effects};

pub(super) fn find(db: &Connection, task: &str, assignment: &str) -> CoreResult<Lookup> {
    // Bind the new assignment to the immediately preceding retry of this
    // node and the actual coordinator choice. The two REVIEW_STARTED records
    // were made from separate observations, before and after the interruption.
    let pair:Option<(String,String,String,String)> = db.query_row(
        "SELECT retry.payload_json,old.payload_json,fresh.payload_json,t.plan_json
         FROM runtime_nodes n JOIN runtime_tasks t USING(task_id,revision)
         JOIN runtime_events retry ON retry.id=(
            SELECT max(id) FROM runtime_events WHERE task_id=n.task_id AND actor='runtime'
              AND type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.node')=n.node_id
              AND json_extract(payload_json,'$.revision')=n.revision)
         JOIN runtime_events old ON old.task_id=n.task_id AND old.type='REVIEW_STARTED' AND old.actor='runtime'
              AND old.id=json_extract(retry.payload_json,'$.review_started')
              AND json_extract(old.payload_json,'$.assignment_ref')=json_extract(retry.payload_json,'$.previous_assignment')
         JOIN runtime_events fresh ON fresh.task_id=n.task_id AND fresh.type='REVIEW_STARTED' AND fresh.actor='runtime'
              AND fresh.id>retry.id AND json_extract(fresh.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE n.task_id=?1 AND n.assignment_ref=?2 AND t.state='REVIEWING' AND t.plan_json IS NOT NULL
           AND n.stage='review' AND n.role='worker-code-reviewer' AND n.status='running' AND n.result_json IS NULL
           AND (json_extract(retry.payload_json,'$.failure_class'),json_extract(retry.payload_json,'$.retry_basis.changed_condition'))
             IN (('owner_paused','coordinator_authorized_after_owner_resume'),
                 ('runtime_restart','coordinator_authorized_after_service_restart'))
           AND EXISTS(SELECT 1 FROM runtime_events d WHERE d.task_id=n.task_id AND d.actor='runtime'
             AND d.type='COORDINATOR_RECOVERY_STRATEGY_SELECTED' AND d.id>old.id AND d.id<retry.id
             AND json_extract(d.payload_json,'$.continuation_event')=json_extract(retry.payload_json,'$.consultation_event')
             AND json_extract(d.payload_json,'$.revision')=n.revision AND json_extract(d.payload_json,'$.strategy')=?3)
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=n.task_id AND e.id>retry.id
             AND (e.type IN ('USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED',
                 'PLAN_AMENDED','PLAN_ACCEPTED','TASK_REOPENED','OWNER_TASK_PAUSED','OWNER_TASK_RESUMED')
               OR (e.type='ASSIGNMENT_CREATED' AND json_extract(e.payload_json,'$.node')=n.node_id
                 AND json_extract(e.payload_json,'$.assignment_ref')!=?2)))",
        (task,assignment,automatic::RESUME_REVIEW),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    ).optional()?;
    let Some((retry, old, fresh, plan)) = pair else {
        return Ok(Lookup::default());
    };
    let retry: Value = serde_json::from_str(&retry)?;
    let old: Value = serde_json::from_str(&old)?;
    let fresh: Value = serde_json::from_str(&fresh)?;
    let expected = &retry["interrupted_review"];
    let (Some(previous), Some(attempt)) = (
        retry["previous_assignment"].as_str(),
        retry["previous_attempt"].as_str(),
    ) else {
        return Ok(Lookup::skip("no_predecessor"));
    };
    if previous == assignment
        || expected["assignment_ref"] != previous
        || expected["attempt_id"] != attempt
        || expected["plan_digest"] != crate::digest(plan.as_bytes())
        || ["node", "revision", "review_started"]
            .iter()
            .any(|&k| expected[k] != retry[k])
        || old["revision_digest"]
            .as_str()
            .is_none_or(|v| v.len() != 64)
        || [
            "revision_digest",
            "binding",
            "binding_scope",
            "cwd",
            "rereview",
        ]
        .iter()
        .any(|&k| old[k] != fresh[k])
        || ["id", "root", "logical"]
            .iter()
            .any(|&k| old["checkout"][k] != fresh["checkout"][k])
        || completion::review_bound_files(db, task, previous)?
            != completion::review_bound_files(db, task, assignment)?
    {
        return Ok(Lookup::skip("review_binding_changed"));
    }
    let (Some(before), Some(after)) = (
        completion::review_packet_of(db, task, previous)?,
        completion::review_packet_of(db, task, assignment)?,
    ) else {
        return Ok(Lookup::skip("review_packet_missing"));
    };
    if !before["changed_files"]["files"].is_array()
        || before["changed_files"]["files"] != after["changed_files"]["files"]
        || before["read_scope"] != after["read_scope"]
    {
        return Ok(Lookup::skip("review_files_changed"));
    }
    let Some((_, saved)) = configured_by(db, task, previous)? else {
        return Ok(Lookup::skip("no_saved_session"));
    };
    let (Some(channel), Some(session)) = (saved["channel_id"].as_str(), saved["session"].as_str())
    else {
        return Ok(Lookup::skip("no_saved_session"));
    };
    if session.is_empty() || saved["profile"]!="worker-code-reviewer"
        || saved["engine_session_ref"]!=format!("native:{attempt}:{session}")
        || !db.query_row::<bool,_,_>(
            "SELECT count(*)=1 FROM trusted_channels c JOIN delegation_provisioning p USING(task_id,channel_id,attempt_id)
             JOIN runtime_events e ON e.task_id=c.task_id AND e.type='NATIVE_ACCESS_MODE_CONFIRMED' AND e.actor='runtime'
               AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
             WHERE c.task_id=? AND c.assignment_id=? AND c.attempt_id=? AND c.channel_id=? AND c.role='worker'
               AND c.revoked_at IS NOT NULL AND p.idempotency_key=c.assignment_id AND p.status='terminated'
               AND p.role_id='worker-code-reviewer' AND p.engine_session_ref=?
               AND json_extract(e.payload_json,'$.session')=p.engine_session_ref AND json_extract(e.payload_json,'$.access')=?",
            (task,previous,attempt,channel,session,crate::access::current(db,task)?), |r|r.get(0))?
        || effects::claim_blocked(db,task,previous,Some(attempt))?
    {
        return Ok(Lookup::skip("review_authority_changed"));
    }
    holder(
        db,
        task,
        previous,
        Kind::InterruptedReview,
        Gate {
            window: None,
            estimate: false,
        },
    )
}

// The destination does not have a reservation yet at route-selection time.
pub(super) fn same_connection(
    db: &Connection,
    task: &str,
    assignment: &str,
    candidate: &Candidate,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT count(*)=1 FROM capacity_reservations old JOIN capacity_reservations new USING(task_id,connection_id)
         JOIN delegation_provisioning p ON p.task_id=old.task_id AND p.idempotency_key=old.assignment_ref AND p.attempt_id=old.attempt_id
         JOIN trusted_channels c ON c.task_id=new.task_id AND c.assignment_id=new.assignment_ref AND c.attempt_id=new.attempt_id
         WHERE old.task_id=? AND old.assignment_ref=? AND new.assignment_ref=?
           AND old.kind='worker' AND old.state='released' AND old.release_observation='process_exited'
           AND new.kind='worker' AND new.state='reserved' AND c.revoked_at IS NULL AND c.role='worker'",
        (task,&candidate.holder_assignment,assignment), |r|r.get(0),
    )?)
}
