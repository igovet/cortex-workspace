//! Release a planning channel's tool authority without terminating its engine turn.
use super::{domain, event_tx};
use crate::{
    lifecycle::{effects, steering, waits},
    ownership::{self, OwnerEpoch},
    workspace::worktrees::assignments,
    CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::json;

const HANDOFF: &str = "PLAN_COORDINATOR_HANDED_OFF";
const WAITING: &str = "PLAN_COORDINATOR_HANDOFF_WAITING";

/// The draining turn remains identified even after ordinary scheduling advances the task.
pub fn coordinator_handed_off(db: &Connection, task: &str, channel: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
            AND json_extract(payload_json,'$.channel_id')=?)",
        (task, HANDOFF, channel),
        |row| row.get(0),
    )?)
}

/// Bind the accepted submission to its live coordinator, then retire only the channel.
/// The session and its reservation remain owned by normal turn settlement.
pub fn handoff_coordinator_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    revision: i64,
    channel: &str,
    attempt: &str,
) -> CoreResult<bool> {
    ownership::check_tx(db, task, owner)?;
    if domain::task_tx(db, task)? != (TaskState::PlanReady, revision) {
        return Ok(false);
    }
    let Some((blocker, accepted)) = db.query_row(
        "SELECT CASE
            WHEN t.blocker IS NOT NULL THEN 'task_blocker'
            WHEN EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                AND e.type='NATIVE_EXTERNAL_MCP_OFFERED' AND e.actor='runtime'
                AND json_extract(e.payload_json,'$.channel_id')=c.channel_id) THEN 'external_mcp_offered'
            WHEN EXISTS(SELECT 1 FROM task_stopped WHERE task_id=c.task_id) THEN 'task_stopped'
            WHEN EXISTS(SELECT 1 FROM pending_questions WHERE task_id=c.task_id AND status='open')
                THEN 'owner_question'
            WHEN EXISTS(SELECT 1 FROM peer_task_waits WHERE waiter_task=c.task_id) THEN 'peer_task_wait'
          END, (SELECT max(id) FROM runtime_events WHERE task_id=c.task_id
             AND type='PLAN_ACCEPTED' AND actor='runtime' AND json_extract(payload_json,'$.revision')=?5)
          FROM trusted_channels c JOIN delegation_provisioning p
            ON p.task_id=c.task_id AND p.channel_id=c.channel_id AND p.attempt_id=c.attempt_id
               AND p.owner_epoch=c.owner_epoch
          JOIN runtime_tasks t ON t.task_id=c.task_id
          WHERE c.task_id=?1 AND c.channel_id=?2 AND c.attempt_id=?3 AND c.owner_epoch=?4
            AND c.role='coordinator' AND c.assignment_id IS NULL AND c.revoked_at IS NULL
            AND (c.expires_at IS NULL OR c.expires_at>?6)
            AND p.role_id='orchestrator' AND p.step='ready' AND p.status='ready'
            AND length(p.engine_session_ref)>0
            AND EXISTS(SELECT 1 FROM runtime_requests r WHERE r.task_id=c.task_id AND r.actor=c.channel_id
                AND r.operation='plan_submit' AND json_extract(r.result_json,'$.revision')=?5
                AND json_extract(r.result_json,'$.state')='PLAN_READY')",
        rusqlite::params![task, channel, attempt, owner.epoch, revision, crate::now()],
        |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<i64>>(1)?)),
    ).optional()? else {
        return Ok(false);
    };
    let reason = if let Some(reason) = blocker.as_deref() {
        Some(reason)
    } else if !steering::pending(db, task)?.is_empty() {
        Some("owner_steering_pending")
    } else if !steering::pending_guidance(db, task, attempt)?.is_empty() {
        Some("owner_guidance_pending")
    } else if waits::holds_automatic_continuation(db, task)? {
        Some("continuation_wait")
    } else if assignments::has_interrupted_integration(db, task)? {
        Some("checkout_integration_interrupted")
    } else if assignments::pending_disposition(db, task)? {
        Some("checkout_disposition_pending")
    } else if assignments::required_disposition(db, task)? {
        Some("checkout_disposition_required")
    } else if !effects::channel_commands_known(db, task, channel)? {
        Some("coordinator_command_outcome_unconfirmed")
    } else if let Some(accepted) = accepted {
        // Event identities are unique. The exclusive boundary includes this plan
        // and excludes uncertainty recorded later.
        let purpose = effects::Purpose::AcceptedPlanHandoff {
            before: accepted.saturating_add(1),
        };
        (effects::assess(db, task, purpose)? == effects::Verdict::Blocked)
            .then_some("task_effect_unsettled_or_outcome_unconfirmed")
    } else {
        Some("accepted_plan_event_missing")
    };
    if let Some(reason) = reason {
        let recorded: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2 AND actor='runtime'
                AND json_extract(payload_json,'$.channel_id')=?3 AND json_extract(payload_json,'$.attempt')=?4
                AND json_extract(payload_json,'$.revision')=?5 AND json_extract(payload_json,'$.reason')=?6)",
            (task, WAITING, channel, attempt, revision, reason),
            |row| row.get(0),
        )?;
        if !recorded {
            event_tx(
                db,
                task,
                WAITING,
                json!({
                    "channel_id":channel, "attempt":attempt, "owner_epoch":owner.epoch,
                    "revision":revision, "reason":reason,
                }),
            )?;
        }
        return Ok(false);
    }
    crate::channels::revoke_tx(db, channel)?;
    event_tx(
        db,
        task,
        HANDOFF,
        json!({"channel_id":channel,"attempt":attempt,"owner_epoch":owner.epoch,"revision":revision}),
    )?;
    Ok(true)
}
