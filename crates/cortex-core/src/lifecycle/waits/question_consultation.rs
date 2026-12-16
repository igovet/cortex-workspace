//! A worker's proposed owner question and the exact scoped coordinator disposition.
use super::{field, question_payload, QuestionPresentation};
use crate::{
    channels::Identity,
    error::refuse,
    lifecycle::{domain, event_tx, request_digest, request_tx},
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub(crate) const REQUESTED: &str = "WORKER_QUESTION_CONSULTATION_REQUESTED";
pub(crate) const SETTLED: &str = "WORKER_QUESTION_CONSULTATION_SETTLED";

pub fn request(
    db: &Transaction<'_>,
    worker: &Identity,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
) -> CoreResult<String> {
    let payload = question_payload(source.forms, source.topics);
    let digest = request_digest("ask_question", &payload)?;
    let previous: Option<(String, String)> = db.query_row(
        "SELECT json_extract(payload_json,'$.proposal'),json_extract(payload_json,'$.digest')
         FROM runtime_events WHERE task_id=?1 AND type=?2
         AND json_extract(payload_json,'$.worker_channel')=?3
         AND (json_extract(payload_json,'$.request_key')=?4 OR json_extract(payload_json,'$.digest')=?5)
         ORDER BY (json_extract(payload_json,'$.request_key')=?4) DESC,id LIMIT 1",
        (&worker.task, REQUESTED, channel, key, &digest), |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if let Some((id, previous)) = previous {
        return if previous == digest {
            Ok(id)
        } else {
            refuse("payload_conflict")
        };
    }
    let assignment = worker
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    let session = worker
        .session
        .as_deref()
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    super::check_mutation_tx(db, &worker.task, assignment)?;
    let (_, revision) = domain::task_tx(db, &worker.task)?;
    let id = format!("wqc_{}", uuid::Uuid::new_v4().simple());
    event_tx(
        db,
        &worker.task,
        REQUESTED,
        json!({
            "proposal":id,"assignment_ref":assignment,"attempt_id":worker.attempt,
            "session_id":session,"owner_epoch":worker.epoch,"revision":revision,
            "worker_channel":channel,"request_key":key,"digest":digest,"questions":payload["forms"],
        }),
    )?;
    Ok(id)
}

/// A pending proposal is eligible only while the proposing worker remains authoritative.
pub fn pending(
    db: &Connection,
    task: &str,
    proposal: Option<&str>,
) -> CoreResult<Option<super::super::obstacles::DecisionTrigger>> {
    let found = db.query_row(
        "SELECT e.payload_json,n.node_id,n.objective,EXISTS(SELECT 1 FROM runtime_events started
           WHERE started.task_id=t.task_id AND started.type='OWNER_DECISION_COORDINATOR_STARTED'
           AND json_extract(started.payload_json,'$.obstacle')=json_extract(e.payload_json,'$.proposal'))
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         JOIN runtime_nodes n ON n.task_id=e.task_id AND n.revision=t.revision
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         JOIN task_owners o ON o.task_id=e.task_id AND o.epoch=json_extract(e.payload_json,'$.owner_epoch')
         JOIN trusted_channels c ON c.task_id=e.task_id AND c.role='worker' AND c.assignment_id=n.assignment_ref
           AND c.channel_id=json_extract(e.payload_json,'$.worker_channel') AND c.owner_epoch=o.epoch
         JOIN delegation_provisioning p ON p.task_id=e.task_id AND p.channel_id=c.channel_id
           AND p.attempt_id=c.attempt_id AND p.attempt_id=json_extract(e.payload_json,'$.attempt_id')
           AND p.engine_session_ref=json_extract(e.payload_json,'$.session_id') AND p.idempotency_key=n.assignment_ref
           AND p.owner_epoch=o.epoch AND p.role_id=n.role AND p.step='ready' AND p.status='ready'
         WHERE e.task_id=?1 AND e.type=?2 AND t.revision=json_extract(e.payload_json,'$.revision')
           AND (?3 IS NULL OR json_extract(e.payload_json,'$.proposal')=?3)
           AND t.state IN ('EXECUTING','REVIEWING') AND n.status='running' AND n.result_json IS NULL
           AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?4)
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=e.task_id)
           AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=e.task_id AND s.type=?5
               AND json_extract(s.payload_json,'$.proposal')=json_extract(e.payload_json,'$.proposal'))
         ORDER BY e.id LIMIT 1",
        (task, REQUESTED, proposal, crate::now(), SETTLED),
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, bool>(3)?)),
    ).optional()?;
    found
        .map(|(payload, node, objective, started)| {
            let payload: Value = serde_json::from_str(&payload)?;
            Ok(super::super::obstacles::DecisionTrigger {
                obstacle: field(&payload, "proposal")?.to_owned(),
                assignment: field(&payload, "assignment_ref")?.to_owned(),
                worker_proposal: Some(json!({
                    "proposal":payload["proposal"],"questions":payload["questions"],
                })),
                node,
                objective,
                started,
                detail: String::new(),
                review_outcomes: false,
                mediation: None,
            })
        })
        .transpose()
}

/// Record the observed ACP write for the coordinator that owns this consultation.
pub fn record_dispatch(
    db: &Transaction<'_>,
    task: &str,
    proposal: &str,
    channel: &str,
) -> CoreResult<()> {
    if pending(db, task, Some(proposal))?.is_some() {
        event_tx(
            db,
            task,
            "WORKER_QUESTION_CONSULTATION_DISPATCHED",
            json!({"proposal":proposal,"channel_id":channel}),
        )?;
    }
    Ok(())
}

/// Returns whether the current consultation has reached the coordinator's durable
/// prompt-delivery boundary. Channel issuance alone is admission and remains exposed
/// through [`pending`] for replay fencing.
pub fn delivered(db: &Connection, task: &str, proposal: &str) -> CoreResult<bool> {
    if pending(db, task, Some(proposal))?.is_none() {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM runtime_events requested
           JOIN runtime_tasks t ON t.task_id=requested.task_id
           JOIN runtime_events started ON started.task_id=requested.task_id
             AND started.type='OWNER_DECISION_COORDINATOR_STARTED'
             AND json_extract(started.payload_json,'$.obstacle')=json_extract(requested.payload_json,'$.proposal')
           JOIN runtime_events delivery ON delivery.task_id=requested.task_id
             AND delivery.type='WORKER_QUESTION_CONSULTATION_DISPATCHED'
             AND delivery.id>started.id
             AND json_extract(delivery.payload_json,'$.proposal')=json_extract(requested.payload_json,'$.proposal')
             AND json_extract(delivery.payload_json,'$.channel_id')=json_extract(started.payload_json,'$.channel_id')
           WHERE requested.task_id=?1 AND requested.type=?2
             AND json_extract(requested.payload_json,'$.proposal')=?3
             AND t.revision=json_extract(requested.payload_json,'$.revision'))
        ",
        (task, REQUESTED, proposal),
        |r| r.get(0),
    )?)
}

pub fn outcome(db: &Connection, task: &str, proposal: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
         AND json_extract(payload_json,'$.proposal')=?3",
            (task, SETTLED, proposal),
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub fn unresolved(
    db: &Transaction<'_>,
    task: &str,
    proposal: &str,
    reason: &str,
) -> CoreResult<bool> {
    if pending(db, task, Some(proposal))?.is_none() {
        return Ok(false);
    }
    event_tx(
        db,
        task,
        SETTLED,
        json!({"proposal":proposal,"disposition":"unresolved","reason":reason}),
    )?;
    Ok(true)
}

pub fn resolve(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    tool: &str,
    arguments: &Value,
) -> CoreResult<Value> {
    request_tx(db, task, channel, key, tool, arguments, || {
        let proposal = field(arguments, "worker_question_ref")?;
        let bound: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1
             AND type='OWNER_DECISION_COORDINATOR_STARTED' AND json_extract(payload_json,'$.channel_id')=?2
             AND json_extract(payload_json,'$.obstacle')=?3)",
            (task, channel, proposal), |row| row.get(0),
        )?;
        if !bound || pending(db, task, Some(proposal))?.is_none() {
            return refuse("worker_question_consultation_not_current");
        }
        let disposition = match tool {
            "user_question_request" => {
                json!({"proposal":proposal,"disposition":"ask_owner","coordinator_channel":channel})
            }
            "worker_question_resolve" => {
                let answer = field(arguments, "answer")?.trim();
                if answer.is_empty() {
                    return refuse("invalid_worker_question_resolution");
                }
                json!({"proposal":proposal,"disposition":"coordinator_answer","answer":answer,"coordinator_channel":channel})
            }
            _ => return refuse("tool_refused"),
        };
        event_tx(db, task, SETTLED, disposition.clone())?;
        Ok(json!({"recorded":true,"proposal":proposal,"disposition":disposition["disposition"]}))
    })
}

pub fn reply_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
    decision: &Value,
) -> CoreResult<Value> {
    let payload = question_payload(source.forms, source.topics);
    request_tx(db, task, channel, key, "ask_question", &payload, || {
        let proposal = field(decision, "proposal")?;
        if outcome(db, task, proposal)?.as_ref() != Some(decision) {
            return refuse("worker_question_consultation_not_current");
        }
        match decision["disposition"].as_str() {
            Some("coordinator_answer") => Ok(json!({
                "status":"answered_by_coordinator","complete":true,"proposal":proposal,
                "answer":decision["answer"],"answer_source":"coordinator",
            })),
            Some("unresolved") => Ok(json!({
                "status":"consultation_unresolved","complete":false,"proposal":proposal,
                "reason":decision["reason"],"next":"Continue any work you can justify within existing authority. Report the unresolved decision if it still blocks work.",
            })),
            _ => refuse("worker_question_consultation_not_current"),
        }
    })
}
