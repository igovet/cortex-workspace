//! The optional technical question timeout. A question whose every member was
//! declared technical, carries a recommended option and passes the shared safety
//! guard, yet is still open for the owner, is decided with those recommendations
//! once it has stayed unanswered for the owner's configured minutes. The
//! deadline is a recorded event, so it survives a restart; the owner's answer
//! and the runtime's decision commit in the same transaction, so exactly one
//! of them wins.
use super::{answer_selected_tx, domain, option_label, technical_choice, QuestionForm};
use crate::{lifecycle::event_tx, CoreError, CoreResult};
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};

/// Records that these open questions qualify for the timeout.
pub const PENDING: &str = "OWNER_QUESTION_TECHNICAL_PENDING";
/// Records the deadline armed for one pending record and one timeout setting.
pub const ARMED: &str = "OWNER_QUESTION_TECHNICAL_DEADLINE";
/// The reason recorded on the runtime's decision.
pub const REASON: &str = "owner_timeout";
/// Largest accepted timeout, in minutes (one week).
pub const MAX_MINUTES: u64 = 10_080;

/// What one sweep of a task did.
#[derive(Debug, PartialEq, Eq)]
pub enum Sweep {
    /// Nothing qualifies, or no timeout is set.
    Idle,
    /// A deadline is recorded and has not passed (milliseconds since the epoch).
    Waiting { deadline_ms: i64 },
    /// The recommended options were applied to this many questions.
    Decided(usize),
}

/// Marks the just-opened `question_ids` (one per form, in order) as qualifying
/// when every form was declared technical, has a recommended option and passes
/// the safety guard. Any other question is never marked and never auto-applied.
pub fn mark_open_tx(
    db: &Connection,
    task: &str,
    request_key: &str,
    question_ids: &[String],
    forms: &[QuestionForm],
    technical: &[bool],
) -> CoreResult<bool> {
    if forms.is_empty()
        || forms.len() != question_ids.len()
        || technical.len() != forms.len()
        || !technical.iter().all(|t| *t)
    {
        return Ok(false);
    }
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=? AND json_extract(payload_json,'$.request_key')=?)",
        (task, PENDING, request_key),
        |r| r.get(0),
    )?;
    if recorded {
        return Ok(false);
    }
    let Some(choices) = forms
        .iter()
        .map(technical_choice)
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(false);
    };
    // Snapshot what the owner is shown (a translated card differs from the
    // worker's source), at the same option position the source recommended.
    let mut members = Vec::new();
    for (id, (position, _)) in question_ids.iter().zip(choices) {
        let Some((status, text, options)) = rusqlite_row(db, task, &json!(id))? else {
            return Ok(false);
        };
        let shown: Vec<Value> = serde_json::from_str(&options).unwrap_or_default();
        let Some(label) = shown.get(position - 1).and_then(option_label) else {
            return Ok(false);
        };
        // An irreversible, owner-only option never makes a question automatic.
        if shown.iter().any(|o| o["destructive"] == true) {
            return Ok(false);
        }
        if status != "open" {
            return Ok(false);
        }
        members.push(json!({"question_id":id,"question":text,
            "options":shown.iter().filter_map(option_label).collect::<Vec<_>>(),
            "chosen":label,"chosen_position":position}));
    }
    event_tx(
        db,
        task,
        PENDING,
        json!({"request_key":request_key,"members":members}),
    )?;
    Ok(true)
}

/// A pending record is current while every member is still open with the text
/// and options it was marked with. A changed or replaced question never matches.
fn current(db: &Connection, task: &str, record: &Value) -> CoreResult<bool> {
    let Some(members) = record["members"].as_array().filter(|m| !m.is_empty()) else {
        return Ok(false);
    };
    for member in members {
        let row: Option<(String, String, String)> = rusqlite_row(db, task, &member["question_id"])?;
        let Some((status, text, options)) = row else {
            return Ok(false);
        };
        let shown: Vec<Value> = serde_json::from_str(&options).unwrap_or_default();
        let labels = shown
            .iter()
            .filter_map(option_label)
            .map(|label| json!(label))
            .collect::<Vec<_>>();
        if status != "open"
            || shown.iter().any(|o| o["destructive"] == true)
            || member["question"] != text
            || member["options"] != Value::Array(labels)
            || shown
                .get((member["chosen_position"].as_u64().unwrap_or(1) as usize).saturating_sub(1))
                .and_then(option_label)
                != member["chosen"].as_str()
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn rusqlite_row(
    db: &Connection,
    task: &str,
    question: &Value,
) -> CoreResult<Option<(String, String, String)>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .query_row(
            "SELECT status,text,coalesce(options_json,'[]') FROM pending_questions WHERE task_id=? AND id=?",
            (task, question.as_str().unwrap_or("")),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

/// The SQL of the periodic read below, for the query-plan regression test.
pub const PENDING_TASKS_SQL: &str = "SELECT DISTINCT q.task_id FROM pending_questions q
         WHERE q.status='open'
         AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=q.task_id AND e.type=?1)";

/// The tasks that carry a pending record, for the service to visit. Starts from the
/// open questions (a partial index), so a store with none reads nothing else.
pub fn tasks_with_pending(db: &Connection) -> CoreResult<Vec<String>> {
    let mut statement = db.prepare(PENDING_TASKS_SQL)?;
    let tasks = statement
        .query_map([PENDING], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(tasks)
}

/// Arms or applies the timeout for one task. `minutes` is the owner's setting
/// (`None` is off); `now_ms` is the current time in milliseconds since the epoch.
pub fn sweep_tx(
    db: &Transaction<'_>,
    task: &str,
    minutes: Option<u64>,
    now_ms: i64,
) -> CoreResult<Sweep> {
    let Some(minutes) = minutes.filter(|m| (1..=MAX_MINUTES).contains(m)) else {
        return Ok(Sweep::Idle);
    };
    let records = {
        let mut statement = db.prepare(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id",
        )?;
        let rows = statement
            .query_map((task, PENDING), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    let mut outcome = Sweep::Idle;
    for (id, raw) in records {
        let record: Value = serde_json::from_str(&raw)?;
        if !current(db, task, &record)? {
            continue;
        }
        let armed: Option<String> = {
            use rusqlite::OptionalExtension;
            db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=?
                 AND json_extract(payload_json,'$.pending')=? ORDER BY id DESC LIMIT 1",
                (task, ARMED, id),
                |r| r.get(0),
            )
            .optional()?
        };
        let armed: Option<Value> = armed.map(|raw| serde_json::from_str(&raw)).transpose()?;
        let deadline = match armed.filter(|a| a["minutes"].as_u64() == Some(minutes)) {
            Some(armed) => armed["deadline_ms"].as_i64().unwrap_or(i64::MAX),
            None => {
                let deadline = now_ms.saturating_add(minutes as i64 * 60_000);
                event_tx(
                    db,
                    task,
                    ARMED,
                    json!({"pending":id,"minutes":minutes,"armed_at_ms":now_ms,"deadline_ms":deadline}),
                )?;
                deadline
            }
        };
        if now_ms < deadline {
            if outcome == Sweep::Idle {
                outcome = Sweep::Waiting {
                    deadline_ms: deadline,
                };
            }
            continue;
        }
        let state = domain::task_tx(db, task)?.0;
        if state.terminal() || state == crate::TaskState::Paused {
            continue;
        }
        let automatic = crate::lifecycle::automatic::enabled(db, task)?;
        let (_, revision) = domain::task_tx(db, task)?;
        let members = record["members"].as_array().cloned().unwrap_or_default();
        for member in &members {
            let question = member["question_id"].as_str().unwrap_or("");
            let label = member["chosen"].as_str().unwrap_or("");
            let position = member["chosen_position"].as_u64().unwrap_or(1) as usize;
            if !answer_selected_tx(
                db,
                task,
                question,
                label,
                "text",
                None,
                Some(position.saturating_sub(1)),
            )? {
                return Err(CoreError::Refused("technical_timeout_not_applicable"));
            }
            event_tx(
                db,
                task,
                crate::lifecycle::skill_proposals::TECHNICAL_DECIDED,
                json!({"question_id":question,"question":member["question"],
                    "options":member["options"],"chosen":label,"chosen_position":position,
                    "decision_kind":"technical","reason":REASON,"timeout_minutes":minutes,
                    "deadline_ms":deadline,"automatic":automatic,"revision":revision,
                    "request_key":record["request_key"],"decided_by":"runtime"}),
            )?;
        }
        outcome = match outcome {
            Sweep::Decided(n) => Sweep::Decided(n + members.len()),
            _ => Sweep::Decided(members.len()),
        };
    }
    Ok(outcome)
}

/// Marks the questions a worker call just opened under `channel` and `key`
/// (dedup key `channel:key:index`) when the whole call qualifies.
pub fn mark_opened_worker_tx(
    db: &Connection,
    task: &str,
    channel: &str,
    key: &str,
    forms: &[QuestionForm],
    technical: &[bool],
) -> CoreResult<bool> {
    use rusqlite::OptionalExtension;
    let mut ids = Vec::new();
    for index in 0..forms.len() {
        let id: Option<String> = db
            .query_row(
                "SELECT id FROM pending_questions WHERE task_id=? AND dedup_key=? AND status='open'",
                (task, format!("{channel}:{key}:{index}")),
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else { return Ok(false) };
        ids.push(id);
    }
    mark_open_tx(db, task, key, &ids, forms, technical)
}
