//! Reconcile an old refusal without authoring another decision or resetting
//! the consultation budget. Only the original review and admission can bind.
use super::*;
use crate::lifecycle::automatic;
use crate::lifecycle::{review, transition::task::Command, waits};

const UNCERTAIN: &str = "consultation_effects_uncertain";

fn runtime_pause(
    db: &Connection,
    task: &str,
    revision: i64,
    event: i64,
    settlement: i64,
    reason: &str,
) -> CoreResult<bool> {
    let (Some((pause, report)), Some((saved_id, saved)), Some((changed, state))) = (
        latest(db, task, "TASK_PAUSED_BY_RUNTIME")?,
        latest(db, task, "OWNER_TASK_PAUSED")?,
        latest(db, task, "TASK_STATE_CHANGED")?,
    ) else {
        return Ok(false);
    };
    let consultation = &report["evidence"]["consultation"];
    Ok(settlement < pause
        && pause < saved_id
        && saved_id < changed
        && report["situation"] == "loop_exhausted"
        && report["reason"] == reason
        && report["state"] == "RECOVERING"
        && report["revision"] == revision
        && report["decided_by"] == "runtime"
        && consultation["event"] == event
        && consultation["attempts"] == CONSULTATION_ATTEMPT_LIMIT
        && consultation["decision"] == "unavailable"
        && consultation["reason"] == UNCERTAIN
        && report["evidence"]["details"]["consultation_event"] == event
        && saved["runtimePause"] == pause
        && saved["initiator"] == "runtime"
        && saved["previous"] == "RECOVERING"
        && saved["resumeState"] == "RECOVERING"
        && saved["blocker"] == automatic::PAUSED
        && saved["waitIds"] == json!([])
        && saved["questionIds"] == json!([])
        && state["previous"] == "RECOVERING"
        && state["state"] == "PAUSED"
        && state["blocker"] == automatic::PAUSED)
}

/// Reconstruct the same delivery gap and repetition window as review::advance_tx.
/// A later review, changed coverage or new owner input invalidates this decision.
fn current_goal_review(
    db: &Connection,
    task: &str,
    revision: i64,
    event: i64,
    details: &Value,
) -> CoreResult<bool> {
    let Some((id, gap)) = latest(db, task, "REVIEW_GOAL_NOT_MET")? else {
        return Ok(false);
    };
    if id >= event
        || gap["revision"] != revision
        || !gap["no_progress"].is_object()
        || gap["no_progress"] != details["strategy_change_required"]
        || gap["no_progress"]["since"] != details["technical_stop"]["since"]
        || gap["undelivered"] != details["undelivered"]
        || !details["events"].as_array().is_some_and(|events| {
            events
                .iter()
                .any(|e| e["id"] == id && e["type"] == "REVIEW_GOAL_NOT_MET")
        })
    {
        return Ok(false);
    }
    let Some(node) = gap["review"].as_str() else {
        return Ok(false);
    };
    let result: Option<String> = db.query_row(
        "SELECT result_json FROM runtime_nodes WHERE task_id=?1 AND revision=?2
         AND node_id=?3 AND status='completed' AND role='worker-code-reviewer'
         AND rowid=(SELECT max(rowid) FROM runtime_nodes WHERE task_id=?1 AND revision=?2 AND stage='review')
         AND result_json IS NOT NULL
         AND EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id=?4 AND actor='runtime')
         AND ?4>(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='PLAN_ACCEPTED'
           AND actor='runtime' AND json_extract(payload_json,'$.revision')=?2)",
         (task, revision, node, id), |r| r.get(0)).optional()?;
    let (Some(raw), Some(plan)) = (result, crate::lifecycle::plan::plan_in_force(db, task)?) else {
        return Ok(false);
    };
    let result: Value = serde_json::from_str(&raw)?;
    if result["verdict"] != "APPROVE"
        || result["report_ref"]
            .as_str()
            .is_none_or(|r| r.trim().is_empty())
        || result["report_ref"] != gap["report_ref"]
        || plan["verification"] != gap["verification"]
    {
        return Ok(false);
    }
    let (missing, _) = review::approval_outcomes(db, task, revision, &plan, &result, false)?;
    Ok(gap["undelivered"].as_array() == Some(&missing)
        && automatic::repeated_goal_before(db, task, &missing, id)?.as_ref()
            == Some(&gap["no_progress"]))
}

/// Startup only, after service process, archive and delivery barriers.
/// Queue the normal continuation once. No owner Resume or synthetic admission.
pub fn recover_targeted_decision_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    let held: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let paused = match (state, held.as_deref()) {
        (TaskState::Paused, Some(automatic::PAUSED)) => true,
        (TaskState::Recovering, Some(PENDING)) => false,
        _ => return Ok(false),
    };
    let Some((event, details)) = latest(db, task, "AUTOMATIC_CONTINUATION")? else {
        return Ok(false);
    };
    let stop = &details["technical_stop"];
    let Some(reason) = stop["reason"].as_str() else {
        return Ok(false);
    };
    let strategy = match reason {
        "review_cycle_limit" | review::FINDINGS_DECISION
            if details["review_recovery"].is_object() =>
        {
            automatic::TARGETED_REPAIR
        }
        "goal_not_met" => "reassign",
        _ => return Ok(false),
    };
    if details["strategy"] != TECHNICAL_CONSULTATION
        || details["strategy_owner"] != "coordinator"
        || stop["revision"] != revision
        || details["reason"] != reason
        || details["loop_key"] != stop["key"]
        || stop["original_state"] != "REVIEWING"
        || !details["available_recovery_strategies"]
            .as_array()
            .is_some_and(|s| s.contains(&json!(strategy)))
    {
        return Ok(false);
    }
    let Some((settled, receipt)) = latest(db, task, SETTLED)? else {
        return Ok(false);
    };
    let Some(admission) = receipt["admission"].as_i64() else {
        return Ok(false);
    };
    let status = status(db, task, event)?;
    let attempts = status["attempts"].as_i64().unwrap_or_default();
    if !(1..=CONSULTATION_ATTEMPT_LIMIT).contains(&attempts)
        || paused != (attempts == CONSULTATION_ATTEMPT_LIMIT)
        || !status["active"].is_null()
        || receipt["continuation_event"] != event
        || receipt["loop_key"] != stop["key"]
        || receipt["strategy_owner"] != "coordinator"
        || receipt["decision"] != "unavailable"
        || receipt["reason"] != UNCERTAIN
        || !(event < admission && admission < settled)
        || (paused && !runtime_pause(db, task, revision, event, settled, reason)?)
    {
        return Ok(false);
    }

    let request = format!("stop:{event}:{admission}");
    let Some((decision, guidance)) =
        crate::channels::technical_recovery_result(db, task, &request)?
    else {
        return Ok(false);
    };
    if decision != "retry"
        || crate::channels::technical_recovery_strategy(db, task, &request)?.as_deref()
            != Some(strategy)
        || receipt["guidance_digest"] != guidance_digest(strategy, &guidance)
    {
        return Ok(false);
    }
    // Fail closed on intervening owner input, other turns, plan changes and
    // unexpected events. A matching string from a different channel is inert.
    let bound: bool = db.query_row(
        "SELECT count(*)=1 FROM runtime_events d
        JOIN runtime_events c ON c.task_id=d.task_id AND c.type='TECHNICAL_RECOVERY_CHANNEL'
           AND c.actor='runtime' AND c.id>?2 AND c.id<d.id
           AND json_extract(c.payload_json,'$.request')=?3 AND json_extract(c.payload_json,'$.action')='retry'
           AND json_extract(c.payload_json,'$.revision')=?4
           AND json_extract(c.payload_json,'$.channel_id')=json_extract(d.payload_json,'$.channel_id')
        JOIN trusted_channels t ON t.task_id=d.task_id AND t.channel_id=json_extract(d.payload_json,'$.channel_id')
        JOIN task_owners o ON o.task_id=t.task_id AND o.epoch=t.owner_epoch
        WHERE d.task_id=?1 AND d.type='TECHNICAL_RECOVERY_DECISION' AND d.actor='runtime'
          AND d.id<?5 AND t.role='coordinator' AND t.revoked_at IS NOT NULL
          AND json_extract(d.payload_json,'$.request')=?3 AND json_extract(d.payload_json,'$.revision')=?4
          AND json_extract(d.payload_json,'$.strategy')=?9
          AND json_extract(d.payload_json,'$.decision')='retry'
          AND (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='TECHNICAL_RECOVERY_DECISION'
                AND json_extract(payload_json,'$.request')=?3)=1
          AND NOT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open')
          AND NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>=?6 AND actor IS NOT 'runtime')
          AND NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?6 AND type NOT IN (
             'TASK_STATE_CHANGED','AUTOMATIC_TECHNICAL_CONSULTATION_STARTED','TECHNICAL_RECOVERY_CHANNEL',
             'NATIVE_ACCESS_MODE_CONFIRMED','NATIVE_ATTEMPT_DELIVERY','NATIVE_SESSION_CONFIGURED',
             'NATIVE_SKILL_DELIVERED','REPORT_PAGE_READ','NATIVE_TURN_SETTLED','TECHNICAL_RECOVERY_DECISION',
             'RUNTIME_UNCERTAINTY_RECORDED','AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED',
             'AUTOMATIC_PAUSED','LOOP_BROKEN','TASK_PAUSED_BY_RUNTIME','OWNER_TASK_PAUSED'))
          AND (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?6 AND type='OWNER_TASK_PAUSED')=?7
          AND (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?6 AND type='TASK_STATE_CHANGED')=1+2*?7
          AND (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?6
               AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED')=?8
          AND (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?2 AND type='TECHNICAL_RECOVERY_DECISION')=1",
        (task, admission, &request, revision, settled, event, paused, attempts, strategy), |r| r.get(0))?;
    if !bound
        || automatic::has_unsettled_execution_effects(db, task)?
        || !domain::recovery_cancellations_tx(db, task)?.1.is_empty()
        || waits::projection_tx(db, task)?
            .iter()
            .any(|w| matches!(w["status"].as_str(), Some("open" | "ready" | "resuming")))
    {
        return Ok(false);
    }
    let Some(effects) = receipt["uncertainty"].as_array().filter(|e| !e.is_empty()) else {
        return Ok(false);
    };
    if !crate::lifecycle::effects::matches_history(db, task, settled, effects)? {
        return Ok(false);
    }
    // Packet validation requires RECOVERING. Roll back even the provisional
    // typed transition if authority changed or ordinary settlement refuses.
    db.execute_batch("SAVEPOINT prior_repair")?;
    let result = (|| -> CoreResult<bool> {
        automatic::require_processes_gone(db, task)?;
        if paused {
            domain::apply_tx(
                db,
                task,
                Command::Resume {
                    saved: TaskState::Recovering,
                    unknown: false,
                },
                Some(PENDING),
            )?;
        }
        let current = match strategy {
            automatic::TARGETED_REPAIR => {
                review::targeted_recovery_packet(db, task, revision, reason)?.as_ref()
                    == Some(&details["review_recovery"])
            }
            "reassign" => current_goal_review(db, task, revision, event, &details)?,
            _ => false,
        };
        if !current {
            return Ok(false);
        }
        settle_consultation_tx(
            db,
            task,
            event,
            ConsultationDecision::Retry,
            Some((admission, settled)),
        )?;
        Ok(owed(db, task)?.is_some_and(|o| {
            o.event > settled
                && o.evidence["strategy"] == strategy
                && o.evidence["switch_coordinator"] == (strategy == "reassign")
                && o.evidence["consultation_event"] == event
                && o.evidence["uncertainty"].is_null()
        }))
    })();
    if !matches!(result, Ok(true)) {
        db.execute_batch("ROLLBACK TO prior_repair")?;
    }
    db.execute_batch("RELEASE prior_repair")?;
    match result {
        Err(CoreError::Refused(_)) => Ok(false),
        result => result,
    }
}
