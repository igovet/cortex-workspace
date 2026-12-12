use super::{
    domain, event_tx, json, latest, owed, CoreError, CoreResult, TaskState, Transaction, Value,
    PENDING, TECHNICAL_CONSULTATION,
};
use crate::lifecycle::loop_guard::{self, History};
use rusqlite::{Connection, OptionalExtension};

const STARTED: &str = "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED";
const SETTLED: &str = "AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED";
/// Retries the technical consultation may grant one loop (since its window started)
/// before the next exhaustion of the same loop pauses the task without another
/// consultation.
pub const CONSULTATION_RETRY_LIMIT: i64 = 2;
/// Consultation attempts of one stop that ended without a decision (`unavailable`)
/// after which the runtime stops retrying it and pauses the task itself.
pub const CONSULTATION_ATTEMPT_LIMIT: i64 = 4;

pub(super) fn coordinator_cannot_continue(reason: &str, details: &Value) -> bool {
    matches!(
        reason,
        "consultation_no_plan"
            | "coordinator_no_progress_limit"
            | "coordinator_session_start_failed"
            | "native_progress_limit"
            | "native_turn_degenerate"
            | "replan_limit_requires_user_input"
    ) || details["initial_planning"] == true
        || super::interruption_question(details)
}

pub(in crate::lifecycle) fn is_coordinator_question(payload: &Value) -> bool {
    let recovery = &payload["runtime_loop"];
    payload["asked_by"] == "runtime"
        && recovery["coordinator_recovery"] == true
        && recovery["continuation_event"].as_i64().is_some()
        && payload["resume_state"] == TaskState::Recovering.as_str()
        && payload["option_ids"] == json!(super::INTERRUPTION_OPTIONS)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn coordinator_question_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    reason: &str,
    history: &History,
    mut evidence: Value,
    explanation: Option<&str>,
    authored: Option<crate::channels::TechnicalRecoveryQuestion>,
) -> CoreResult<TaskState> {
    if domain::task_tx(db, task)?.0 == TaskState::WaitingUser {
        return Ok(TaskState::WaitingUser);
    }
    let ru = domain::task_language_tx(db, task)? == "ru";
    let blocker = match reason {
        "consultation_no_plan" if ru => "После шага консультации координатор завершил попытку без принятого плана.".to_owned(),
        "consultation_no_plan" => "After the consultation step, the coordinator ended the attempt without an accepted plan.".to_owned(),
        _ => domain::owner_readable_blocker(reason, ru),
    };
    let question = if ru { "Как продолжить задачу?" } else { "How should the task continue?" };
    let mut description = if ru {
        format!("Автоматическое восстановление не помогло. Причина — {blocker}")
    } else {
        format!("Automatic recovery could not continue. Reason — {blocker}")
    };
    for detail in explanation.into_iter().chain(authored.as_ref().map(|question| {
        question.description.as_deref().unwrap_or(&question.text)
    })) {
        description.push_str("\n\n");
        description.push_str(detail);
    }
    let details = if ru {
        ["Сразу начать новую попытку с сохранённого состояния.",
         "Подготовить другой план с учётом уже выполненной работы и вашего комментария.",
         "Начать новую попытку через 30 минут."]
    } else {
        ["Start a new attempt now from the retained state.",
         "Prepare a different plan using the retained work and any direction you add.",
         "Start a new attempt in 30 minutes."]
    };
    let actions = super::INTERRUPTION_OPTIONS;
    let options = authored.map_or_else(
        || ["Retry now", "Make a different plan", "Retry in 30 minutes"]
            .into_iter().zip(details).enumerate()
            .map(|(index, (label, detail))| json!({"label":label,"detail":detail,"recommended":index==1}))
            .collect::<Vec<_>>(),
        |question| question.stored_options(),
    );
    let labels: Vec<_> = options.iter().filter_map(super::waits::option_label).collect();
    let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
    db.execute(
        "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
         VALUES (?,?,?,?,?,'open',?)",
        (&id, task, format!("runtime:loop:{id}"), question, json!(options).to_string(), crate::now()),
    )?;
    if let Some(fields) = evidence.as_object_mut() {
        fields.remove("technical_stop");
        fields.remove("technical_consultation");
    }
    evidence["reason"] = json!(reason);
    evidence["strategy"] = json!("repair");
    evidence["instruction"] = json!(super::strategy_instruction("repair"));
    evidence["switch_coordinator"] = json!(false);
    evidence["owner_question"] = json!(id);
    evidence["authored_option_labels"] = json!(labels);
    evidence["authored_option_ids"] = json!(actions);
    let continuation = event_tx(db, task, "AUTOMATIC_CONTINUATION", evidence)?;
    loop_guard::broken_tx(db, task, history, "stop", "ask_owner", json!([]),
        json!({"stop":reason,"question_id":id,"continuation_event":continuation}))?;
    super::waits::record_question_scope_tx(db, task, &id, None, Some(&description))?;
    event_tx(db, task, "USER_QUESTION_REQUESTED", json!({
        "question_id":id,"question":question,"description":description,
        "options":labels,"option_ids":actions,
        "recommended":options.iter().position(|option| option["recommended"]==true).map(|i| i+1),
        "resume_state":TaskState::Recovering.as_str(),"revision":revision,"blocker":reason,
        "asked_by":"runtime","runtime_loop":{"key":history.key,"stop":reason,
            "coordinator_recovery":true,"continuation_event":continuation},
    }))?;
    domain::state_tx(db, task, TaskState::WaitingUser, Some(reason))?;
    Ok(TaskState::WaitingUser)
}

/// Every strategy for this loop is used up: the runtime pauses the task itself with a
/// recorded report ([`crate::lifecycle::runtime_pause`]) instead of asking the owner.
/// A fresh `repair` continuation is recorded first, so the owner's Resume (or message)
/// starts a new round of the ladder from a new plan; the loop is recorded broken with
/// the action `runtime_pause`.
#[allow(clippy::too_many_arguments)]
fn exhausted_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    reason: &str,
    history: &History,
    items: &[String],
    mut details: Value,
    stop_text: &str,
    consultation: Value,
) -> CoreResult<TaskState> {
    let ru = domain::task_language_tx(db, task)? == "ru";
    let mut tried: Vec<String> = super::tried_strategies(db, task, history, ru)?
        .into_iter()
        .map(str::to_owned)
        .collect();
    let consulted: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>?3
          AND json_extract(payload_json,'$.loop_key')=?4",
        (task, SETTLED, history.since, &history.key),
        |row| row.get(0),
    )?;
    if consulted > 0 {
        tried.push(if ru {
            format!("техническая консультация ({consulted})")
        } else {
            format!("technical recovery consultation ({consulted})")
        });
    }
    if details["no_progress"].is_object() {
        let cycles = details["no_progress"]["cycles"].as_i64().unwrap_or(2);
        tried.push(if ru {
            format!("{cycles} циклов исправления и проверки")
        } else {
            format!("{cycles} repair and verification cycles")
        });
    }
    let mut blocked = domain::owner_readable_blocker(reason, ru);
    let detail: Vec<String> = items
        .iter()
        .take(2)
        .map(|i| i.chars().take(120).collect())
        .collect();
    if !detail.is_empty() {
        blocked.push_str(&format!(" ({})", detail.join("; ")));
    }
    if coordinator_cannot_continue(reason, &details) {
        details["consultation"] = consultation;
        return coordinator_question_tx(db, task, revision, reason, history, details, Some(stop_text), None);
    }
    let resume_state = details["resume_state"].clone();
    for key in ["owner_question", "technical_stop", "technical_consultation"] {
        if let Some(object) = details.as_object_mut() {
            object.remove(key);
        }
    }
    details["strategy"] = json!("repair");
    details["instruction"] = json!(super::strategy_instruction("repair"));
    details["switch_coordinator"] = json!(false);
    details["runtime_pause"] = json!(true);
    if details["path_observation"].is_object() {
        details["pause_kind"] = json!(super::OBSTACLE_PAUSE);
        details["resume_state"] = resume_state;
    }
    let continuation = event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
    domain::state_tx(db, task, TaskState::Recovering, Some(PENDING))?;
    loop_guard::broken_tx(
        db,
        task,
        history,
        "stop",
        "runtime_pause",
        json!([]),
        json!({"stop":reason,"items":items,"continuation_event":continuation}),
    )?;
    crate::lifecycle::runtime_pause::pause_tx(
        db,
        task,
        crate::lifecycle::runtime_pause::Report {
            situation: "loop_exhausted".into(),
            reason: reason.into(),
            node: String::new(),
            tried,
            blocked,
            evidence: json!({"loop_key":history.key,"loop_count":history.count,
                "revision":revision,"items":items,"stop_text":stop_text,
                "continuation_event":continuation,"consultation":consultation}),
        },
    )?;
    Ok(domain::task_tx(db, task)?.0)
}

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
    let retries: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>?3
          AND json_extract(payload_json,'$.loop_key')=?4 AND json_extract(payload_json,'$.decision')='retry'",
        (task, SETTLED, history.since, &history.key), |row| row.get(0),
    )?;
    let earlier_retry = retries > 0;
    // The no-progress guard leaves the consultation nothing to retry, and a loop whose
    // consultation already granted its retries has no strategy left: the runtime pauses
    // the task itself instead of another consultation or an owner question.
    if details["no_progress"].is_object() || retries >= CONSULTATION_RETRY_LIMIT {
        return exhausted_tx(
            db,
            task,
            revision,
            reason,
            history,
            items,
            details,
            text,
            json!({"retries":retries,"attempt":attempt}),
        );
    }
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
           AND coalesce(json_extract(e.payload_json,'$.runtime_loop.coordinator_recovery'),0)=0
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
            // The consultation found nothing more to try. Its wording becomes part of
            // the runtime's pause report; the owner is not asked a process question.
            let items = serde_json::from_value::<Vec<String>>(stop["items"].clone())?;
            let mut history = loop_guard::history(db, task, key, false)?;
            history.count = number("loop_count")?;
            let authored =
                authored.ok_or(CoreError::Refused("technical_recovery_invalid_question"))?;
            details["consultation_event"] = json!(event);
            if coordinator_cannot_continue(field("reason")?, &details) {
                coordinator_question_tx(db, task, revision, field("reason")?, &history,
                    details, Some(field("text")?), Some(authored))?;
                return Ok(());
            }
            exhausted_tx(
                db,
                task,
                revision,
                field("reason")?,
                &history,
                &items,
                details,
                field("text")?,
                json!({"event":event,"decision":"ask_owner","assessment":authored.text}),
            )?;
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
        ConsultationDecision::Unavailable(reason) if attempts >= CONSULTATION_ATTEMPT_LIMIT => {
            // The consultation could not decide after its bounded attempts: the
            // runtime stops retrying it and pauses the task with its report.
            let items = serde_json::from_value::<Vec<String>>(stop["items"].clone())?;
            let mut history = loop_guard::history(db, task, key, false)?;
            history.count = number("loop_count")?;
            details["consultation_event"] = json!(event);
            exhausted_tx(
                db,
                task,
                revision,
                field("reason")?,
                &history,
                &items,
                details,
                field("text")?,
                json!({"event":event,"decision":"unavailable","reason":reason,"attempts":attempts}),
            )?;
        }
        ConsultationDecision::Unavailable(_) => {}
    }
    Ok(())
}
