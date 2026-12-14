//! Final delivery decision after the technical ladder stops. The ordinary
//! coordinator authoring channel can propose one changed approach per owner
//! window, or ask about the missing input. The answer never grants permission.
use super::{domain, event_tx, CoreError, CoreResult, TaskState};
use crate::lifecycle::{loop_guard, question_routing};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub(crate) const KIND: &str = "technical_delivery_scope";
const CHANGED: &str = "DELIVERY_APPROACH_SELECTED";
const INPUT: &str = "RUNTIME_DELIVERY_INPUT_REQUESTED";

pub(crate) fn stage_tx(
    db: &Transaction<'_>,
    task: &str,
    history: &loop_guard::History,
    report: Value,
) -> CoreResult<TaskState> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state.terminal() || matches!(state, TaskState::Paused | TaskState::WaitingUser) {
        return Ok(state);
    }
    let since = loop_guard::window_start(db, task, &history.key, false)?;
    // The additional approach is shared across fingerprints and revisions.
    let used: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=? AND id>?)",
        (task, CHANGED, since),
        |r| r.get(0),
    )?;
    let mut facts = report;
    facts["task"] = json!(super::task_name(db, task)?);
    facts["since"] = json!(since);
    facts["language"] = json!(domain::task_language_tx(db, task)?);
    facts["revision"] = json!(revision);
    facts["loop_key"] = json!(history.key);
    let mut references: Vec<_> = facts["details"]["undelivered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["id"].as_str())
        .chain(
            facts["items"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        )
        .chain(
            facts["details"]["reports"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| o["reportId"].as_str()),
        )
        .filter(|s| !s.trim().is_empty() && s.chars().count() <= 120)
        .take(12)
        .map(str::to_owned)
        .collect();
    if references.is_empty() {
        references.push(super::task_name(db, task)?);
    }
    facts["references"] = json!(references);
    facts["instruction"] = json!("Identify a genuinely different available approach backed by the retained evidence, or ask about a concrete missing input, authority or scope decision. Never offer retry mechanics, waive review or treat an answer as permission.");
    let retry = !used
        && facts["reason"] != "completion_dropped_failed_check"
        && !facts["details"]["no_progress"].is_object();
    loop_guard::broken_tx(
        db,
        task,
        history,
        "stop",
        "delivery_decision",
        json!([]),
        json!({"stop":facts["reason"],"items":facts["items"],"changed_approach_available":retry}),
    )?;
    if state != TaskState::Planning {
        domain::apply_tx(
            db,
            task,
            crate::lifecycle::transition::task::Command::TechnicalPlanning,
            None,
        )?;
    }
    question_routing::stage(db, task, question_routing::Request {
        kind: KIND, facts,
        ordered_actions:&[
            ("specify_input","Identify the missing input or access boundary and how it can be supplied safely."),
            ("clarify_scope","Clarify the required result within the owner's authority. All mandatory gates remain in force."),
        ],
        required_literals: vec![],
        opening:json!({"coordinator":true,"delivery_input":true,"blocker":"delivery_input_required"}),
        retry,
    })?;
    Ok(TaskState::WaitingUser)
}

pub(crate) fn changed_approach(
    db: &Connection,
    task: &str,
    facts: &Value,
    proposal: &str,
) -> CoreResult<bool> {
    let since = facts["since"]
        .as_i64()
        .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
    let normalize = |text: &str| {
        text.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    let proposal = normalize(proposal);
    let grounded = facts["references"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|reference| {
            let reference = normalize(reference);
            proposal.contains(&reference)
                && proposal.replace(&reference, "").split_whitespace().count() >= 4
        });
    if !grounded
        || [
            "retry now",
            "retry again",
            "repeat the same",
            "try again",
            "повторить попытку",
        ]
        .iter()
        .any(|term| proposal.contains(term))
    {
        return Ok(false);
    }
    let mut earlier = db.prepare(
        "SELECT CASE WHEN type=?2 THEN '' ELSE json_extract(payload_json,'$.reason') END
         FROM runtime_events WHERE task_id=?1 AND id>?3 AND (type=?2 OR
           (type='TECHNICAL_RECOVERY_DECISION' AND json_extract(payload_json,'$.decision')='retry'
            AND json_extract(payload_json,'$.request') LIKE 'stop:%'))",
    )?;
    for prior in earlier.query_map((task, CHANGED, since), |r| r.get::<_, String>(0))? {
        let prior = prior?;
        if prior.is_empty() || normalize(&prior) == proposal {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn continue_tx(
    db: &Transaction<'_>,
    task: &str,
    key: &str,
    facts: &Value,
) -> CoreResult<()> {
    let (decision, reason) = crate::channels::technical_recovery_result(db, task, key)?
        .ok_or(CoreError::Refused("technical_recovery_not_current"))?;
    if decision != "retry" || !changed_approach(db, task, facts, &reason)? {
        return Err(CoreError::Refused("consultation_same_approach"));
    }
    // The usual resume transaction enforces termination and effect settlement.
    // A remaining process cannot strand an already committed routing decision.
    let selection = event_tx(
        db,
        task,
        CHANGED,
        json!({"request":key,"revision":facts["revision"],
        "loop_key":facts["loop_key"],"since":facts["since"],"reason":reason}),
    )?;
    let mut details = facts["details"].clone();
    if !details.is_object() {
        details = json!({});
    }
    details.as_object_mut().unwrap().remove("technical_stop");
    details["revision"] = facts["revision"].clone();
    details["reason"] = facts["reason"].clone();
    details["strategy"] = json!("repair");
    details["instruction"] = json!(super::strategy_instruction("repair"));
    details["consultation_guidance"] = json!(reason);
    details["delivery_approach_event"] = json!(selection);
    details["switch_coordinator"] = json!(false);
    event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
    domain::state_tx(db, task, TaskState::Recovering, Some(super::PENDING))
}

/// No author responded. Name the actual unmet work in a free-text request.
/// A distinct runtime opening keeps author attribution and the ordinary
/// answer channel without creating a coordinator decision or a consent.
pub(crate) fn input_tx(
    db: &Transaction<'_>,
    task: &str,
    basis: i64,
    facts: &Value,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::WaitingUser | TaskState::Planning)
        || facts["revision"] != revision
    {
        return Err(CoreError::Refused("owner_routing_question_not_current"));
    }
    let ru = domain::task_language_tx(db, task)? == "ru";
    let items = facts["details"]["undelivered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o["statement"].as_str());
    let mut subjects = Vec::new();
    for item in items.filter(|item| !item.trim().is_empty()) {
        let text = item.split_whitespace().collect::<Vec<_>>().join(" ");
        if !subjects.contains(&text) {
            subjects.push(text);
        }
        if subjects.len() == 3 {
            break;
        }
    }
    if subjects.is_empty() {
        subjects.push(super::task_name(db, task)?);
    }
    let subject = subjects
        .iter()
        .map(|item| format!("• {item}"))
        .collect::<Vec<_>>()
        .join("\n");
    let (question, description) = if ru {
        ("Какой результат нужен по указанным ниже пунктам с учётом ваших ограничений и какие данные можно использовать?",
        format!("Осталось выполнить или подтвердить следующие пункты.\n{subject}\n\nУточните ожидаемый результат или укажите источник данных. Прежние ограничения сохраняются. Разрешения запрашиваются отдельно. Не присылайте пароли."))
    } else {
        ("What result should we deliver for the items below within your existing constraints, and which inputs can we use?",
        format!("These items still need completion or confirmation.\n{subject}\n\nClarify the expected result or name an available source. Existing restrictions remain in force. Permissions are requested separately. Do not send passwords."))
    };
    let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
    db.execute(
        "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
         VALUES (?,?,?,?,'[]','open',?)",
        (
            &id,
            task,
            format!("delivery-input:{basis}"),
            &question,
            crate::now(),
        ),
    )?;
    let mut opening = json!({"question_id":id,"question":question,"description":description,
        "options":[],"asked_by":"runtime","delivery_input":true,"basis":basis,
        "resume_state":"PLANNING","revision":revision,"blocker":"delivery_input_required"});
    crate::workspace::anchor_conversation_decision_tx(db, task, &mut opening)?;
    event_tx(db, task, INPUT, opening)?;
    domain::state_tx(
        db,
        task,
        TaskState::WaitingUser,
        Some("delivery_input_required"),
    )
}

/// Upgrade only an exact, still-current runtime pause for undelivered work.
/// Owner pauses, outstanding waits and changes since the report always win.
pub fn route_prior_exhaustion_tx(db: &Transaction<'_>, task: &str, pause: i64) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Paused {
        return Ok(false);
    }
    let Some(saved) = domain::pause_saved_tx(db, task)? else {
        return Ok(false);
    };
    if saved["initiator"] != "runtime"
        || saved["runtimePause"] != pause
        || saved["previous"] != "PLANNING"
        || saved["resumeState"] != "PLANNING"
        || !saved["blocker"].is_null()
        || saved["waitIds"] != json!([])
        || saved["questionIds"] != json!([])
    {
        return Ok(false);
    }
    let raw = db.query_row(
        "SELECT e.payload_json FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.id=?2 AND e.task_id=?1 AND e.actor='runtime' AND e.type='TASK_PAUSED_BY_RUNTIME'
           AND t.blocker IS NULL AND json_extract(e.payload_json,'$.state')='PLANNING'
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND json_extract(e.payload_json,'$.situation')='loop_exhausted'
           AND json_extract(e.payload_json,'$.reason')='goal_not_met'
           AND json_extract(e.payload_json,'$.decided_by')='runtime'
           AND NOT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open')
           AND (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?2
                AND type IN ('OWNER_TASK_PAUSED','OWNER_TASK_RESUMED','USER_STEERING','TASK_REOPENED',
                    'USER_ANSWER_RECEIVED','TASK_PAUSED_BY_RUNTIME','TASK_STATE_CHANGED'))=2
           AND EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?2 AND type='TASK_STATE_CHANGED'
                AND json_extract(payload_json,'$.previous')='PLANNING' AND json_extract(payload_json,'$.state')='PAUSED')",
        (task,pause),|r|r.get::<_,String>(0)).optional()?;
    let Some(raw) = raw else { return Ok(false) };
    let report: Value = serde_json::from_str(&raw)?;
    let details = &report["evidence"]["details"];
    if details["undelivered"].as_array().is_none_or(|a| {
        a.is_empty()
            || a.iter()
                .any(|o| o["statement"].as_str().is_none_or(|s| s.trim().is_empty()))
    }) || super::effects::assess(db, task, super::Purpose::Audit)?
        == super::effects::Verdict::Blocked
        || !domain::recovery_cancellations_tx(db, task)?.1.is_empty()
    {
        return Ok(false);
    }
    let Some(plan) = crate::lifecycle::plan::task_outcomes(db, task)? else {
        return Ok(false);
    };
    if details["undelivered"].as_array().unwrap().iter().any(|o| {
        !plan
            .iter()
            .any(|p| p["id"] == o["id"] && p["statement"] == o["statement"])
    }) {
        return Ok(false);
    }
    match super::require_processes_gone(db, task) {
        Err(CoreError::Refused("lost_worker_termination_unconfirmed")) => return Ok(false),
        other => other?,
    }
    domain::apply_tx(
        db,
        task,
        crate::lifecycle::transition::task::Command::UpgradePause,
        None,
    )?;
    input_tx(
        db,
        task,
        pause,
        &json!({"revision":revision,"details":details}),
    )?;
    Ok(true)
}
