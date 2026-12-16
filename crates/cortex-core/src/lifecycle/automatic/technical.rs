use super::{
    domain, event_tx, json, latest, owed, CoreError, CoreResult, TaskState, Transaction, Value,
    PENDING, TECHNICAL_CONSULTATION,
};
use crate::lifecycle::loop_guard::{self, History};
use rusqlite::{Connection, OptionalExtension};

mod upgrade;
pub use upgrade::recover_targeted_decision_tx;

const STARTED: &str = "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED";
const SETTLED: &str = "AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED";
/// Retries the technical consultation may grant one loop (since its window started)
/// before the next exhaustion routes a delivery decision.
pub const CONSULTATION_RETRY_LIMIT: i64 = 2;
/// Consultation attempts of one stop that ended without a decision (`unavailable`)
/// before the runtime ends the consultation.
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

/// End the technical ladder without selecting an implicit repair. Outstanding
/// effects and checkout rechecks preserve their original recovery barriers.
/// Otherwise the coordinator must resolve the delivery decision.
#[allow(clippy::too_many_arguments)]
fn exhausted_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    reason: &str,
    history: &History,
    items: &[String],
    details: Value,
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
    // A path observation stopped the driver before the phase could run. Keep
    // its revision-bound obstacle for Resume, which checks process exits and
    // effects before re-entering the phase. Never reuse the settled consultation.
    let reconcile = details["uncertainty"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
        || super::effects::assess(db, task, super::Purpose::Recovery)?
            == super::effects::Verdict::Blocked
        || !domain::recovery_cancellations_tx(db, task)?.1.is_empty();
    let recheck = reason == "project_unobservable_too_many_paths"
        && details["path_observation"].is_object()
        && details["revision"] == revision
        && matches!(
            details["resume_state"].as_str(),
            Some(
                "PLAN_READY"
                    | "EXECUTING"
                    | "ANSWER_READY"
                    | "REVIEWING"
                    | "VERIFYING"
                    | "RECONCILING"
            )
        );
    // Pending cancellations and unknown effects also need the ordinary
    // settlement path before a new planning turn can be dispatched.
    if recheck || reconcile {
        let phase = if recheck && !reconcile {
            details["resume_state"].clone()
        } else {
            json!("PLANNING")
        };
        event_tx(
            db,
            task,
            "AUTOMATIC_PAUSED",
            json!({"reason":reason,"revision":revision,"runtime_pause":true,
                "pause_kind":super::OBSTACLE_PAUSE,"resume_state":phase,
                "uncertainty":details["uncertainty"],"reports":details["reports"],"events":details["events"],
                "path_observation":details["path_observation"],"strategy":"retry_unblocked",
                "instruction":super::strategy_instruction("retry_unblocked"),"switch_coordinator":false}),
        )?;
        domain::state_tx(db, task, TaskState::Recovering, Some(super::PAUSED))?;
    } else if reason != "project_unobservable_too_many_paths"
        && reason != crate::lifecycle::no_progress::BLOCKER
    {
        return super::delivery::stage_tx(
            db,
            task,
            history,
            json!({
                "reason":reason,"items":items,"tried":tried,"blocked":blocked,
                "consultation":consultation,"details":details,"stop_text":stop_text
            }),
        );
    } else {
        domain::apply_tx(
            db,
            task,
            crate::lifecycle::transition::task::Command::TechnicalPlanning,
            None,
        )?;
    }
    loop_guard::broken_tx(
        db,
        task,
        history,
        "stop",
        "runtime_pause",
        json!([]),
        json!({"stop":reason,"items":items,"decision":"pause"}),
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
                "consultation":consultation,"details":details}),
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
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND id>?3
          AND json_extract(payload_json,'$.loop_key')=?4 AND (
            (type=?2 AND json_extract(payload_json,'$.decision')='retry')
            OR (type='AUTOMATIC_CONTINUATION' AND json_extract(payload_json,'$.strategy')='reconcile_effects'))",
        (task, SETTLED, history.since, &history.key), |row| row.get(0),
    )?;
    let strategy_retries: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>?3
         AND json_extract(payload_json,'$.loop_key')=?4 AND json_extract(payload_json,'$.decision')='retry'
         AND json_extract(payload_json,'$.strategy_owner')='coordinator'",
        (task, SETTLED, history.since, &history.key), |row| row.get(0))?;
    let total_retries = retries;
    let retries = if details["strategy_owner"] == "coordinator" {
        total_retries
    } else {
        total_retries - strategy_retries
    };
    let earlier_retry = retries > 0;
    // Verification loops admit a single changed strategy before pausing.
    let coordinator_recovery = coordinator_cannot_continue(reason, &details);
    let strategy_choice = details["strategy_owner"] == "coordinator";
    // The first automatic repair (or a legacy forced consultation) already
    // consumed one attempt. A coordinator-led recovery counts every
    // attempt here, including its first decision in the current window.
    let coordinator_first = db.query_row(
        "SELECT coalesce((SELECT json_extract(payload_json,'$.rung')='coordinator_decision'
             FROM runtime_events WHERE task_id=?1 AND type='LOOP_OBSERVED' AND id>?2
               AND json_extract(payload_json,'$.key')=?3 ORDER BY id LIMIT 1),0)",
        (task, history.since, &history.key),
        |row| row.get::<_, bool>(0),
    )?;
    let total_limit =
        super::STRATEGIES.len() as i64 + CONSULTATION_RETRY_LIMIT - i64::from(!coordinator_first);
    let retry_limit = if reason == crate::lifecycle::no_progress::BLOCKER {
        1
    } else if strategy_choice {
        total_limit
    } else {
        CONSULTATION_RETRY_LIMIT.min((total_limit - strategy_retries).max(0))
    };
    // Once every changed strategy for these outcomes has been tried, an
    // unscoped technical retry would silently restore the default repair.
    // The delivery route still permits its one evidence-bound new approach.
    let delivery_exhausted = reason == "goal_not_met"
        && details["strategy_change_required"].is_object()
        && !strategy_choice;
    if retries >= retry_limit
        || delivery_exhausted
        || (!strategy_choice && !coordinator_recovery && details["no_progress"].is_object())
    {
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
    details["reason"] = json!(reason);
    details["strategy"] = json!(TECHNICAL_CONSULTATION);
    details["instruction"] = json!("Waiting for a technical recovery consultation");
    details["technical_stop"] = json!({"revision":revision,"reason":reason,"key":history.key,
        "items":items,"text":text,"attempt":attempt,"ru":ru,"original_state":state,"since":history.since,"loop_count":history.count,
        "recheck_verifier":verifier_retry && !earlier_retry, "previous_recovery":earlier_retry, "coordinator_recovery":coordinator_recovery});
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
    // A command may still be running. Other uncertain effects can be handed to
    // this decision-only consultation, then reconciled before any strategy runs.
    if super::effects::assess(db, task, super::effects::Purpose::CommandSettlement)?
        == super::effects::Verdict::Blocked
    {
        return Ok(ConsultationAdmission::Waiting);
    }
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
    if state["last_reason"] == "consultation_effects_uncertain"
        && state["attempts"].as_i64().is_some_and(|n| n > 0)
    {
        let (settlement, prior) = latest(db, task, SETTLED)?
            .filter(|(_, row)| {
                row["continuation_event"] == event && row["decision"] == "unavailable"
            })
            .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
        let mut effects = prior["uncertainty"]
            .as_array()
            .cloned()
            .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
        super::effects::retain_current(db, task, &mut effects)?;
        let command = |v: &Value| {
            matches!(
                v["operation"].as_str(),
                Some("command_run" | "outside_command")
            )
        };
        // A decision-only session cannot settle a command. Hand the facts to
        // ordinary planning once, without executing the rejected strategy.
        // Resume re-reads all command receipts, including any later exits.
        if effects.iter().any(command) {
            let stop = &owed.evidence["technical_stop"];
            let (_, revision) = domain::task_tx(db, task)?;
            if stop["revision"] != revision || stop["key"] != prior["loop_key"] {
                return Err(CoreError::Refused("automatic_evidence_missing"));
            }
            if super::has_unsettled_execution_effects(db, task)?
                || super::waits::holds_automatic_continuation(db, task)?
                || db.query_row("SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
                    [task], |row| row.get::<_,bool>(0))?
            {
                return Ok(ConsultationAdmission::Waiting);
            }
            event_tx(
                db,
                task,
                "AUTOMATIC_CONTINUATION",
                json!({
                    "strategy":"reconcile_effects","switch_coordinator":false,
                    "reason":"native_outside_outcome_unknown","process_reason":stop["reason"],
                    "revision":revision,"loop_key":stop["key"],"loop":owed.evidence["loop"],
                    "consultation_event":event,"consultation_settlement":settlement,
                    "events":owed.evidence["events"],"reports":owed.evidence["reports"],
                    "uncertain":true,"uncertainty":effects,
                    "instruction":"First reconcile the uncertain effects from existing files, reports and receipts. Do not replay an uncertain command. Preserve completed work and mandatory checks. Ask a concrete question only if an owner decision is indispensable."
                }),
            )?;
            return Ok(ConsultationAdmission::Waiting);
        }
    }
    let admission = event_tx(db, task, STARTED, json!({"continuation_event":event}))?;
    Ok(ConsultationAdmission::Run(admission))
}

/// A genuine work decision retains its owner route. Coordinator recovery itself
/// never needs the owner to authorize another attempt at the original request.
pub fn owner_decision_required(db: &Connection, task: &str, request: &str) -> CoreResult<bool> {
    Ok(consultation_admitted(db, task, request)?
        && owed(db, task)?.is_some_and(|o| {
            o.evidence["strategy_owner"] != "coordinator"
                && !coordinator_recovery(&o.evidence)
                && o.evidence["no_progress"].is_object()
        }))
}

pub fn coordinator_recovery(evidence: &Value) -> bool {
    let stop = &evidence["technical_stop"];
    stop["coordinator_recovery"] == true
        || stop["reason"]
            .as_str()
            .is_some_and(|reason| coordinator_cannot_continue(reason, evidence))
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
    // A coordinator-authored recovery card from an earlier build may only ask
    // for another attempt at the same work. Its exact continuation is checked
    // above. Ordinary work questions have no runtime_loop and are never retired.
    if opening["asked_by"] == "coordinator"
        && (!opening["consultation_request"]
            .as_str()
            .is_some_and(|r| r.starts_with("stop:"))
            || !coordinator_cannot_continue(reason, &details))
    {
        return Ok(false);
    }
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
    let summary = opening["description"].as_str().unwrap_or(&former_text);
    technical_question_tx(
        db,
        task,
        revision,
        reason,
        &history,
        &[],
        details,
        summary,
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

/// A stop fingerprint masks volatile observations. In a proposed remedy,
/// paths, case, versions, ports and object IDs can be the change itself.
fn guidance_digest(strategy: &str, reason: &str) -> String {
    let words = reason.split_whitespace().collect::<Vec<_>>();
    crate::digest(
        json!(["recovery-guidance-v2", strategy, words])
            .to_string()
            .as_bytes(),
    )
}

fn repeated_guidance(
    db: &Connection,
    task: &str,
    since: i64,
    key: &str,
    strategy: &str,
    reason: &str,
    digest: &str,
) -> CoreResult<bool> {
    // Older settlements used either a masked reason alone (implicit repair)
    // or the selected strategy plus that reason. Resolve possible collisions
    // against the authenticated decision for that exact stop and admission.
    let masked = loop_guard::normalize(reason);
    let legacy = crate::digest(format!("{strategy}|{masked}").as_bytes());
    let implicit = (strategy == "repair").then(|| crate::digest(masked.as_bytes()));
    let mut statement = db.prepare(
        "SELECT json_extract(payload_json,'$.guidance_digest'),
                json_extract(payload_json,'$.continuation_event'),json_extract(payload_json,'$.admission')
         FROM runtime_events WHERE task_id=?1 AND type=?2 AND id>?3
          AND json_extract(payload_json,'$.loop_key')=?4 AND json_extract(payload_json,'$.decision')='retry'
          AND json_extract(payload_json,'$.guidance_digest') IN (?5,?6,?7)",
    )?;
    let rows = statement.query_map(
        (task, SETTLED, since, key, digest, legacy, implicit),
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        },
    )?;
    for row in rows {
        let (previous, event, admission) = row?;
        if previous == digest {
            return Ok(true);
        }
        // A digest-only historical entry cannot establish a changed approach.
        let Some((event, admission)) = event.zip(admission) else {
            return Ok(true);
        };
        let request = format!("stop:{event}:{admission}");
        let Some((decision, prior)) =
            crate::channels::technical_recovery_result(db, task, &request)?
        else {
            return Ok(true);
        };
        let prior_strategy = crate::channels::technical_recovery_strategy(db, task, &request)?;
        if decision != "retry"
            || guidance_digest(prior_strategy.as_deref().unwrap_or("repair"), &prior) == digest
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn finish_consultation_tx(
    db: &Transaction<'_>,
    task: &str,
    event: i64,
    outcome: ConsultationDecision,
) -> CoreResult<()> {
    settle_consultation_tx(db, task, event, outcome, None)
}

fn settle_consultation_tx(
    db: &Transaction<'_>,
    task: &str,
    event: i64,
    outcome: ConsultationDecision,
    supersedes: Option<(i64, i64)>,
) -> CoreResult<()> {
    let Some(owed) = owed(db, task)?
        .filter(|o| o.event == event && o.evidence["strategy"] == TECHNICAL_CONSULTATION)
    else {
        return Ok(());
    };
    let consultation = &owed.evidence["technical_consultation"];
    let attempts = consultation["attempts"].as_i64().unwrap_or(1);
    let admission = match (consultation["active"].as_i64(), supersedes) {
        (Some(id), None) | (None, Some((id, _))) => id,
        _ => return Ok(()),
    };
    let coordinator_recovery = coordinator_recovery(&owed.evidence);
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
    let selected_strategy = crate::channels::technical_recovery_strategy(db, task, &request)?;
    let authored = crate::channels::technical_recovery_question(db, task, &request)?;
    // A restart may settle a recorded decision without another tool call.
    // Only an unscoped technical diagnosis permits an implicit repair.
    let strategy_confirmed = if details["strategy_owner"] == "coordinator" {
        selected_strategy.as_deref().is_some_and(|chosen| {
            details["available_recovery_strategies"]
                .as_array()
                .is_some_and(|offered| offered.iter().any(|value| value == chosen))
        })
    } else {
        selected_strategy.is_none()
    };
    let strategy = selected_strategy.as_deref().unwrap_or("repair");
    let guidance = recorded
        .as_ref()
        .map(|(_, reason)| guidance_digest(strategy, reason));
    let repeated = match (&recorded, &guidance) {
        (Some((decision, reason)), Some(digest)) if decision == "retry" => {
            repeated_guidance(db, task, number("since")?, key, strategy, reason, digest)?
        }
        _ => false,
    };
    let mut uncertainty = Vec::new();
    let outcome = match outcome {
        ConsultationDecision::AskOwner if coordinator_recovery => {
            ConsultationDecision::Unavailable("coordinator_recovery_is_runtime_owned")
        }
        ConsultationDecision::AskOwner
            if recorded_decision != Some("ask_owner") || authored.is_none() =>
        {
            ConsultationDecision::Unavailable("consultation_decision_unconfirmed")
        }
        ConsultationDecision::Retry
            if details["strategy_owner"] != "coordinator"
                && !coordinator_recovery
                && details["no_progress"].is_object() =>
        {
            ConsultationDecision::Unavailable("consultation_owner_decision_required")
        }
        ConsultationDecision::Retry
            if recorded_decision != Some("retry") || !strategy_confirmed =>
        {
            ConsultationDecision::Unavailable("consultation_decision_unconfirmed")
        }
        ConsultationDecision::Retry if repeated => {
            ConsultationDecision::Unavailable("consultation_same_approach")
        }
        ConsultationDecision::Retry => {
            uncertainty = super::settle_unknown_effects_tx(db, task)?;
            if !uncertainty.is_empty() {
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
            let next = (attempts < CONSULTATION_ATTEMPT_LIMIT).then(|| super::unix_now() + delay);
            ("unavailable", Some(reason), next)
        }
    };
    let mut receipt = json!({"continuation_event":event,"admission":admission,
        "decision":decision,"loop_key":key,"reason":reason,"not_before":retry,"guidance_digest":guidance,
        "uncertainty":uncertainty,"strategy_owner":details["strategy_owner"]});
    if let Some((_, prior)) = supersedes {
        if decision != "retry" {
            return Ok(());
        }
        receipt["supersedes"] = json!(prior);
    }
    let settlement = event_tx(db, task, SETTLED, receipt)?;
    if coordinator_recovery && attempts == 1 && retry.is_some() {
        let message = if stop["ru"] == true {
            "Cortex восстанавливает работу координатора. Сохранённые результаты и исходная задача остаются в силе; после задержки координатор получит причину остановки для нового плана."
        } else {
            "Cortex is recovering the coordinator. The original request and retained results remain in force; after a cooldown the coordinator receives the stop evidence to revise the remaining work."
        };
        crate::workspace::record_conversation_update_tx(
            db,
            task,
            &json!({"sessionUpdate":crate::lifecycle::runtime_pause::NOTICE,
                "noticeEventId":settlement.to_string(),"text":message}),
            &crate::now(),
        )?;
    }
    if matches!(outcome, ConsultationDecision::Unavailable(_))
        && attempts < CONSULTATION_ATTEMPT_LIMIT
    {
        return Ok(());
    }
    // A prior admission may already have settled synchronous effects as
    // unknown. Carry that exact stop's evidence into the next real turn;
    // a complete settlement receipt is not a successful effect.
    let mut statement = db.prepare(
        "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
             AND json_extract(payload_json,'$.continuation_event')=?3 ORDER BY id",
    )?;
    for raw in statement.query_map((task, SETTLED, event), |r| r.get::<_, String>(0))? {
        let prior: Value = serde_json::from_str(&raw?)?;
        if let Some(effects) = prior["uncertainty"].as_array() {
            for effect in effects {
                if !uncertainty.contains(effect)
                    && !super::effects::retired_or_resolved(db, task, effect)?
                {
                    uncertainty.push(effect.clone());
                }
            }
        }
    }
    if !uncertainty.is_empty() {
        details["uncertainty"] = json!(uncertainty);
    }
    match outcome {
        ConsultationDecision::AskOwner => {
            let items = serde_json::from_value::<Vec<String>>(stop["items"].clone())?;
            let mut history = loop_guard::history(db, task, key, coordinator_recovery)?;
            history.count = number("loop_count")?;
            let authored =
                authored.ok_or(CoreError::Refused("technical_recovery_invalid_question"))?;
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
                json!({"event":event,"decision":"ask_owner","assessment":authored.text}),
            )?;
        }
        ConsultationDecision::Retry => {
            details["strategy"] = json!(strategy);
            details["instruction"] = json!(super::strategy_instruction(strategy));
            if details["strategy_owner"] == "coordinator" {
                details["switch_coordinator"] = json!(false);
                event_tx(
                    db,
                    task,
                    "COORDINATOR_RECOVERY_STRATEGY_SELECTED",
                    json!({
                        "continuation_event":event,"request":request,"revision":revision,
                        "strategy":strategy,"loop_key":key,"guidance_digest":guidance
                    }),
                )?;
            }
            if coordinator_recovery {
                details["recovery_diagnosis"] = json!({"stop":stop,"consultation_event":event});
            }
            if details["path_observation"].is_object() || stop["recheck_verifier"] == true {
                details["pause_kind"] = json!(super::OBSTACLE_PAUSE);
                details["resume_state"] = stop["original_state"].clone();
            }
            if let Some((_, reason)) = recorded {
                details["consultation_guidance"] = json!(reason);
            }
            details["consultation_event"] = json!(event);
            let continuation = event_tx(db, task, "AUTOMATIC_CONTINUATION", details)?;
            if strategy == "consult" {
                event_tx(
                    db,
                    task,
                    "AUTOMATIC_CONSULTATION_REQUESTED",
                    json!({
                        "continuation_event":continuation,"reason":field("reason")?,"revision":revision
                    }),
                )?;
            }
        }
        ConsultationDecision::Unavailable(reason) => {
            // The consultation could not decide after its bounded attempts: the
            // runtime stops retrying it and routes the retained evidence.
            let items = serde_json::from_value::<Vec<String>>(stop["items"].clone())?;
            let mut history = loop_guard::history(db, task, key, coordinator_recovery)?;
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
    }
    Ok(())
}
