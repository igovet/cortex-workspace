//! Durable handoff of the original decision when a worker question cannot be localized.
use super::{question_payload, validate_forms, QuestionPresentation};
use crate::{
    channels::Identity,
    lifecycle::{domain, event_tx, request_digest, request_tx},
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

const FAILED: &str = "WORKER_QUESTION_MEDIATION_FAILED";

fn matching(db: &Connection, task: &str, channel: &str, digest: &str) -> CoreResult<Option<Value>> {
    let payload: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
               AND json_extract(payload_json,'$.channel_id')=?3
               AND json_extract(payload_json,'$.request_digest')=?4 ORDER BY id DESC LIMIT 1",
            (task, FAILED, channel, digest),
            |row| row.get(0),
        )
        .optional()?;
    Ok(payload.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

/// A second key carrying the same source cannot start another translation cycle on this channel.
pub fn failure_replay(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
) -> CoreResult<Option<Value>> {
    let payload = question_payload(source.forms, source.topics);
    let digest = request_digest("ask_question", &payload)?;
    let Some(event) = matching(db, &identity.task, channel, &digest)? else {
        return Ok(None);
    };
    request_tx(
        db,
        &identity.task,
        channel,
        key,
        "ask_question",
        &payload,
        || Ok(receipt(&event)),
    )
    .map(Some)
}

fn receipt(event: &Value) -> Value {
    json!({
        "ok": false,
        "error": event["failure_code"],
        "mediation_ref": event["mediation_ref"],
        "pending_coordinator_decision": true
    })
}

pub fn record_failure(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
    code: &str,
) -> CoreResult<Value> {
    validate_forms(source.forms)?;
    let assignment = identity
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    let session = identity
        .session
        .as_deref()
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    super::check_mutation_tx(db, &identity.task, assignment)?;
    let (state, revision) = domain::task_tx(db, &identity.task)?;
    if !matches!(state.as_str(), "EXECUTING" | "REVIEWING") {
        return Err(CoreError::Refused("worker_question_binding_changed"));
    }
    let payload = question_payload(source.forms, source.topics);
    let digest = request_digest("ask_question", &payload)?;
    request_tx(
        db,
        &identity.task,
        channel,
        key,
        "ask_question",
        &payload,
        || {
            if let Some(event) = matching(db, &identity.task, channel, &digest)? {
                return Ok(receipt(&event));
            }
            let event = json!({
                "mediation_ref": format!("mq_{}", uuid::Uuid::new_v4().simple()),
                "revision": revision,
                "assignment_ref": assignment,
                "attempt_id": identity.attempt,
                "session_id": session,
                "worker_role": identity.profile,
                "owner_epoch": identity.epoch,
                "channel_id": channel,
                "request_digest": digest,
                "failure_code": code,
                "original_questions": payload["forms"]
            });
            event_tx(db, &identity.task, FAILED, event.clone())?;
            Ok(receipt(&event))
        },
    )
}

/// A failed execution assignment can use the existing scoped owner-decision
/// turn for a single question. Batches stay available to the ordinary coordinator.
pub(crate) fn for_failed_assignment(
    db: &Connection,
    task: &str,
    assignment: &str,
    revision: i64,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT json_remove(payload_json,'$.channel_id','$.request_digest','$.owner_epoch')
             FROM runtime_events e WHERE task_id=?1 AND type=?2
               AND json_extract(payload_json,'$.assignment_ref')=?3
               AND json_extract(payload_json,'$.revision')=?4
               AND json_array_length(payload_json,'$.original_questions')=1
               AND EXISTS(SELECT 1 FROM delegation_provisioning p
                   WHERE p.task_id=e.task_id AND p.idempotency_key=?3
                   AND p.attempt_id=json_extract(e.payload_json,'$.attempt_id')
                   AND p.engine_session_ref=json_extract(e.payload_json,'$.session_id'))
             ORDER BY id DESC LIMIT 1",
            (task, FAILED, assignment, revision),
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

/// The coordinator receives each original batch whole. Bound a single prompt
/// by returning the newest two pending batches; the event history retains all.
pub fn coordinator_pending(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let mut statement = db.prepare(
        "SELECT json_remove(payload_json,'$.channel_id','$.request_digest','$.owner_epoch')
         FROM runtime_events e WHERE task_id=?1 AND type=?2
         AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
                            AND type='TASK_REOPENED'),0)
         AND NOT EXISTS(SELECT 1 FROM runtime_events d
             WHERE d.task_id=e.task_id AND d.type='OWNER_DECISION_REQUIRED'
             AND json_extract(d.payload_json,'$.mediation_ref')=json_extract(e.payload_json,'$.mediation_ref')
             AND (EXISTS(SELECT 1 FROM pending_questions q JOIN runtime_events a ON a.task_id=q.task_id
                    AND a.type='USER_QUESTION_REQUESTED' AND json_extract(a.payload_json,'$.question_id')=q.id
                    WHERE q.task_id=d.task_id AND q.dedup_key='obstacle:'||json_extract(d.payload_json,'$.id')
                    AND (json_extract(a.payload_json,'$.asked_by')='coordinator'
                        OR json_extract(a.payload_json,'$.mediation_ref')=json_extract(d.payload_json,'$.mediation_ref'))
                    AND q.status IN ('open','answered'))
                OR EXISTS(SELECT 1 FROM runtime_events a WHERE a.task_id=d.task_id
                    AND a.type='ASSIGNMENT_RETRIED'
                    AND json_extract(a.payload_json,'$.obstacle')=json_extract(d.payload_json,'$.id')
                    AND json_extract(a.payload_json,'$.decided_by')='coordinator'
                    AND json_extract(a.payload_json,'$.owner_question_id') IS NOT NULL)))
         ORDER BY e.id DESC LIMIT 2",
    )?;
    let rows = statement
        .query_map((task, FAILED), |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .iter()
        .map(|raw| serde_json::from_str(raw))
        .collect::<Result<Vec<_>, _>>()?)
}
