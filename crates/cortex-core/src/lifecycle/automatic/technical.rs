use super::{
    domain, event_tx, json, latest, owed, CoreError, CoreResult, TaskState, Transaction, Value,
    PENDING, TECHNICAL_CONSULTATION,
};
use crate::lifecycle::loop_guard::{self, History};
use rusqlite::{Connection, OptionalExtension};

const STARTED: &str = "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED";
const SETTLED: &str = "AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED";

pub enum ConsultationAdmission {
    Gone,
    Waiting,
    Interrupted(i64),
    Run(i64),
}

pub enum ConsultationDecision {
    AskOwner,
    Retry,
    Unavailable(&'static str),
}

#[allow(clippy::too_many_arguments)]
pub(in super::super) fn technical_question_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    reason: &str,
    history: &History,
    items: &[String],
    mut details: Value,
    text: &str,
    attempt: i64,
    ru: bool,
) -> CoreResult<TaskState> {
    if owed(db, task)?.is_some_and(|o| o.evidence["strategy"] == TECHNICAL_CONSULTATION) {
        return Ok(TaskState::Recovering);
    }
    let (state, _) = domain::task_tx(db, task)?;
    let earlier_retry: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>?3
          AND json_extract(payload_json,'$.loop_key')=?4 AND json_extract(payload_json,'$.decision')='retry')",
        (task, SETTLED, history.since, &history.key), |row| row.get(0),
    )?;
    // The existing planning and execution continuation may repair work. A check
    // with an unchanged failed environment needs a new observed prerequisite.
    let verifier_retry = matches!(
        details["verification_environment"]["reason"].as_str(),
        Some("program_not_found" | "not_executable" | "launch_unavailable")
    );
    details["strategy"] = json!(TECHNICAL_CONSULTATION);
    details["instruction"] = json!("Waiting for a technical recovery consultation");
    details["technical_stop"] = json!({"revision":revision,"reason":reason,"key":history.key,
        "items":items,"text":text,"attempt":attempt,"ru":ru,"original_state":state,"since":history.since,"loop_count":history.count,
        "recheck_verifier":verifier_retry && !earlier_retry, "previous_recovery":earlier_retry});
    event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
    domain::state_tx(db, task, TaskState::Recovering, Some(PENDING))?;
    Ok(TaskState::Recovering)
}

pub(super) fn status(db: &Connection, task: &str, event: i64) -> CoreResult<Value> {
    let (started, active): (i64, Option<i64>) = db.query_row(
        "SELECT count(*), max(id) FROM runtime_events WHERE task_id=?1 AND type=?2
          AND json_extract(payload_json,'$.continuation_event')=?3",
        (task, STARTED, event),
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let last = latest(db, task, SETTLED)?.filter(|(_, row)| row["continuation_event"] == event);
    let last_attempt = last.as_ref().and_then(|(_, row)| row["admission"].as_i64());
    Ok(
        json!({"attempts":started,"active":active.filter(|id| Some(*id)!=last_attempt),
        "not_before":last.as_ref().and_then(|(_, row)| row["not_before"].as_i64()),
        "last_reason":last.as_ref().and_then(|(_, row)| row["reason"].as_str())}),
    )
}

pub fn admit_consultation_tx(
    db: &Transaction<'_>,
    task: &str,
    event: i64,
) -> CoreResult<ConsultationAdmission> {
    let Some(owed) = owed(db, task)?
        .filter(|o| o.event == event && o.evidence["strategy"] == TECHNICAL_CONSULTATION)
    else {
        return Ok(ConsultationAdmission::Gone);
    };
    super::require_processes_gone(db, task)?;
    let state = &owed.evidence["technical_consultation"];
    if let Some(admission) = state["active"].as_i64() {
        return Ok(ConsultationAdmission::Interrupted(admission));
    }
    if state["not_before"]
        .as_i64()
        .is_some_and(|time| time > super::unix_now())
    {
        return Ok(ConsultationAdmission::Waiting);
    }
    let admission = event_tx(db, task, STARTED, json!({"continuation_event":event}))?;
    Ok(ConsultationAdmission::Run(admission))
}

/// A stop whose only outcome is the owner's decision (the no-progress guard): the
/// consultation may word the question but never retry the repeating work itself.
pub fn owner_decision_required(db: &Connection, task: &str, request: &str) -> CoreResult<bool> {
    Ok(consultation_admitted(db, task, request)?
        && owed(db, task)?.is_some_and(|o| o.evidence["no_progress"].is_object()))
}

pub fn consultation_admitted(db: &Connection, task: &str, request: &str) -> CoreResult<bool> {
    let Some((event, admission)) = request
        .strip_prefix("stop:")
        .and_then(|value| value.split_once(':'))
        .and_then(|(event, admission)| {
            Some((event.parse::<i64>().ok()?, admission.parse::<i64>().ok()?))
        })
    else {
        return Ok(false);
    };
    Ok(owed(db, task)?.is_some_and(|o| {
        o.event == event
            && o.evidence["strategy"] == TECHNICAL_CONSULTATION
            && o.evidence["technical_consultation"]["active"] == admission
    }))
}

/// Retire an exact open legacy runtime stop; answered rows and other authorities stay intact.
pub fn mediate_legacy_stop_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::WaitingUser {
        return Ok(false);
    }
    let row: Option<(String, String, String)> = db.query_row(
        "SELECT q.id,q.text,e.payload_json FROM pending_questions q
          JOIN runtime_events e ON e.task_id=q.task_id AND e.type='USER_QUESTION_REQUESTED'
           AND e.actor='runtime' AND json_extract(e.payload_json,'$.question_id')=q.id
         WHERE q.task_id=?1 AND q.status='open' AND q.assignment_ref IS NULL
           AND json_extract(e.payload_json,'$.revision')=?2
           AND json_extract(e.payload_json,'$.consultation_request') IS NULL
           AND coalesce(json_extract(e.payload_json,'$.asked_by'),'runtime')='runtime'
           AND ((q.dedup_key='runtime:stop:'||q.id AND json_extract(e.payload_json,'$.runtime_stop')=1)
             OR (q.dedup_key LIKE 'runtime:loop:%' AND json_type(e.payload_json,'$.runtime_loop')='object'))
           AND NOT EXISTS(SELECT 1 FROM pending_questions other WHERE other.task_id=q.task_id
             AND other.status='open' AND other.id!=q.id)
         ORDER BY e.id DESC LIMIT 1",
        (task, revision), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((question, former_text, raw)) = row else {
        return Ok(false);
    };
    let opening: Value = serde_json::from_str(&raw)?;
    let reason = opening["blocker"]
        .as_str()
        .filter(|reason| !reason.is_empty())
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let mut details = if let Some(expected) = opening["runtime_loop"]["continuation_event"].as_i64()
    {
        let Some((event, details)) = latest(db, task, "AUTOMATIC_CONTINUATION")? else {
            return Ok(false);
        };
        if event != expected || details["owner_question"].as_str() != Some(&question) {
            return Ok(false);
        }
        details
    } else {
        json!({"reason":reason,"revision":revision,"switch_coordinator":false})
    };
    let fallback_key = format!("legacy_runtime_stop:{question}");
    let key = opening["runtime_loop"]["key"]
        .as_str()
        .unwrap_or(&fallback_key);
    let history = loop_guard::history(db, task, key, false)?;
    let attempt = super::question_attempt(db, task, key)?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    let changed = db.execute(
        "UPDATE pending_questions SET status='superseded',answered_at=? WHERE task_id=? AND id=? AND status='open'",
        (crate::now(), task, &question),
    )?;
    if changed != 1 {
        return Ok(false);
    }
    details
        .as_object_mut()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?
        .remove("owner_question");
    details["legacy_question"] = json!(question);
    details["reason"] = json!(reason);
    event_tx(
        db,
        task,
        "RUNTIME_QUESTION_SUPERSEDED_FOR_MEDIATION",
        json!({"question_id":question,"revision":revision}),
    )?;
    technical_question_tx(
        db,
        task,
        revision,
        reason,
        &history,
        &[],
        details,
        &former_text,
        attempt,
        ru,
    )?;
    Ok(true)
}

/// The scoped channel may author only the actions valid for this exact stop.
pub fn consultation_question_actions(
    db: &Connection,
    task: &str,
    request: &str,
) -> CoreResult<Vec<&'static str>> {
    if !consultation_admitted(db, task, request)? {
        return Err(CoreError::Refused("technical_recovery_not_current"));
    }
    let owed = owed(db, task)?.ok_or(CoreError::Refused("technical_recovery_not_current"))?;
    let reason = owed.evidence["technical_stop"]["reason"]
        .as_str()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    Ok(super::loop_question_actions(&owed.evidence, reason).to_vec())
}

pub fn finish_consultation_tx(
    db: &Transaction<'_>,
    task: &str,
    event: i64,
    outcome: ConsultationDecision,
) -> CoreResult<()> {
    let Some(owed) = owed(db, task)?
        .filter(|o| o.event == event && o.evidence["strategy"] == TECHNICAL_CONSULTATION)
    else {
        return Ok(());
    };
    let consultation = &owed.evidence["technical_consultation"];
    let attempts = consultation["attempts"].as_i64().unwrap_or(1);
    let Some(admission) = consultation["active"].as_i64() else {
        return Ok(());
    };
    let mut details = owed.evidence;
    let stop = details
        .as_object_mut()
        .and_then(|o| o.remove("technical_stop"))
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let field = |key| {
        stop[key]
            .as_str()
            .ok_or(CoreError::Refused("automatic_evidence_missing"))
    };
    let number = |key| {
        stop[key]
            .as_i64()
            .ok_or(CoreError::Refused("automatic_evidence_missing"))
    };
    let revision = number("revision")?;
    if domain::task_tx(db, task)? != (TaskState::Recovering, revision) {
        return Ok(());
    }
    let key = field("key")?;
    let request = format!("stop:{event}:{admission}");
    super::require_processes_gone(db, task)?;
    let recorded = crate::channels::technical_recovery_result(db, task, &request)?;
    let recorded_decision = recorded.as_ref().map(|(decision, _)| decision.as_str());
    let authored = crate::channels::technical_recovery_question(db, task, &request)?;
    let guidance = recorded
        .as_ref()
        .map(|(_, reason)| crate::digest(loop_guard::normalize(reason).as_bytes()));
    let repeated: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>?3
          AND json_extract(payload_json,'$.loop_key')=?4 AND json_extract(payload_json,'$.decision')='retry'
          AND json_extract(payload_json,'$.guidance_digest')=?5)",
        (task, SETTLED, number("since")?, key, &guidance), |row| row.get(0),
    )?;
    let outcome = match outcome {
        ConsultationDecision::AskOwner
            if recorded_decision != Some("ask_owner") || authored.is_none() =>
        {
            ConsultationDecision::Unavailable("consultation_decision_unconfirmed")
        }
        ConsultationDecision::Retry if details["no_progress"].is_object() => {
            ConsultationDecision::Unavailable("consultation_owner_decision_required")
        }
        ConsultationDecision::Retry if recorded_decision != Some("retry") => {
            ConsultationDecision::Unavailable("consultation_decision_unconfirmed")
        }
        ConsultationDecision::Retry if repeated => {
            ConsultationDecision::Unavailable("consultation_same_approach")
        }
        ConsultationDecision::Retry => {
            if !super::settle_unknown_effects_tx(db, task)?.is_empty() {
                ConsultationDecision::Unavailable("consultation_effects_uncertain")
            } else {
                ConsultationDecision::Retry
            }
        }
        other => other,
    };
    let (decision, reason, retry) = match outcome {
        ConsultationDecision::AskOwner => ("ask_owner", None, None),
        ConsultationDecision::Retry => ("retry", None, None),
        ConsultationDecision::Unavailable(reason) => {
            let delay = (60_i64 << (attempts - 1).clamp(0, 5)).min(1_800);
            ("unavailable", Some(reason), Some(super::unix_now() + delay))
        }
    };
    event_tx(
        db,
        task,
        SETTLED,
        json!({"continuation_event":event,"admission":admission,
        "decision":decision,"loop_key":key,"reason":reason,"not_before":retry,"guidance_digest":guidance}),
    )?;
    match outcome {
        ConsultationDecision::AskOwner => {
            let items = serde_json::from_value::<Vec<String>>(stop["items"].clone())?;
            let mut history = loop_guard::history(db, task, key, false)?;
            history.count = number("loop_count")?;
            let wait_event = details["verification_environment"]["wait_event"].as_i64();
            details["strategy"] = json!("ask_owner");
            details["consultation_event"] = json!(event);
            super::runtime_question_tx(
                db,
                task,
                revision,
                field("reason")?,
                &history,
                &items,
                details,
                authored.ok_or(CoreError::Refused("technical_recovery_invalid_question"))?,
                &request,
                number("attempt")?,
            )?;
            if let Some(wait_event) = wait_event {
                let question: String = db.query_row(
                    "SELECT json_extract(payload_json,'$.owner_question') FROM runtime_events
                     WHERE task_id=?1 AND type='AUTOMATIC_CONTINUATION'
                       AND json_extract(payload_json,'$.consultation_event')=?2 ORDER BY id DESC LIMIT 1",
                    (task, event), |row| row.get(0),
                )?;
                let linked = db.execute(
                    "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.owner_question',?4)
                     WHERE task_id=?1 AND id=?2 AND type='VERIFICATION_ENVIRONMENT_WAIT'
                       AND json_extract(payload_json,'$.revision')=?3",
                    (task, wait_event, revision, question),
                )?;
                if linked != 1 {
                    return Err(CoreError::Refused("automatic_evidence_missing"));
                }
            }
        }
        ConsultationDecision::Retry => {
            details["strategy"] = json!("repair");
            details["instruction"] = json!(super::strategy_instruction("repair"));
            if details["path_observation"].is_object() || stop["recheck_verifier"] == true {
                details["pause_kind"] = json!(super::OBSTACLE_PAUSE);
                details["resume_state"] = stop["original_state"].clone();
            }
            if let Some((_, reason)) = recorded {
                details["consultation_guidance"] = json!(reason);
            }
            details["consultation_event"] = json!(event);
            event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
        }
        ConsultationDecision::Unavailable(_) => {}
    }
    Ok(())
}
