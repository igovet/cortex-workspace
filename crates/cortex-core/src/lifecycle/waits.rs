//! Durable assignment-local waits. Python: orchestration/worker_waits.py:18-292.
//! A claimed delivery is never replayed. Process recovery orphans it; owner
//! pause preserves decisions, but cannot revive the old channel or session.
use super::{
    domain, event_tx, request_tx,
    transition::question::{self, Binding, Member, QuestionFacts, RestartDecision},
};
use crate::{error::refuse, CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeMap;

mod command;
pub mod dependency;
mod external_job;
pub mod external_job_watch;
pub(crate) mod legacy_mediation;
pub mod mediation;
pub mod question_consultation;
pub mod technical_timeout;
pub use command::{
    check_command_lease_tx, command_receipt, command_wait_history, has_settled_command,
    recovered_command_outcome, refresh_command_tx, request_command_tx, CommandReceipt,
};
pub use external_job::{
    external_job_probe_version, external_job_wait_history, observe_external_job_probe_tx,
    observe_external_job_source_tx, observe_external_job_tx, request_external_job_renewing_tx,
    request_external_job_tx, request_external_job_watch_tx, restore_external_job_poll,
    DEFAULT_OVERALL_SECONDS as EXTERNAL_JOB_DEFAULT_OVERALL_SECONDS,
    MAX_OVERALL_SECONDS as EXTERNAL_JOB_MAX_OVERALL_SECONDS,
};
pub use external_job_watch::{
    DEFAULT_SECONDS as EXTERNAL_JOB_WATCH_DEFAULT_SECONDS,
    MAX_SECONDS as EXTERNAL_JOB_WATCH_MAX_SECONDS,
};

pub(crate) fn field<'a>(v: &'a Value, key: &str) -> CoreResult<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(CoreError::Refused("invalid_worker_wait"))
}
pub fn projection_tx(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<Value>> {
    let rows=db.prepare("SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='WORKER_WAIT_CHANGED' ORDER BY id")?
        .query_map([task],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
    let mut map = BTreeMap::new();
    for (id, s) in rows {
        let mut v: Value = serde_json::from_str(&s)?;
        v["event_id"] = json!(id);
        map.insert(field(&v, "wait_id")?.to_owned(), v);
    }
    let mut values: Vec<_> = map.into_values().collect();
    values.sort_by_key(|v| v["event_id"].as_i64().unwrap_or(0));
    for wait in &mut values {
        let id = wait["event_id"].as_i64().unwrap_or(0);
        restore_external_job_poll(db, id, wait)?;
    }
    Ok(values)
}
pub fn current_tx(db: &Transaction<'_>, task: &str, assignment: &str) -> CoreResult<Option<Value>> {
    Ok(projection_tx(db, task)?
        .into_iter()
        .rev()
        .find(|v| v["assignment_ref"] == assignment && active(v)))
}
fn active(v: &Value) -> bool {
    ["open", "ready", "resuming", "checkpoint"].contains(&v["status"].as_str().unwrap_or(""))
}
/// An exact worker question can outlive its engine session during recovery.
pub(crate) fn holds_automatic_continuation(db: &Connection, task: &str) -> CoreResult<bool> {
    for wait in projection_tx(db, task)? {
        if restart_question_current(db, &wait)?
            || (active(&wait) && !terminated_command_delivery(db, task, &wait)?)
            || (wait["watch"] == true
                && matches!(wait["status"].as_str(), Some("watching" | "woken")))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A command wait delivers its receipt to one session. Once that exact worker
/// is terminated and revoked, the delivery cannot keep a task parked. The
/// continuation still checks command settlement independently.
fn terminated_command_delivery(db: &Connection, task: &str, wait: &Value) -> CoreResult<bool> {
    if wait["kind"] != "command" {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN trusted_channels c
           ON c.channel_id=p.channel_id AND c.task_id=p.task_id
           AND c.assignment_id=p.idempotency_key AND c.attempt_id=p.attempt_id
         WHERE p.task_id=? AND p.idempotency_key=? AND p.attempt_id=?
           AND p.engine_session_ref=? AND p.channel_id=? AND p.owner_epoch=?
           AND p.status='terminated' AND c.role='worker' AND c.revoked_at IS NOT NULL)",
        rusqlite::params![
            task,
            field(wait, "assignment_ref")?,
            field(wait, "attempt_id")?,
            field(wait, "engine_session_ref")?,
            field(wait, "channel_id")?,
            wait["owner_epoch"].as_i64(),
        ],
        |row| row.get(0),
    )?)
}

pub fn change_tx(db: &Transaction<'_>, wait: &mut Value) -> CoreResult<()> {
    let task = field(wait, "task_id")?.to_owned();
    external_job::clear_poll_checkpoint_tx(db, wait)?;
    if let Some(o) = wait.as_object_mut() {
        o.remove("event_id");
    }
    event_tx(db, &task, "WORKER_WAIT_CHANGED", wait.clone())?;
    Ok(())
}
pub fn preserved_tx(db: &Connection, w: &Value) -> CoreResult<bool> {
    // A command receipt is retained for the replacement worker, but delivery
    // remains bound to the worker session that opened the wait.
    if matches!(w["kind"].as_str(), Some("command" | "external_job")) {
        return Ok(false);
    }
    if w["continuation_required"] == true
        && w["reason"] == "native_session_lost"
        && (w["kind"].is_null() || w["kind"] == "question")
    {
        // A new native owner may retain an answer for a positively settled
        // legacy worker. This does not revive its revoked channel or session.
        let adopted: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events
            WHERE task_id=? AND type='NATIVE_TASK_ADOPTED'
            AND json_extract(payload_json,'$.owner_epoch')=?) AND EXISTS(
            SELECT 1 FROM delegation_provisioning WHERE task_id=? AND idempotency_key=?
            AND attempt_id=? AND status='terminated') AND NOT EXISTS(
            SELECT 1 FROM capacity_reservations WHERE task_id=? AND state!='released')",
            rusqlite::params![
                field(w, "task_id")?,
                w["owner_epoch"].as_i64(),
                field(w, "task_id")?,
                field(w, "assignment_ref")?,
                field(w, "attempt_id")?,
                field(w, "task_id")?
            ],
            |r| r.get(0),
        )?;
        if adopted {
            return Ok(true);
        }
    }
    if w["owner_paused"] != true || w["continuation_required"] != true {
        return Ok(false);
    }
    Ok(
        domain::pause_saved_tx(db, field(w, "task_id")?)?.is_some_and(|saved| {
            saved["waitIds"]
                .as_array()
                .is_some_and(|ids| ids.contains(&w["wait_id"]))
        }),
    )
}
pub fn valid_tx(db: &Connection, w: &Value) -> CoreResult<bool> {
    let task = field(w, "task_id")?;
    let (state, revision) = domain::task_tx(db, task)?;
    let preserved = preserved_tx(db, w)?;
    if !(matches!(state, TaskState::Executing | TaskState::Reviewing)
        || preserved && state == TaskState::Paused)
        || w["revision"].as_i64() != Some(revision)
    {
        return Ok(false);
    }
    let epoch: Option<i64> = db
        .query_row(
            "SELECT epoch FROM task_owners WHERE task_id=?",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    if epoch != w["owner_epoch"].as_i64() {
        return Ok(false);
    }
    let stopped: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=?)",
        [task],
        |r| r.get(0),
    )?;
    if stopped {
        return Ok(false);
    }
    let assignment = field(w, "assignment_ref")?;
    if preserved {
        return Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND assignment_ref=? AND revision=? AND status='running')",
            (task,assignment,revision),|r|r.get(0))?);
    }
    let stage = if state != TaskState::Executing {
        "review"
    } else if w["kind"] == "dependency"
        && w["decision"] == "deferred_replan"
        && super::outcome_review::scoped_assignment(db, task, assignment)?
    {
        super::outcome_review::STAGE
    } else {
        "execution"
    };
    Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN delegation_provisioning p
        ON n.task_id=p.task_id AND n.assignment_ref=p.idempotency_key JOIN trusted_channels c ON c.channel_id=p.channel_id
        WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=? AND n.status='running'
        AND p.attempt_id=? AND p.engine_session_ref IS ? AND c.channel_id=? AND c.owner_epoch=?
        AND c.role='worker' AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?)
        AND (? OR (c.task_id=n.task_id AND c.attempt_id=p.attempt_id AND c.assignment_id=n.assignment_ref
            AND p.owner_epoch=c.owner_epoch AND p.role_id=n.role AND p.step='ready' AND p.status='ready'
            AND n.stage=? AND n.result_json IS NULL)))",
        rusqlite::params![task,assignment,revision,field(w,"attempt_id")?,field(w,"engine_session_ref")?,
            field(w,"channel_id")?,w["owner_epoch"].as_i64(),crate::now(),!matches!(w["kind"].as_str(), Some("external_job" | "dependency")),
            stage],|r|r.get(0))?)
}
pub fn check_mutation_tx(db: &Transaction<'_>, task: &str, assignment: &str) -> CoreResult<()> {
    if let Some(wait) = current_tx(db, task, assignment)? {
        if matches!(
            wait["status"].as_str(),
            Some("open" | "ready" | "checkpoint")
        ) {
            return refuse(match wait["kind"].as_str() {
                Some("command") => "worker_waiting_for_command",
                Some("external_job") => "worker_waiting_for_external_job",
                Some("dependency") => "worker_dependency_checkpoint_requested",
                _ => "worker_waiting_for_answer",
            });
        }
    }
    Ok(())
}
#[derive(Debug, Clone)]
pub struct QuestionForm {
    pub question: String,
    pub description: Option<String>,
    pub options: Vec<Value>,
}

/// Correlated against a pending_questions row. The same saved description feeds
/// the owner card and the exact question evidence for later decisions.
/// The single-value IN keeps the JSON equality probe sargable. Ordering by
/// +id lets SQLite choose the selective lookup over the task-wide order index.
pub const QUESTION_DESCRIPTION_SQL: &str = "(SELECT json_extract(e.payload_json,'$.description')
    FROM runtime_events e WHERE e.task_id=pending_questions.task_id
    AND json_extract(e.payload_json,'$.question_id') IN (pending_questions.id)
    AND e.type IN ('OWNER_QUESTION_SCOPE_RECORDED','USER_QUESTION_REQUESTED','RUNTIME_DELIVERY_INPUT_REQUESTED')
    AND json_type(e.payload_json,'$.description')='text'
    AND (e.type IN ('OWNER_QUESTION_SCOPE_RECORDED','RUNTIME_DELIVERY_INPUT_REQUESTED') OR
         json_extract(e.payload_json,'$.delivery_input')=1 OR
         (e.type='USER_QUESTION_REQUESTED' AND (json_extract(e.payload_json,'$.node_question')=1
           OR json_extract(e.payload_json,'$.skill_proposal') IS NOT NULL)))
    ORDER BY +e.id DESC LIMIT 1)";

pub fn question_text_sql() -> String {
    format!("text||coalesce(char(10,10)||{QUESTION_DESCRIPTION_SQL},'')")
}

/// Description is optional so retained and older callers keep the original prompt format.
pub fn question_description(form: &Value, headline: &str) -> CoreResult<Option<String>> {
    let Some(value) = form.get("description") else {
        return Ok(None);
    };
    let description = value
        .as_str()
        .filter(|text| !text.trim().is_empty() && text.chars().count() <= 4000)
        .ok_or(CoreError::Refused("invalid_question_description"))?;
    if headline.chars().count() > 240 || headline.contains(['\n', '\r']) {
        return refuse("invalid_question_headline");
    }
    // Older ACP clients render the heading and description in one field.
    if headline.encode_utf16().count() + 2 + description.encode_utf16().count() > 4000 {
        return refuse("invalid_question_description");
    }
    Ok(Some(description.to_owned()))
}

/// A replacement session may collect an answer for this exact unfinished node.
fn restart_question(w: &Value) -> bool {
    (w["kind"].is_null() || w["kind"] == "question")
        && w["question_id"].is_string()
        && w["continuation_required"] == true
        && w["reason"] == "native_session_lost"
        && matches!(w["status"].as_str(), Some("open" | "orphaned" | "ready"))
}

pub fn restart_question_current(db: &Connection, w: &Value) -> CoreResult<bool> {
    Ok(restart_question_decision(db, w)?.current())
}

fn current_node(db: &Connection, w: &Value) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks t JOIN task_owners o ON o.task_id=t.task_id
         JOIN runtime_nodes n ON n.task_id=t.task_id AND n.revision=t.revision
         WHERE t.task_id=? AND t.revision=? AND o.epoch=? AND n.node_id=?
         AND t.state IN ('EXECUTING','REVIEWING','RECOVERING','WAITING_USER')
         AND n.status IN ('running','pending') AND n.result_json IS NULL
         AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=t.task_id))",
        rusqlite::params![
            field(w, "task_id")?,
            w["revision"].as_i64(),
            w["owner_epoch"].as_i64(),
            w["node_id"].as_str()
        ],
        |row| row.get(0),
    )?)
}

/// A replacement may still be starting or rebinding the question. Once it
/// submits a result, another retry of that node can never revive the old
/// question. Look back to the opening, even if a later boot updated the wait.
fn replacement_reported(db: &Connection, w: &Value) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM runtime_events a JOIN runtime_events r ON r.task_id=a.task_id
             AND r.id>a.id AND r.actor='runtime' AND r.type IN ('WORKER_FAILED','WORKER_COMPLETED')
             AND json_extract(r.payload_json,'$.assignment_ref')=json_extract(a.payload_json,'$.assignment_ref')
             AND json_type(r.payload_json,'$.result')='object'
           WHERE a.task_id=?1 AND a.type='ASSIGNMENT_CREATED' AND a.actor='runtime'
             AND json_extract(a.payload_json,'$.revision')=?2
             AND json_extract(a.payload_json,'$.node')=?3
             AND a.id>(SELECT min(e.id) FROM runtime_events e
                 WHERE e.task_id=?1 AND e.type='WORKER_WAIT_CHANGED'
                   AND json_extract(e.payload_json,'$.wait_id')=?4))",
        rusqlite::params![field(w, "task_id")?, w["revision"].as_i64(),
            w["node_id"].as_str(), field(w, "wait_id")?],
        |r| r.get(0),
    )?)
}

/// Read all facts from the caller's snapshot. A retry may park only the exact
/// terminated provision. During replacement the card may still be rebound.
pub fn restart_question_decision(db: &Connection, w: &Value) -> CoreResult<RestartDecision> {
    if !restart_question(w) {
        return Ok(question::decide(QuestionFacts::NotRestart));
    }
    let task = field(w, "task_id")?;
    let assignment = field(w, "assignment_ref")?;
    let exact = db
        .query_row(
            "SELECT coalesce(p.attempt_id=?5 AND p.channel_id=?6 AND p.engine_session_ref=?7,0)
         FROM runtime_nodes n JOIN delegation_provisioning p
         ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         WHERE n.task_id=?1 AND n.revision=?2 AND n.node_id=?3 AND n.status='running'
           AND n.assignment_ref=?4 AND p.status='terminated'",
            rusqlite::params![
                task,
                w["revision"].as_i64(),
                w["node_id"].as_str(),
                assignment,
                w["attempt_id"].as_str(),
                w["channel_id"].as_str(),
                w["engine_session_ref"].as_str()
            ],
            |r| r.get::<_, bool>(0),
        )
        .optional()?;
    let binding = match exact {
        Some(true) => Binding::Terminated,
        Some(false) => Binding::Mismatch,
        None => Binding::Recovering,
    };
    let mut members = Vec::new();
    let mut status = db.prepare(
        "SELECT status FROM pending_questions WHERE task_id=? AND id=?
         AND (status='answered' OR assignment_ref=?)",
    )?;
    for id in question_ids(w) {
        let state = status
            .query_row((task, id, assignment), |r| r.get::<_, String>(0))
            .optional()?;
        members.push(match state.as_deref() {
            Some("open") => Member::Open,
            Some("answered") => Member::Answered,
            _ => Member::Invalid,
        });
    }
    Ok(question::decide(QuestionFacts::Lost {
        current: current_node(db, w)?,
        replacement_reported: replacement_reported(db, w)?,
        binding,
        members: &members,
    }))
}

/// Compare the complete original request (including ordered forms, options,
/// topics and descriptions). The replacement worker chooses its own request key.
fn rebind_question_tx(
    db: &Transaction<'_>,
    task: &str,
    node: &str,
    assignment: &str,
    channel: &str,
    attempt: &str,
    session: &Option<String>,
    payload: &Value,
    cancel_changed: bool,
) -> CoreResult<Option<Value>> {
    let digest = crate::digest(&serde_json::to_vec(
        &json!({"operation":"ask_question","payload":payload}),
    )?);
    for mut wait in projection_tx(db, task)?.into_iter().rev() {
        if wait["node_id"] != node {
            continue;
        }
        let Some(status) = restart_question_decision(db, &wait)?.rebound_status() else {
            continue;
        };
        let wait_id = field(&wait, "wait_id")?;
        let previous: Option<String> = db.query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND operation='ask_question'
             AND actor=? AND digest=? AND json_extract(result_json,'$.wait_id')=? LIMIT 1",
            (task,field(&wait,"channel_id")?,&digest,wait_id),|row| row.get(0)
        ).optional()?;
        let ids = question_ids(&wait);
        let Some(previous) = previous else {
            if !cancel_changed {
                continue;
            }
            // The replacement asked a different decision for this node.
            for id in ids {
                db.execute("UPDATE pending_questions SET status='cancelled' WHERE task_id=? AND id=? AND status='open'",(task,id))?;
            }
            wait["status"] = json!("cancelled");
            wait["reason"] = json!("question_changed");
            change_tx(db, &mut wait)?;
            continue;
        };
        for id in &ids {
            db.execute("UPDATE pending_questions SET assignment_ref=? WHERE task_id=? AND id=? AND status='open'", (assignment, task, id))?;
        }
        wait["assignment_ref"] = json!(assignment);
        wait["attempt_id"] = json!(attempt);
        wait["channel_id"] = json!(channel);
        wait["engine_session_ref"] = json!(session);
        wait["status"] = json!(status);
        wait["continuation_required"] = json!(false);
        wait.as_object_mut().unwrap().remove("reason");
        change_tx(db, &mut wait)?;
        return Ok(Some(serde_json::from_str(&previous)?));
    }
    Ok(None)
}

/// Annotate the stored option without changing its label or moving it.
pub fn recommended_options(
    mut options: Vec<Value>,
    recommended: &Value,
    default_to_first: bool,
) -> CoreResult<Vec<Value>> {
    if options
        .iter()
        .any(|option| option.get("recommended").is_some())
    {
        return refuse("question_recommendation_invalid");
    }
    let position = if recommended.is_null() && default_to_first {
        1
    } else {
        recommended
            .as_u64()
            .ok_or(CoreError::Refused("question_recommendation_invalid"))?
    };
    let option = usize::try_from(position)
        .ok()
        .and_then(|i| i.checked_sub(1))
        .and_then(|i| options.get_mut(i))
        .ok_or(CoreError::Refused("question_recommendation_invalid"))?;
    if option.is_string() {
        *option = json!({"label":option.clone()});
    }
    option
        .as_object_mut()
        .ok_or(CoreError::Refused("invalid_question_form"))?
        .insert("recommended".into(), json!(true));
    Ok(options)
}

/// Wording of a consent or product decision: such a question is never decided
/// for the owner, whatever its author declared. Shared by the coordinator and
/// worker question paths.
const SAFETY_WORDS: &[&str] = &[
    "sudo",
    "password",
    "credential",
    "secret",
    "token",
    "api key",
    "private key",
    "delet",
    "erase",
    "wipe",
    "destroy",
    "force-push",
    "force push",
    "production",
    "deploy",
    "release",
    "paid",
    "billing",
    "payment",
    "purchase",
    "consent",
    "permission",
    "authoriz",
    ".cortex",
    "парол",
    "учётн",
    "учетн",
    "секрет",
    "токен",
    "удал",
    "платн",
    "продакш",
    "выкат",
    "согласи",
    "разрешени",
];

/// The option the runtime may apply for a question declared technical: its
/// recommended one, unless the question, description or an option carries
/// safety wording or there is no recommendation.
pub(super) fn technical_choice(asked: &QuestionForm) -> Option<(usize, String)> {
    let mut text = asked.question.to_lowercase();
    if let Some(description) = &asked.description {
        text.push(' ');
        text.push_str(&description.to_lowercase());
    }
    // An option that pauses the task is the owner's own decision to wait.
    if asked
        .options
        .iter()
        .any(|option| option.get("after").is_some())
    {
        return None;
    }
    for option in &asked.options {
        text.push(' ');
        text.push_str(&option.to_string().to_lowercase());
    }
    if SAFETY_WORDS.iter().any(|word| text.contains(word)) {
        return None;
    }
    let position = recommended_position(&asked.options)?;
    let label = option_label(asked.options.get(position - 1)?)?;
    Some((position, label.to_owned()))
}

/// A worker question whose every member is declared technical and passes the
/// shared guard is decided with its recommended options and recorded as
/// `OWNER_QUESTION_DECIDED_BY_RUNTIME`; otherwise `None` and the question takes
/// the coordinator consultation. The receipt is bound to the request key.
pub fn decide_worker_technical_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    forms: &[QuestionForm],
    topics: &[Option<String>],
    technical: &[bool],
) -> CoreResult<Option<Value>> {
    if forms.is_empty() || technical.len() != forms.len() || !technical.iter().all(|t| *t) {
        return Ok(None);
    }
    let choices = forms
        .iter()
        .map(technical_choice)
        .collect::<Option<Vec<_>>>();
    let Some(choices) = choices else {
        return Ok(None);
    };
    let payload = question_payload(forms, topics);
    request_tx(db, task, channel, key, "ask_question", &payload, || {
        let automatic = super::automatic::enabled(db, task)?;
        let (_, revision) = domain::task_tx(db, task)?;
        let mut answers = Vec::new();
        for ((form, topic), (position, label)) in forms.iter().zip(topics).zip(choices) {
            event_tx(
                db,
                task,
                super::skill_proposals::TECHNICAL_DECIDED,
                json!({"question":form.question,"topic":topic,
                    "options":form.options.iter().filter_map(option_label).collect::<Vec<_>>(),
                    "chosen":label,"chosen_position":position,"decision_kind":"technical",
                    "reason":"technical_decision_recommended_option","automatic":automatic,
                    "revision":revision,"request_key":key,"decided_by":"runtime","asked_by":"worker"}),
            )?;
            answers.push(json!({"question":form.question,"answer":label,
                "decided_by":"runtime","reason":"technical_decision_recommended_option"}));
        }
        Ok(json!({"status":"decided_by_runtime","complete":true,"answers":answers,
            "answer_source":"runtime",
            "next":"These technical decisions were applied with your recommended options and recorded for the owner. Continue the work from them; do not ask again."}))
    })
    .map(Some)
}

pub(super) fn recommended_position(options: &[Value]) -> Option<usize> {
    options
        .iter()
        .position(|o| o["recommended"] == true)
        .map(|i| i + 1)
}

/// Options with metadata share the persisted JSON array with legacy string labels.
pub fn option_label(option: &Value) -> Option<&str> {
    option.as_str().or_else(|| option["label"].as_str())
}

pub(super) fn valid_question_option(option: &Value, max_label: usize) -> bool {
    let bounded = |s: &str, max| !s.trim().is_empty() && s.chars().count() <= max;
    option_label(option).is_some_and(|s| bounded(s, max_label))
        && option.as_object().is_none_or(|o| {
            o.keys()
                .all(|k| matches!(k.as_str(), "label" | "detail" | "recommended" | "after"))
                && o.get("recommended").is_none_or(|value| value == true)
                && o.get("after").is_none_or(|value| value == "pause")
                && o.get("detail")
                    .is_none_or(|d| d.as_str().is_some_and(|s| bounded(s, 1000)))
        })
}

fn labels(options: &[Value]) -> Vec<String> {
    options
        .iter()
        .filter_map(option_label)
        .map(str::to_owned)
        .collect()
}

fn validate_forms(forms: &[QuestionForm]) -> CoreResult<()> {
    if forms.is_empty() || forms.len() > 8 {
        return refuse("invalid_question_batch");
    }
    for f in forms {
        if f.question.trim().is_empty()
            || f.question.chars().count() > 8000
            || f.options.len() < 2
            || f.options.len() > 8
            || f.options
                .iter()
                .any(|o| !valid_question_option(o, if o.is_object() { 1000 } else { 8000 }))
        {
            return refuse("invalid_question_form");
        }
    }
    Ok(())
}
/// Match ordinary questions within the same task and owner-decision window.
/// Question text, description, topic, and ordered option labels and details are exact. A
/// recommendation is presentation metadata and does not change an option.
pub fn answered_question_tx(
    db: &Connection,
    task: &str,
    form: &QuestionForm,
    topic: Option<&str>,
) -> CoreResult<Option<(String, String)>> {
    let since = super::review::repeat_window_tx(db, task)?;
    let rows = db
        .prepare(
            "SELECT q.id,q.text,q.options_json,q.answer_text,
                (SELECT payload_json FROM runtime_events
                 WHERE task_id=q.task_id AND type='OWNER_QUESTION_SCOPE_RECORDED'
                 AND json_extract(payload_json,'$.question_id')=q.id ORDER BY id DESC LIMIT 1)
             FROM runtime_events a JOIN pending_questions q
               ON q.task_id=a.task_id AND q.id=json_extract(a.payload_json,'$.question_id')
             WHERE a.task_id=?1 AND a.type='NATIVE_QUESTION_ANSWERED' AND a.id>?2
             AND q.status='answered' AND q.answer_text IS NOT NULL
             AND q.answer_source IN ('text','elicitation')
             AND (q.text=?3 OR q.id IN (SELECT json_extract(s.payload_json,'$.question_id')
                 FROM runtime_events s WHERE s.task_id=?1 AND s.type='WORKER_QUESTION_SOURCE_RECORDED'
                 AND json_extract(s.payload_json,'$.question')=?3))
             ORDER BY a.id DESC LIMIT 256",
        )?
        .query_map((task, since, &form.question), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let matches = |question: &str, options: &[Value], metadata: &Value| {
        form.question == question
            && topic == metadata["topic"].as_str()
            && form.description.as_deref() == metadata["description"].as_str()
            && form.options.len() == options.len()
            && form
                .options
                .iter()
                .zip(options)
                .all(|(a, b)| option_label(a) == option_label(b) && a["detail"] == b["detail"])
    };
    for (id, text, options, answer, scope) in rows {
        if let Some(source) = question_source_tx(db, task, &id)? {
            if let (Some(question), Some(options), Some(_topic)) = (
                source["question"].as_str(),
                source["options"].as_array(),
                source.get("topic"),
            ) {
                if matches(question, options, &source) {
                    return Ok(Some((
                        id.clone(),
                        worker_answer_tx(db, task, &id)?.unwrap_or(answer),
                    )));
                }
            }
            continue;
        }
        // An older question without a retained topic cannot establish exact
        // scope. Runtime questions, permissions, and skill consent lack this
        // record and are deliberately ineligible.
        let scope = match scope {
            Some(raw) => Some(serde_json::from_str::<Value>(&raw)?),
            None => legacy_batch_question_tx(db, task, &id)?,
        };
        if let Some(scope) = scope {
            let options: Vec<Value> = serde_json::from_str(&options)?;
            if matches(&text, &options, &scope) {
                return Ok(Some((id, answer)));
            }
        }
    }
    Ok(None)
}

/// Older batches include a distinct projection for each member. Older scalar
/// presentations could omit a supplied topic and cannot establish scope.
fn legacy_batch_question_tx(db: &Connection, task: &str, id: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db.query_row(
        "SELECT member.value FROM runtime_events e,
             json_each(e.payload_json,'$.questions') member
         WHERE e.task_id=? AND json_extract(member.value,'$.question_id')=? AND
         ((e.type='USER_QUESTION_REQUESTED' AND json_extract(e.payload_json,'$.skill_proposal') IS NULL)
          OR (e.type='WORKER_WAIT_CHANGED' AND json_extract(e.payload_json,'$.status')='open'))
         ORDER BY e.id DESC LIMIT 1",
        (task, id), |r| r.get(0),
    ).optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub(super) fn record_question_scope_tx(
    db: &Transaction<'_>,
    task: &str,
    id: &str,
    topic: Option<&str>,
    description: Option<&str>,
) -> CoreResult<()> {
    let mut scope = json!({"question_id":id,"topic":topic});
    if let Some(description) = description {
        scope["description"] = json!(description);
    }
    event_tx(db, task, "OWNER_QUESTION_SCOPE_RECORDED", scope)?;
    Ok(())
}
fn question_source_tx(db: &Connection, task: &str, id: &str) -> CoreResult<Option<Value>> {
    let source: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='WORKER_QUESTION_SOURCE_RECORDED'
         AND json_extract(payload_json,'$.question_id')=? ORDER BY id DESC LIMIT 1",
        (task, id), |r| r.get(0),
    ).optional()?;
    Ok(source.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn worker_answer_tx(db: &Connection, task: &str, id: &str) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.worker_answer') FROM runtime_events
         WHERE task_id=? AND type='NATIVE_QUESTION_ANSWERED'
         AND json_extract(payload_json,'$.question_id')=? ORDER BY id DESC LIMIT 1",
            (task, id),
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

/// Match each batch member independently and preserve its original position.
pub(super) fn reused_answers_tx(
    db: &Transaction<'_>,
    task: &str,
    node: Option<&str>,
    forms: &[QuestionForm],
    topics: &[Option<String>],
) -> CoreResult<BTreeMap<usize, Value>> {
    let mut answers = BTreeMap::new();
    for (index, form) in forms.iter().enumerate() {
        let topic = topics.get(index).and_then(Option::as_deref);
        let Some((id, answer)) = answered_question_tx(db, task, form, topic)? else {
            continue;
        };
        let subject = json!({"question":form.question,"options":form.options,"topic":topic});
        event_tx(
            db,
            task,
            "LOOP_BROKEN",
            json!({"key":super::review::loop_key("owner_question", node.unwrap_or(""), &subject.to_string()),
                "kind":"owner_question","node":node,"action":"earlier_answer_returned",
                "question_id":id,"limits":[]}),
        )?;
        answers.insert(
            index,
            json!({"index":index,"question":form.question,"question_id":id,"answer":answer}),
        );
    }
    Ok(answers)
}

pub(super) fn already_answered(answers: &BTreeMap<usize, Value>) -> Value {
    let mut v = json!({"outcome":"refused","error":"question_already_answered","recorded":false,
        "answers":answers.values().collect::<Vec<_>>(),
        "next":"The owner already made these decisions. Continue from the recorded answers above."});
    if answers.len() == 1 {
        v["question_id"] = answers[&0]["question_id"].clone();
        v["answer"] = answers[&0]["answer"].clone();
    }
    v
}

pub(super) fn batch_member(index: usize, id: &Value, reused: bool) -> Value {
    json!({"index":index,"question_id":id,"reused":reused})
}

/// Read the durable decision for each member of a mixed batch in request order.
/// A pending batch has no complete answer set.
pub(crate) fn batch_answers_tx(
    db: &Connection,
    task: &str,
    members: &[Value],
) -> CoreResult<Option<Vec<Value>>> {
    let mut answers = Vec::new();
    for member in members {
        let id = field(member, "question_id")?;
        let row: Option<(String, String)> = db.query_row(
            "SELECT text,answer_text FROM pending_questions
             WHERE task_id=? AND id=? AND status='answered' AND answer_source IN ('text','elicitation')",
            (task, id), |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        let Some((mut question, mut answer)) = row else {
            return Ok(None);
        };
        if let Some(source) = question_source_tx(db, task, id)? {
            question = field(&source, "question")?.to_owned();
            answer = worker_answer_tx(db, task, id)?.unwrap_or(answer);
        }
        let mut entry = member.clone();
        entry["question"] = json!(question);
        entry["answer"] = json!(answer);
        entry["answer_ref"] = json!(format!("{id}:answer"));
        answers.push(entry);
    }
    Ok(Some(answers))
}
/// Channel identity is obtained by the adapter, not accepted as model-selected
/// authority. Recheck its exact task/attempt/epoch and assignment in this transaction.
pub fn request_tx_bound(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    forms: &[QuestionForm],
) -> CoreResult<Value> {
    request_tx_bound_topics(db, task, channel, key, forms, &[])
}
/// `request_tx_bound` with each form's optional short `topic` label (1 to 24
/// characters), kept with the question in the wait record and its question
/// event, where the decision projection and batch question forms read it.
pub fn request_tx_bound_topics(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    forms: &[QuestionForm],
    topics: &[Option<String>],
) -> CoreResult<Value> {
    request_question(
        db,
        task,
        channel,
        key,
        forms,
        topics,
        QuestionDelivery::Original,
    )
}

/// Avoid a localization turn when every source member already has an answer.
/// The caller checks this and submits the request in the same transaction.
pub fn all_questions_answered_tx(
    db: &Transaction<'_>,
    task: &str,
    forms: &[QuestionForm],
    topics: &[Option<String>],
) -> CoreResult<bool> {
    validate_forms(forms)?;
    for (index, form) in forms.iter().enumerate() {
        let topic = topics.get(index).and_then(Option::as_deref);
        if answered_question_tx(db, task, form, topic)?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Read only the exact recorded receipt before opening an independent mediation turn.
pub fn question_replay_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    forms: &[QuestionForm],
    topics: &[Option<String>],
) -> CoreResult<Option<Value>> {
    let exists: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
        (task, channel, key), |row| row.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    request_tx(
        db,
        task,
        channel,
        key,
        "ask_question",
        &question_payload(forms, topics),
        || refuse("question_receipt_missing"),
    )
    .map(Some)
}

pub struct QuestionPresentation<'a> {
    pub forms: &'a [QuestionForm],
    pub topics: &'a [Option<String>],
}

enum QuestionDelivery<'a> {
    Original,
    RebindOnly,
    Translated(QuestionPresentation<'a>),
    TranslationFallback(&'a str),
}

pub fn rebind_existing_question_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
) -> CoreResult<Option<Value>> {
    match request_question(
        db,
        task,
        channel,
        key,
        source.forms,
        source.topics,
        QuestionDelivery::RebindOnly,
    ) {
        Err(CoreError::Refused("worker_question_rebind_unavailable")) => Ok(None),
        result => result.map(Some),
    }
}

pub fn request_mediated_question_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
    owner: QuestionPresentation<'_>,
) -> CoreResult<Value> {
    request_question(
        db,
        task,
        channel,
        key,
        source.forms,
        source.topics,
        QuestionDelivery::Translated(owner),
    )
}

/// Publish validated original forms in the normal worker wait when translation
/// cannot provide owner copy. The publication and diagnostic share the receipt transaction.
pub fn request_untranslated_question_tx(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    source: QuestionPresentation<'_>,
    failure_code: &str,
) -> CoreResult<Value> {
    request_question(
        db,
        task,
        channel,
        key,
        source.forms,
        source.topics,
        QuestionDelivery::TranslationFallback(failure_code),
    )
}

fn question_payload(forms: &[QuestionForm], topics: &[Option<String>]) -> Value {
    // An absent topic keeps the historical request digest.
    json!({"forms":forms.iter().enumerate().map(|(i,f)|{
        let mut v=json!({"question":f.question,"options":f.options});
        if let Some(description)=&f.description {v["description"]=json!(description);}
        if let Some(Some(t))=topics.get(i) {v["topic"]=json!(t);}
        v}).collect::<Vec<_>>()})
}

fn request_question(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    key: &str,
    forms: &[QuestionForm],
    topics: &[Option<String>],
    delivery: QuestionDelivery<'_>,
) -> CoreResult<Value> {
    validate_forms(forms)?;
    let valid_topics = |forms: &[QuestionForm], topics: &[Option<String>]| {
        topics.len() <= forms.len()
            && topics
                .iter()
                .flatten()
                .all(|t| !t.trim().is_empty() && t.chars().count() <= 24)
    };
    if !valid_topics(forms, topics) {
        return refuse("question_topic_invalid");
    }
    let keeps_source = matches!(
        delivery,
        QuestionDelivery::Translated(_) | QuestionDelivery::TranslationFallback(_)
    );
    let (display, display_topics) = match &delivery {
        QuestionDelivery::Translated(owner) => {
            validate_forms(owner.forms)?;
            if !valid_topics(owner.forms, owner.topics)
                || owner.forms.len() != forms.len()
                || owner.forms.iter().zip(forms).any(|(shown, source)| {
                    shown.options.len() != source.options.len()
                        || shown.description.is_some() != source.description.is_some()
                        || recommended_position(&shown.options)
                            != recommended_position(&source.options)
                })
            {
                return refuse("worker_question_mediation_invalid");
            }
            (owner.forms, owner.topics)
        }
        QuestionDelivery::Original
        | QuestionDelivery::RebindOnly
        | QuestionDelivery::TranslationFallback(_) => (forms, topics),
    };
    let topic = |i: usize| display_topics.get(i).cloned().flatten();
    let row:Option<(String,String,Option<String>,i64,String,String)>=db.query_row(
        "SELECT n.assignment_ref,p.attempt_id,p.engine_session_ref,c.owner_epoch,p.role_id,n.node_id FROM trusted_channels c
        JOIN delegation_provisioning p ON p.channel_id=c.channel_id AND p.task_id=c.task_id AND p.attempt_id=c.attempt_id
        JOIN runtime_nodes n ON n.task_id=p.task_id AND n.assignment_ref=p.idempotency_key
        JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
        JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
        WHERE c.task_id=? AND c.channel_id=? AND c.role='worker' AND c.revoked_at IS NULL
        AND (c.expires_at IS NULL OR c.expires_at>?) AND n.status='running' AND t.state IN ('EXECUTING','REVIEWING')",
        (task,channel,crate::now()),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))).optional()?;
    let (assignment, attempt, session, epoch, role, node) =
        row.ok_or(CoreError::Refused("stale_worker_authority"))?;
    // A worker question needs an exact session to receive its answer. Never
    // promote an unbound worker request into a task-wide owner decision.
    if session.as_deref().is_none_or(str::is_empty) {
        return refuse("worker_question_session_required");
    }
    let asked_by = role
        .strip_prefix("worker-")
        .filter(|slug| !slug.is_empty())
        .unwrap_or("worker");
    let (_, revision) = domain::task_tx(db, task)?;
    let payload = question_payload(forms, topics);
    request_tx(db, task, channel, key, "ask_question", &payload, || {
        // A replacement worker must be able to recover the outstanding card
        // before the normal mutation guard sees the old wait as blocking.
        if let Some(receipt) = rebind_question_tx(
            db,
            task,
            &node,
            &assignment,
            channel,
            &attempt,
            &session,
            &payload,
            !matches!(delivery, QuestionDelivery::RebindOnly),
        )? {
            return Ok(receipt);
        }
        if matches!(delivery, QuestionDelivery::RebindOnly) {
            return refuse("worker_question_rebind_unavailable");
        }
        check_mutation_tx(db, task, &assignment)?;
        let node: Option<String> = db
            .query_row(
                "SELECT node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                (task, &assignment),
                |r| r.get(0),
            )
            .optional()?;
        let reused = reused_answers_tx(db, task, node.as_deref(), forms, topics)?;
        if reused.len() == forms.len() {
            let mut refused = already_answered(&reused);
            refused["complete"] = json!(true);
            refused["status"] = json!("answered");
            return Ok(refused);
        }
        let mut questions = Vec::new();
        let mut members = Vec::new();
        for (i, f) in display.iter().enumerate() {
            if let Some(answer) = reused.get(&i) {
                members.push(batch_member(i, &answer["question_id"], true));
                continue;
            }
            let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
            db.execute("INSERT INTO pending_questions(id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
                VALUES (?,?,?,?,?,?,'open',?)",
                (&id,task,&assignment,format!("{channel}:{key}:{i}"),&f.question,json!(f.options).to_string(),crate::now()))?;
            if keeps_source {
                let mut source = json!({"question_id":id,"question":forms[i].question,"options":forms[i].options,
                        "topic":topics.get(i).cloned().flatten()});
                if let Some(description) = &forms[i].description {
                    source["description"] = json!(description);
                }
                event_tx(db, task, "WORKER_QUESTION_SOURCE_RECORDED", source)?;
            }
            if !matches!(delivery, QuestionDelivery::Translated(_)) || f.description.is_some() {
                record_question_scope_tx(
                    db,
                    task,
                    &id,
                    topic(i).as_deref(),
                    f.description.as_deref(),
                )?;
            }
            let mut q =
                json!({"question_id":id,"question":f.question,"options":labels(&f.options)});
            if let Some(description) = &f.description {
                q["description"] = json!(description);
            }
            if let Some(position) = recommended_position(&f.options) {
                q["recommended"] = json!(position);
            }
            if let Some(t) = topic(i) {
                q["topic"] = json!(t);
            }
            members.push(batch_member(i, &q["question_id"], false));
            questions.push(q);
        }
        let mut w = json!({"wait_id":format!("ww_{}",uuid::Uuid::new_v4().simple()),"task_id":task,
            "assignment_ref":assignment,"attempt_id":attempt,"channel_id":channel,"owner_epoch":epoch,
            "node_id":node,"engine_session_ref":session,"revision":revision,"created_at":crate::now(),"status":"open",
            "question_id":questions[0]["question_id"],"question":questions[0]["question"],"options":questions[0]["options"],
            "asked_by":asked_by});
        if let Some(description) = questions[0].get("description") {
            w["description"] = description.clone();
        }
        if let Some(position) = questions[0].get("recommended") {
            w["recommended"] = position.clone();
        }
        if !reused.is_empty() {
            w["batch_members"] = json!(members);
        }
        if questions.len() > 1 {
            w["batch_id"] = json!(format!("qb_{}", uuid::Uuid::new_v4().simple()));
            w["questions"] = json!(questions);
        }
        if let QuestionDelivery::TranslationFallback(failure_code) = delivery {
            event_tx(
                db,
                task,
                "WORKER_QUESTION_TRANSLATION_FALLBACK",
                json!({
                    "failure_code": failure_code,
                    "revision": revision,
                    "assignment_ref": assignment,
                    "attempt_id": attempt,
                    "session_id": session,
                    "owner_epoch": epoch,
                    "question_id": w["question_id"],
                    "wait_id": session.as_deref().filter(|s| !s.is_empty()).map(|_| &w["wait_id"]),
                    "request_digest": super::request_digest("ask_question", &payload)?,
                }),
            )?;
        }
        change_tx(db, &mut w)?;
        let mut receipt = json!({"question_id":w["question_id"],"wait_id":w["wait_id"],
            "status":"waiting_for_answer","complete":true,"questions":questions});
        if !reused.is_empty() {
            receipt["complete"] = json!(false);
            receipt["answers"] = json!(reused.values().collect::<Vec<_>>());
        }
        Ok(receipt)
    })
}
pub(crate) fn question_ids(w: &Value) -> Vec<String> {
    match w["questions"].as_array() {
        Some(q) => q
            .iter()
            .filter_map(|q| q["question_id"].as_str().map(str::to_owned))
            .collect(),
        None => w["question_id"]
            .as_str()
            .map(str::to_owned)
            .into_iter()
            .collect(),
    }
}
pub fn cancel_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: Option<&str>,
    reason: &str,
    status: &str,
) -> CoreResult<()> {
    for mut w in projection_tx(db, task)? {
        if (active(&w)
            || restart_question(&w)
            || w["kind"] == "dependency"
                && matches!(w["status"].as_str(), Some("signalled" | "parked"))
            || w["kind"] == "external_job"
                && w["watch"] == true
                && matches!(w["status"].as_str(), Some("watching" | "woken")))
            && assignment.is_none_or(|a| w["assignment_ref"] == a)
        {
            // The loss-retry can run after boot already orphaned the question.
            // That wait is outside current_tx's active set and still owns its answer.
            let replacing_orphan = reason == "recovered_replacement" && w["status"] == "orphaned";
            if status == "orphaned"
                && (reason == "runtime_restart" || replacing_orphan)
                && restart_question_current(db, &w)?
            {
                if w["status"] != "orphaned" {
                    w["status"] = json!("orphaned");
                    change_tx(db, &mut w)?;
                }
                continue;
            }
            w["status"] = json!(status);
            w["reason"] = json!(reason);
            change_tx(db, &mut w)?;
            for q in question_ids(&w) {
                db.execute(
                    "UPDATE pending_questions SET status='cancelled' WHERE id=? AND status='open'",
                    [q],
                )?;
            }
        }
    }
    Ok(())
}
/// Authority-loss cleanup that survives a refused answer. `answer_tx` cancels a
/// wait whose authority is gone, but a caller that then refuses (desktop
/// `superseded`) rolls that cancellation back with its transaction, leaving a
/// question pending that can never be answered and a wait the driver keeps
/// waiting on. The refusing caller runs this in its own committed transaction.
pub fn cancel_unauthorized_tx(db: &Transaction<'_>, task: &str) -> CoreResult<usize> {
    let mut cancelled = 0;
    for mut w in projection_tx(db, task)? {
        if (active(&w) || restart_question(&w))
            && !valid_tx(db, &w)?
            && !restart_question_current(db, &w)?
        {
            w["status"] = json!("cancelled");
            w["reason"] = json!("authority_lost");
            change_tx(db, &mut w)?;
            for q in question_ids(&w) {
                db.execute(
                    "UPDATE pending_questions SET status='cancelled' WHERE id=? AND status='open'",
                    [q],
                )?;
            }
            cancelled += 1;
        }
    }
    Ok(cancelled)
}
/// Closes an interrupted worker wait that can never continue: its native session
/// was lost (`continuation_required`) and its delivery is neither preserved
/// nor bound to a live channel. Retire it while the task executes or reviews so
/// the lost-worker retry and queued messages can proceed. A command outcome
/// remains available through its original receipt.
pub fn cancel_lost_tx(db: &Transaction<'_>, task: &str) -> CoreResult<usize> {
    if !matches!(
        domain::task_tx(db, task)?.0,
        TaskState::Executing | TaskState::Reviewing
    ) {
        return Ok(0);
    }
    let mut cancelled = 0;
    for mut w in projection_tx(db, task)? {
        // Retire old cards left open by earlier builds. The row would otherwise
        // keep completion waiting for an answer that can no longer be accepted.
        let decision = restart_question_decision(db, &w)?;
        let replaced = decision == RestartDecision::Replaced;
        let lost = w["status"] == "open"
            || (w["status"] == "ready"
                && matches!(w["kind"].as_str(), Some("command" | "external_job")));
        if replaced || (lost && w["continuation_required"] == true && !valid_tx(db, &w)?) {
            // A service restart revokes the old channel before the replacement
            // attempt can rebind it. Keep the exact worker question actionable
            // during that short recovery window; cancelling its pending row
            // would make it impossible to restore the visible card. Explicit
            // owner cancellation/replan uses a different reason and remains
            // terminal.
            let restart_question = decision.current();
            w["status"] = json!(if restart_question {
                "orphaned"
            } else {
                "cancelled"
            });
            w["reason"] = json!(if restart_question {
                "native_session_lost"
            } else {
                "authority_lost"
            });
            change_tx(db, &mut w)?;
            if !restart_question {
                for q in question_ids(&w) {
                    db.execute(
                        "UPDATE pending_questions SET status='cancelled' WHERE id=? AND status='open'",
                        [q],
                    )?;
                }
            }
            cancelled += 1;
        }
    }
    Ok(cancelled)
}
/// Exact question answer and wait readiness commit together, including batches.
pub fn answer_tx(
    db: &Transaction<'_>,
    task: &str,
    question: &str,
    text: &str,
    source: &str,
    session: Option<&str>,
) -> CoreResult<bool> {
    answer_selected_tx(db, task, question, text, source, session, None)
}

/// The owner wire adapter has already verified the selected option ID.
pub fn answer_selected_tx(
    db: &Transaction<'_>,
    task: &str,
    question: &str,
    text: &str,
    source: &str,
    session: Option<&str>,
    selected: Option<usize>,
) -> CoreResult<bool> {
    if !["text", "elicitation"].contains(&source) || text.trim().is_empty() {
        return refuse("question_answer_invalid");
    }
    let open: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND id=? AND status='open')",
        (task, question),
        |r| r.get(0),
    )?;
    if !open {
        return Ok(false);
    }
    let state = domain::task_tx(db, task)?.0;
    if state == TaskState::Paused {
        return Ok(false);
    }
    if crate::workspace::worktrees::assignments::disposition::answer_tx(
        db, task, question, text, selected,
    )? {
        db.execute(
            "UPDATE pending_questions SET status='answered',answer_text=?,answer_source=?,answered_at=?
             WHERE id=? AND task_id=? AND status='open'",
            (text, source, crate::now(), question, task),
        )?;
        event_tx(
            db,
            task,
            "NATIVE_QUESTION_ANSWERED",
            json!({
                "question_id":question,"session_id":session,"answer_source":source
            }),
        )?;
        event_tx(
            db,
            task,
            "OWNER_DECISION_ANSWERED",
            json!({
                "question_id":question,"answer_source":source
            }),
        )?;
        return Ok(true);
    }
    let mut wait = projection_tx(db, task)?
        .into_iter()
        .rev()
        .find(|w| question_ids(w).iter().any(|q| q == question));
    if let Some(w) = wait.as_mut() {
        let current = match restart_question_decision(db, w)? {
            RestartDecision::NotRestart => w["status"] == "open" && valid_tx(db, w)?,
            decision => decision.current(),
        };
        if !current {
            if active(w) {
                w["status"] = json!("cancelled");
                w["reason"] = json!("authority_lost");
                change_tx(db, w)?;
            }
            for q in question_ids(w) {
                db.execute(
                    "UPDATE pending_questions SET status='cancelled' WHERE id=? AND status='open'",
                    [q],
                )?;
            }
            return Ok(false);
        }
        if w["kind"] == "access" {
            return Ok(false);
        }
    } else if state.terminal() {
        return Ok(false);
    }
    let node_question: bool = db.query_row(
        "SELECT dedup_key LIKE 'obstacle:%' FROM pending_questions WHERE task_id=? AND id=?",
        (task, question),
        |r| r.get(0),
    )?;
    if node_question && !super::obstacles::node_question_is_current(db, task, question)? {
        return Ok(false);
    }
    if node_question {
        if let Some(card) = legacy_mediation::card(db, task, question)? {
            card.restore_for_answer(db, task, question, text)?;
        }
    }
    let mut worker_answer = None;
    let mut lift_text = text;
    if let Some(original) = question_source_tx(db, task, question)? {
        let raw: String = db.query_row(
            "SELECT options_json FROM pending_questions WHERE task_id=? AND id=?",
            (task, question),
            |r| r.get(0),
        )?;
        let options: Vec<Value> = serde_json::from_str(&raw)?;
        let option_suffix = |label: &str| {
            text.strip_prefix(label)
                .filter(|tail| tail.is_empty() || tail.starts_with("\n\n"))
        };
        if let Some(selected) = selected {
            let shown = options
                .get(selected)
                .and_then(option_label)
                .ok_or(CoreError::Refused("invalid_question_form"))?;
            let original = option_label(&original["options"][selected])
                .ok_or(CoreError::Refused("invalid_question_form"))?;
            let suffix =
                option_suffix(shown).ok_or(CoreError::Refused("question_answer_invalid"))?;
            worker_answer = Some(format!("{original}{suffix}"));
            lift_text = suffix.trim_start();
        } else if let Some(suffix) = options
            .iter()
            .chain(original["options"].as_array().into_iter().flatten())
            .filter_map(option_label)
            .filter_map(option_suffix)
            .min_by_key(|suffix| suffix.len())
        {
            // An ACP client can return a choice as text. Only the owner's added
            // comment can carry a steering directive on a worker-authored choice.
            lift_text = suffix.trim_start();
        }
    }
    db.execute("UPDATE pending_questions SET status='answered',answer_text=?,answer_source=?,answered_at=? WHERE id=?",
        (text,source,crate::now(),question))?;
    // The owner's answer is an owner message: an `allow-write: <path>` in it lifts that
    // write protection exactly like the desktop's Remove control (owner store
    // 2026-11-23: the coordinator offered the directive as an answer option, the
    // answer lifted nothing, and the same question was asked again). An invalid or
    // undenied path lifts nothing and never refuses the answer.
    if let Ok(lifted) = super::steering::parse_lifts(lift_text) {
        let held = super::steering::write_denials(db, task)?;
        for path in lifted.iter().filter(|p| held.contains(p)) {
            super::steering::lift_tx(db, task, path, &format!("answer:{question}"))?;
        }
    }
    event_tx(db, task, "NATIVE_QUESTION_ANSWERED", {
        let mut payload =
            json!({"question_id":question,"session_id":session,"answer_source":source});
        if let Some(worker_answer) = worker_answer {
            payload["worker_answer"] = json!(worker_answer);
        }
        payload
    })?;
    if node_question {
        event_tx(
            db,
            task,
            "OWNER_DECISION_ANSWERED",
            json!({"question_id":question,"answer_source":source}),
        )?;
        if state == TaskState::Executing {
            let assignment: String = db.query_row(
                "SELECT assignment_ref FROM pending_questions WHERE task_id=? AND id=?",
                (task, question),
                |r| r.get(0),
            )?;
            super::obstacles::retry_unblocked_assignment_tx(db, task, Some(&assignment))?;
        }
        return Ok(true);
    }
    if let Some(w) = wait.as_mut() {
        for q in question_ids(w) {
            let answered: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE id=? AND status='answered')",
                [q],
                |r| r.get(0),
            )?;
            if !answered {
                return Ok(true);
            }
        }
        w["status"] = json!("ready");
        w["answer_source"] = json!(source);
        w["answer_session_id"] = json!(session);
        w["answer_ref"] = json!(format!("{}:answer", field(w, "question_id")?));
        change_tx(db, w)?;
        event_tx(
            db,
            task,
            "WORKER_USER_ANSWER_RECEIVED",
            json!({"wait_id":w["wait_id"],"question_id":w["question_id"],
            "assignment_ref":w["assignment_ref"],"answer_source":source}),
        )?;
    } else {
        // The opening of this exact question: a later question of the task (another
        // runtime or coordinator question) must not make this one unanswerable.
        let saved:Option<String>=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type IN ('USER_QUESTION_REQUESTED','RUNTIME_DELIVERY_INPUT_REQUESTED')
            AND (json_extract(payload_json,'$.question_id')=?2 OR EXISTS(SELECT 1 FROM json_each(json_extract(payload_json,'$.questions'))
                WHERE json_extract(value,'$.question_id')=?2)) ORDER BY id DESC LIMIT 1",
            (task,question),|r|r.get(0)).optional()?;
        let saved: Value =
            serde_json::from_str(&saved.ok_or(CoreError::Refused("runtime_question_missing"))?)?;
        let members = if saved["questions"].is_array() {
            question_ids(&saved)
        } else {
            vec![field(&saved, "question_id")?.to_owned()]
        };
        if !members.iter().any(|q| q == question) {
            return refuse("runtime_question_mismatch");
        }
        if saved["runtime_infra"].is_object() {
            crate::scheduler::retry::infrastructure_answer_tx(db, task, &saved, text, selected)?;
        }
        for q in &members {
            let answered: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_questions WHERE id=? AND status='answered')",
                [q],
                |r| r.get(0),
            )?;
            if !answered {
                return Ok(true);
            }
        }
        event_tx(db, task, "USER_ANSWER_RECEIVED", {
            let mut payload = json!({"question_id":saved["question_id"],"answer_source":source});
            // Preserve the authenticated wire selection separately from its
            // rendered label. Reconciliation can then apply a typed owner
            // action without interpreting arbitrary prose.
            if let Some(selected) = selected {
                payload["selected_option_index"] = json!(selected);
            }
            payload
        })?;
        super::review::private_handoff::record_answer_tx(
            db, task, &saved, question, text, selected,
        )?;
        // A coordinator question ends its engine turn while the task waits for
        // the owner. Persist the relaunch obligation with the answer so the
        // native host can start a fresh coordinator turn after this transaction.
        if saved["coordinator"] == true || saved["delivery_input"] == true {
            event_tx(
                db,
                task,
                "NATIVE_COORDINATOR_RELAUNCH_REQUIRED",
                json!({"question_id": question, "resume_state": "PLANNING"}),
            )?;
        }
        super::scope_reduction::record_answer(db, task, &saved, question, text, selected)?;
        super::skill_proposals::record_decision(db, task, &saved, text)?;
        let normalized = text
            .trim()
            .to_lowercase()
            .trim_end_matches(['.', '!'])
            .to_owned();
        // Force-finish keywords belong only to the runtime's own stop question.
        // A coordinator or worker question may legitimately offer "Stop" as an
        // option; its text is an ordinary answer and never cancels the task.
        let runtime_stop = saved["runtime_stop"] == true;
        // Only the explicit command is a force-finish word. Natural-language phrases
        // ("stop", "закрыть как есть") are free text and never finish the task.
        let force = runtime_stop && normalized == "/cortex-finish";
        let finish_selected = runtime_stop
            && selected.is_some_and(|index| match saved["option_details"].get(index) {
                Some(detail) => matches!(detail["action"].as_str(), Some("finish" | "close_as_is")),
                None => index == 1,
            });
        let stop_option = finish_selected
            || runtime_stop
                && [
                    "2",
                    "finish",
                    "завершить",
                    "finish: close the task as is, without certifying unfinished work",
                    "завершить: закрыть задачу как есть, без подтверждения незавершённой работы",
                ]
                .contains(&normalized.as_str());
        if members.len() == 1 && (force || stop_option) {
            db.execute(
                "INSERT OR IGNORE INTO task_stopped(task_id,stopped_at) VALUES (?,?)",
                (task, crate::now()),
            )?;
            domain::cancel_task_tx(db, task, "user_force_finished")?;
            event_tx(
                db,
                task,
                "USER_FORCE_FINISHED",
                json!({"question_id":question}),
            )?;
        } else if state == TaskState::WaitingUser {
            let target: TaskState = field(&saved, "resume_state")?
                .parse()
                .map_err(CoreError::Refused)?;
            if !super::allowed(state, target) && target != TaskState::Recovering {
                return refuse("invalid_resume_state");
            }
            domain::state_tx(db, task, target, None)?;
        }
    }
    Ok(true)
}
pub fn claim_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    session: &str,
) -> CoreResult<Option<Value>> {
    let Some(mut w) = current_tx(db, task, assignment)? else {
        return Ok(None);
    };
    if w["status"] != "ready"
        || domain::task_tx(db, task)?.0 == TaskState::Paused
        || w["continuation_required"] == true
    {
        return Ok(None);
    }
    if !valid_tx(db, &w)? || w["engine_session_ref"] != session {
        w["status"] = json!("orphaned");
        w["reason"] = json!("continuation_binding_lost");
        change_tx(db, &mut w)?;
        return Ok(None);
    }
    let answer = if w["kind"] == "command" {
        let result = w["command_outcome"]
            .as_object()
            .ok_or(CoreError::Refused("command_outcome_unknown"))?;
        json!(format!(
            "Cortex continued this assignment after the command you selected. Retained outcome: {}. Inspect retained output if needed; an incomplete or unknown outcome is not a pass. A repeat is a new command, only if safe and needed.",
            json!(result)
        ))
    } else if w["kind"] == "external_job" {
        let outcome = w["external_job_outcome"]
            .as_object()
            .ok_or(CoreError::Refused("external_job_outcome_unknown"))?;
        json!(format!(
            "Cortex continued this assignment after observing an existing external job. Retained observation: {}. Treat this as the producer’s stated status; verification still requires its own evidence.",
            json!(outcome)
        ))
    } else if w["kind"] == "dependency" {
        dependency::live_answer(&w)?
    } else if w["kind"] == "access" {
        // Access decisions must be freshly revalidated by the policy provider.
        crate::scheduler::policy::revalidate_access_tx(db, &mut w)?;
        w["access_decision"].clone()
    } else if let Some(members) = w["batch_members"].as_array() {
        json!(batch_answers_tx(db, task, members)?
            .ok_or(CoreError::Refused("worker_wait_answer_missing"))?)
    } else {
        let mut answers = Vec::new();
        for q in question_ids(&w) {
            let a:Option<(String,String)>=db.query_row("SELECT answer_text,answer_source FROM pending_questions WHERE task_id=? AND id=? AND status='answered'",
                (task,&q),|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            let (text, source) = a.ok_or(CoreError::Refused("worker_wait_answer_missing"))?;
            if !["text", "elicitation"].contains(&source.as_str()) {
                return refuse("worker_wait_answer_missing");
            }
            let answer = worker_answer_tx(db, task, &q)?.unwrap_or(text);
            answers
                .push(json!({"question_id":q,"answer":answer,"answer_ref":format!("{q}:answer")}));
        }
        if answers.len() == 1 {
            answers[0]["answer"].clone()
        } else {
            json!(answers)
        }
    };
    w["status"] = json!("resuming");
    w["delivery_id"] = json!(format!("wc_{}", uuid::Uuid::new_v4().simple()));
    change_tx(db, &mut w)?;
    event_tx(db, task, "WORKER_CONTINUATION_STARTED", w.clone())?;
    Ok(Some(json!({"wait":w,"answer":answer})))
}
pub fn finish_tx(
    db: &Transaction<'_>,
    task: &str,
    wait_id: &str,
    delivery_id: &str,
    failure: Option<&str>,
) -> CoreResult<bool> {
    for mut w in projection_tx(db, task)? {
        if w["wait_id"] == wait_id && w["status"] == "resuming" && w["delivery_id"] == delivery_id {
            w["status"] = json!(if failure.is_some() {
                "orphaned"
            } else {
                "resumed"
            });
            w["failure_kind"] = json!(failure);
            change_tx(db, &mut w)?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// A lost answer delivery can affect recovery only while its exact attempt
/// still owns an unfinished node in the current phase. Command effects are
/// reconciled separately, regardless of whether their continuation was sent.
pub fn active_delivery_unknown_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    let paused = if state == TaskState::Paused {
        domain::pause_saved_tx(db, task)?
    } else {
        None
    };
    let phase = paused
        .as_ref()
        .and_then(|saved| saved["resumeState"].as_str())
        .unwrap_or(state.as_str());
    let stage = match phase {
        "EXECUTING" => "execution",
        "REVIEWING" => "review",
        _ => return Ok(false),
    };
    let mut bound = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN delegation_provisioning p
         ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         WHERE n.task_id=? AND n.revision=? AND n.stage=? AND n.status='running'
         AND n.result_json IS NULL AND n.assignment_ref=? AND p.attempt_id=?)",
    )?;
    for w in projection_tx(db, task)? {
        if w["kind"] != "command"
            && (w["status"] == "resuming"
                || w["status"] == "orphaned" && w["reason"] == "answer_continuation_unconfirmed")
            && w["revision"].as_i64() == Some(revision)
            && bound.query_row(
                (
                    task,
                    revision,
                    stage,
                    w["assignment_ref"].as_str(),
                    w["attempt_id"].as_str(),
                ),
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A command delivery cannot reach the exact worker once its exit and channel
/// revocation have been recorded. Retiring the delivery does not settle the command.
pub(super) fn retire_terminated_command_deliveries_tx(
    db: &Transaction<'_>,
    task: &str,
) -> CoreResult<()> {
    let mut terminated = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN trusted_channels c
           ON c.channel_id=p.channel_id AND c.task_id=p.task_id
           AND c.assignment_id=p.idempotency_key AND c.attempt_id=p.attempt_id
           AND c.owner_epoch=p.owner_epoch
         WHERE p.task_id=? AND p.idempotency_key=? AND p.attempt_id=?
           AND p.engine_session_ref=? AND p.channel_id=? AND p.owner_epoch=?
           AND p.status='terminated' AND c.role='worker' AND c.revoked_at IS NOT NULL)",
    )?;
    for mut wait in projection_tx(db, task)? {
        if wait["kind"] == "command"
            && active(&wait)
            && terminated.query_row(
                (
                    task,
                    wait["assignment_ref"].as_str(),
                    wait["attempt_id"].as_str(),
                    wait["engine_session_ref"].as_str(),
                    wait["channel_id"].as_str(),
                    wait["owner_epoch"].as_i64(),
                ),
                |row| row.get::<_, bool>(0),
            )?
        {
            orphan_command_delivery_tx(db, &mut wait)?;
        }
    }
    Ok(())
}

pub fn recover_deliveries_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    retire_terminated_command_deliveries_tx(db, task)?;
    recover_waits_tx(db, task, false)
}

/// On startup the old session cannot receive even an unclaimed command wait.
/// Retire that delivery without settling the underlying command's process or effects.
pub fn recover_session_waits_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    recover_waits_tx(db, task, true)
}

fn recover_waits_tx(db: &Transaction<'_>, task: &str, session_lost: bool) -> CoreResult<()> {
    for mut w in projection_tx(db, task)? {
        let command = w["kind"] == "command";
        let unclaimed =
            session_lost && command && matches!(w["status"].as_str(), Some("open" | "ready"));
        let misclassified = command
            && w["status"] == "orphaned"
            && w["reason"] == "answer_continuation_unconfirmed";
        if w["status"] != "resuming" && !unclaimed && !misclassified {
            continue;
        }
        if command {
            orphan_command_delivery_tx(db, &mut w)?;
        } else {
            w["status"] = json!("orphaned");
            w["reason"] = json!("answer_continuation_unconfirmed");
            change_tx(db, &mut w)?;
        }
    }
    Ok(())
}

fn orphan_command_delivery_tx(db: &Transaction<'_>, wait: &mut Value) -> CoreResult<()> {
    // The old ACP turn cannot be replayed. Keep the receipt reference even if
    // the command supervisor has not established a terminal outcome yet.
    wait["reason"] = json!(
        if matches!(wait["status"].as_str(), Some("open" | "ready")) {
            "native_session_lost"
        } else {
            "command_continuation_interrupted"
        }
    );
    wait["status"] = json!("orphaned");
    wait["command_outcome"] = command::retained_outcome(db, wait)?;
    change_tx(db, wait)
}
