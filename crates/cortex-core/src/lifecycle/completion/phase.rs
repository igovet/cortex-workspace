//! A coordinator's phase decision is a receipt for one completed graph.
//! PLAN_READY lets the normal driver consume it after the tool turn ends,
//! including after a restart. No plan, baseline or worker is recreated.
use super::*;
use crate::lifecycle::{steering, transition::task::Command};

/// The dispatch authenticates the secret. Bind the plan to the live provisioned
/// coordinator in the same writer transaction, before that channel is retired.
pub(in crate::lifecycle) fn coordinator_channel(
    db: &Connection,
    task: &str,
    channel: &str,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM trusted_channels c
           JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
           JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
             AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch
           WHERE c.channel_id=? AND c.task_id=? AND c.role='coordinator' AND c.revoked_at IS NULL
             AND (c.expires_at IS NULL OR c.expires_at>?) AND p.role_id='orchestrator'
             AND p.step='ready' AND p.status='ready' AND length(p.engine_session_ref)>0)",
        (channel, task, crate::now()),
        |row| row.get(0),
    )?)
}

fn enabled(db: &Connection, task: &str, revision: i64) -> CoreResult<bool> {
    Ok(db.query_row(
        // A pre-upgrade plan has no marker. Require its successful original
        // tool receipt and bound coordinator attempt, even if now retired.
        "SELECT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.type='PLAN_ACCEPTED'
           AND e.actor='runtime' AND json_extract(e.payload_json,'$.revision')=?2
           AND (json_extract(e.payload_json,'$.coordinator_phases')=1 OR
             (json_type(e.payload_json,'$.coordinator_phases') IS NULL AND EXISTS(
              SELECT 1 FROM runtime_requests r JOIN trusted_channels c
                ON c.task_id=r.task_id AND c.channel_id=r.actor AND c.role='coordinator'
              JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
                AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch AND p.role_id='orchestrator'
              WHERE r.task_id=?1 AND r.operation='plan_submit' AND length(p.engine_session_ref)>0
                AND json_extract(r.result_json,'$.state')='PLAN_READY'
                AND json_extract(r.result_json,'$.revision')=?2 AND json_type(r.result_json,'$.advance') IS NULL))))",
        (task, revision),
        |row| row.get(0),
    )?)
}

fn last_phase(
    db: &Connection,
    task: &str,
    revision: i64,
    expected: &str,
) -> CoreResult<Option<(i64, Value)>> {
    let row:Option<(i64,String,String)> = db.query_row(
        "SELECT id,type,payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
           AND type IN ('COORDINATOR_PHASE_READY','COORDINATOR_PHASE_AUTHORIZED','COORDINATOR_PHASE_STARTED',
                        'PLAN_ACCEPTED','PLAN_AMENDED','TASK_REOPENED','STEERING_APPLIED')
         ORDER BY id DESC LIMIT 1", [task], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional()?;
    if let Some((id, kind, raw)) = row {
        if kind == expected {
            let payload: Value = serde_json::from_str(&raw)?;
            if payload["revision"] == revision {
                return Ok(Some((id, payload)));
            }
        }
    }
    Ok(None)
}

/// Only a current readiness event can be presented as a coordinator choice.
pub fn pending_phase(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Planning {
        return Ok(None);
    }
    Ok(
        last_phase(db, task, revision, "COORDINATOR_PHASE_READY")?.map(|(id, mut payload)| {
            payload["readiness_event"] = json!(id);
            payload
        }),
    )
}

/// An exact re-submission of the accepted proposal can use the current phase
/// decision. A changed proposal, amended plan or existing key keeps its normal
/// admissions path. Compare the accepted request, since the current graph and
/// plan can contain runtime-owned review data. An explicit phase decision still
/// has to validate that current graph and its evidence.
pub fn unchanged_plan_advance(
    db: &Connection,
    task: &str,
    channel: &str,
    request_key: &str,
    proposal: &Value,
) -> CoreResult<Option<Value>> {
    let Some(phase) = pending_phase(db, task)? else {
        return Ok(None);
    };
    if !matches!(phase["advance"].as_str(), Some("review" | "verification")) {
        return Ok(None);
    }
    if !coordinator_channel(db, task, channel)? {
        return refuse("channel_authority_refused");
    }
    let digest = crate::lifecycle::request_digest("plan_submit", proposal)?;
    let same: bool = db.query_row(
        "SELECT count(*)=1 FROM runtime_requests r
         JOIN trusted_channels c ON c.task_id=r.task_id AND c.channel_id=r.actor AND c.role='coordinator'
         JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
           AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch AND p.role_id='orchestrator'
         JOIN runtime_tasks t ON t.task_id=r.task_id
         JOIN runtime_events e ON e.task_id=t.task_id AND e.id=(
           SELECT max(id) FROM runtime_events WHERE task_id=t.task_id AND actor='runtime'
             AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED'))
         WHERE r.task_id=?1 AND r.operation='plan_submit'
           AND (r.digest=?2 OR (json_extract(e.payload_json,'$.proposal_digest')=?2
             AND json_extract(e.payload_json,'$.request_digest')=r.digest
             AND json_extract(e.payload_json,'$.channel_id')=r.actor
             AND json_extract(e.payload_json,'$.request_key')=r.request_key))
           AND length(p.engine_session_ref)>0 AND json_extract(r.result_json,'$.state')='PLAN_READY'
           AND json_type(r.result_json,'$.advance') IS NULL
           AND json_extract(r.result_json,'$.revision')=t.revision
           AND e.type='PLAN_ACCEPTED' AND json_extract(e.payload_json,'$.revision')=t.revision
           AND NOT EXISTS(SELECT 1 FROM runtime_requests
               WHERE task_id=?1 AND actor=?3 AND request_key=?4)",
        (task, digest, channel, request_key),
        |row| row.get(0),
    )?;
    Ok(same.then(|| {
        json!({"request_key":request_key,"advance":phase["advance"],
        "readiness_event":phase["readiness_event"]})
    }))
}

/// Changing only a future preference cannot revise an already completed plan.
pub fn unchanged_submission_advance(
    db: &Connection,
    task: &str,
    channel: &str,
    request_key: &str,
    submission: &Value,
) -> CoreResult<Option<Value>> {
    unchanged_plan_advance(db, task, channel, request_key, &submission["plan"])
}

fn graph(db: &Connection, task: &str, revision: i64) -> CoreResult<String> {
    let mut statement = db.prepare(
        "SELECT node_id,stage,status,assignment_ref,result_json
        FROM runtime_nodes WHERE task_id=? AND revision=? ORDER BY node_id",
    )?;
    let mut rows = statement.query((task, revision))?;
    let mut hashes = String::new();
    while let Some(row) = rows.next()? {
        let stage: String = row.get(1)?;
        let status: String = row.get(2)?;
        if status != "completed"
            && (stage != "outcome_review" || matches!(status.as_str(), "pending" | "running"))
        {
            return refuse("execution_incomplete");
        }
        let fields = (
            row.get::<_, String>(0)?,
            stage,
            status,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        );
        hashes.push_str(&crate::digest(&serde_json::to_vec(&fields)?));
    }
    if hashes.is_empty() {
        return refuse("execution_incomplete");
    }
    Ok(crate::digest(hashes.as_bytes()))
}

/// A choice in the plan applies to the first readiness only. A retired
/// channel's receipt remains evidence, but any intervening decision boundary
/// leaves the new readiness for a live coordinator.
fn prospective_choice(
    db: &Connection,
    task: &str,
    revision: i64,
    advance: &Value,
) -> CoreResult<Option<(i64, String, String)>> {
    Ok(db.query_row(
        "SELECT e.id,r.actor,r.request_key FROM runtime_events e
         JOIN runtime_requests r ON r.task_id=e.task_id AND r.operation='plan_submit'
           AND r.actor=json_extract(e.payload_json,'$.channel_id')
           AND r.request_key=json_extract(e.payload_json,'$.request_key')
           AND r.digest=json_extract(e.payload_json,'$.request_digest')
         JOIN trusted_channels c ON c.task_id=r.task_id AND c.channel_id=r.actor AND c.role='coordinator'
         JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
           AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch AND p.role_id='orchestrator'
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='PLAN_ACCEPTED'
           AND length(p.engine_session_ref)>0 AND json_extract(e.payload_json,'$.coordinator_phases')=1
           AND json_extract(e.payload_json,'$.revision')=?2 AND json_extract(e.payload_json,'$.next_phase')=?3
           AND json_extract(r.result_json,'$.state')='PLAN_READY'
           AND json_extract(r.result_json,'$.revision')=?2 AND json_extract(r.result_json,'$.next_phase')=?3
           AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=e.task_id AND x.id>e.id
             AND (x.type IN ('PLAN_ACCEPTED','PLAN_AMENDED','TASK_REOPENED','USER_STEERING','STEERING_APPLIED',
                 'USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','OWNER_TASK_PAUSED','AUTOMATIC_PAUSED',
                 'WORKER_FAILED','WORKER_STOPPED_BY_OWNER','VERIFICATION_REVISED','VERIFICATION_FAILED',
                 'REVIEW_CHANGES_REQUESTED','REPLAN_REQUEST_ACCEPTED','TURN_INTERRUPTED',
                 'COORDINATOR_PHASE_READY','COORDINATOR_PHASE_AUTHORIZED','COORDINATOR_PHASE_STARTED')
               OR (x.type='TASK_STATE_CHANGED' AND json_extract(x.payload_json,'$.state') NOT IN ('PLAN_READY','EXECUTING'))))",
        (task, revision, advance.as_str()),
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))
    ).optional()?)
}

fn ready_tx(db: &Transaction<'_>, task: &str, revision: i64, mut phase: Value) -> CoreResult<bool> {
    let cycle: i64 = db.query_row(
        "SELECT review_cycle FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    phase["revision"] = json!(revision);
    phase["review_cycle"] = json!(cycle);
    phase["graph_digest"] = json!(graph(db, task, revision)?);
    let choice = prospective_choice(db, task, revision, &phase["advance"])?;
    let id = event_tx(db, task, "COORDINATOR_PHASE_READY", phase.clone())?;
    domain::apply_tx(db, task, Command::TechnicalPlanning, None)?;
    if let Some((plan, channel, key)) = choice {
        if steering::pending(db, task)?.is_empty() {
            phase["readiness_event"] = json!(id);
            phase["plan_event"] = json!(plan);
            authorize_tx(db, task, revision, phase, &channel, &key)?;
            return resume_phase_tx(db, task, revision);
        }
    }
    Ok(false)
}

pub(super) fn await_review_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    cycle: i64,
    observed: Option<&str>,
) -> CoreResult<bool> {
    if !enabled(db, task, revision)? {
        return Ok(false);
    }
    if let Some((_, decision)) = last_phase(db, task, revision, "COORDINATOR_PHASE_STARTED")? {
        if decision["advance"] == "review"
            && decision["review_cycle"] == cycle
            && decision["revision_digest"] == json!(observed)
            && decision["graph_digest"] == graph(db, task, revision)?
        {
            return Ok(false);
        }
    }
    let started = ready_tx(
        db,
        task,
        revision,
        json!({"advance":"review","revision_digest":observed}),
    )?;
    Ok(!started)
}

pub(in crate::lifecycle) fn verification_ready_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
) -> CoreResult<()> {
    if !enabled(db, task, revision)? {
        return domain::state_tx(db, task, TaskState::Verifying, None);
    }
    let (event, digest) = review_binding_tx(db, task)?;
    ready_tx(
        db,
        task,
        revision,
        json!({"advance":"verification","review_event":event,"revision_digest":digest}),
    )
    .map(|_| ())
}

fn validate(db: &Connection, task: &str, revision: i64, phase: &Value) -> CoreResult<()> {
    crate::workspace::worktrees::assignments::require_integrated(db, task)?;
    let cycle: i64 = db.query_row(
        "SELECT review_cycle FROM runtime_tasks WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    if !enabled(db, task, revision)?
        || phase["review_cycle"] != cycle
        || !steering::pending(db, task)?.is_empty()
        || phase["graph_digest"] != graph(db, task, revision)?
    {
        return refuse("stale_phase_decision");
    }
    match phase["advance"].as_str() {
        Some("review") => Ok(()),
        Some("verification") => {
            let (id, digest) = review_binding_tx(db, task)?;
            if phase["review_event"] != id || phase["revision_digest"] != digest {
                return refuse("stale_phase_decision");
            }
            Ok(())
        }
        _ => refuse("phase_decision_not_expected"),
    }
}

fn authorize_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    mut phase: Value,
    channel: &str,
    key: &str,
) -> CoreResult<()> {
    validate(db, task, revision, &phase)?;
    phase["channel_id"] = json!(channel);
    phase["request_key"] = json!(key);
    event_tx(db, task, "COORDINATOR_PHASE_AUTHORIZED", phase)?;
    domain::state_tx(db, task, TaskState::PlanReady, None)
}

pub fn advance_phase_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    request_key: &str,
    args: &Value,
) -> CoreResult<Value> {
    if args.as_object().is_none_or(|o| o.len() != 3) {
        return refuse("stale_phase_decision");
    }
    decide_tx(
        db,
        task,
        channel,
        request_key,
        "plan_submit",
        args,
        (args["advance"].as_str(), args["readiness_event"].as_i64()),
    )
}

/// The service binds the choice to the readiness shown on this turn. Replay
/// checks only the original command, even after the decision has been consumed.
pub fn start_phase_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    request_key: &str,
    operation: &str,
    args: &Value,
    shown_event: Option<i64>,
) -> CoreResult<Value> {
    let advance = match operation {
        "start_review" => "review",
        "start_verification" => "verification",
        _ => return refuse("phase_decision_not_expected"),
    };
    if args.as_object().is_none_or(|o| o.len() != 1) {
        return refuse("invalid_arguments");
    }
    decide_tx(
        db,
        task,
        channel,
        request_key,
        operation,
        args,
        (Some(advance), shown_event),
    )
}

fn decide_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    request_key: &str,
    operation: &str,
    args: &Value,
    choice: (Option<&str>, Option<i64>),
) -> CoreResult<Value> {
    if !coordinator_channel(db, task, channel)? {
        return refuse("channel_authority_refused");
    }
    request_tx(db, task, channel, request_key, operation, args, || {
        let phase =
            pending_phase(db, task)?.ok_or(CoreError::Refused("phase_decision_not_expected"))?;
        if choice != (phase["advance"].as_str(), phase["readiness_event"].as_i64())
            || args["request_key"] != request_key
        {
            return refuse("stale_phase_decision");
        }
        let (_, revision) = domain::task_tx(db, task)?;
        authorize_tx(db, task, revision, phase, channel, request_key)?;
        Ok(
            json!({"state":"PLAN_READY","revision":revision,"advance":choice.0,
            "readiness_event":choice.1,"next_action":"end_turn"}),
        )
    })
}

pub(in crate::lifecycle) fn resume_phase_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
) -> CoreResult<bool> {
    let Some((id, mut phase)) = last_phase(db, task, revision, "COORDINATOR_PHASE_AUTHORIZED")?
    else {
        return Ok(false);
    };
    validate(db, task, revision, &phase)?;
    let verification = phase["advance"] == "verification";
    phase["authorization_event"] = json!(id);
    event_tx(db, task, "COORDINATOR_PHASE_STARTED", phase)?;
    if verification {
        domain::apply_tx(db, task, Command::StartAuthorizedVerification, None)?;
    } else {
        // Reobserve the checkout and re-run all admission checks before
        // allocating an independent reviewer. A changed input needs a new choice.
        domain::state_tx(db, task, TaskState::Executing, None)?;
    }
    Ok(true)
}
