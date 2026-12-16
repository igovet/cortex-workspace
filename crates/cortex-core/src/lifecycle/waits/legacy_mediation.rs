//! Restore legacy generic fallback cards from their exact retained worker question.
use super::{option_label, record_question_scope_tx, validate_forms, QuestionForm};
use crate::{lifecycle::event_tx, CoreError, CoreResult};
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};

pub(crate) struct LegacyCard {
    pub version: i64,
    pub form: QuestionForm,
    pub topic: Option<String>,
    pub asked_by: String,
    source: Value,
    obsolete_options: Vec<Value>,
}

pub(crate) fn card(db: &Connection, task: &str, question: &str) -> CoreResult<Option<LegacyCard>> {
    let mut statement = db.prepare(
        "SELECT m.id,m.payload_json,e.payload_json
         FROM pending_questions q
         JOIN runtime_events e ON e.task_id=q.task_id AND e.type='USER_QUESTION_REQUESTED'
          AND e.actor='runtime' AND json_extract(e.payload_json,'$.question_id')=q.id
          AND json_extract(e.payload_json,'$.assignment_ref')=q.assignment_ref
          AND json_extract(e.payload_json,'$.node_question')=1
          AND json_extract(e.payload_json,'$.asked_by')='runtime'
          AND json_type(e.payload_json,'$.fallback_reason')='text'
          AND json_extract(e.payload_json,'$.mediation_ref') IS NULL
         JOIN runtime_events d ON d.task_id=q.task_id AND d.type='OWNER_DECISION_REQUIRED'
          AND d.actor='runtime' AND d.id<e.id
          AND json_extract(d.payload_json,'$.id')=json_extract(e.payload_json,'$.obstacle')
          AND q.dedup_key='obstacle:'||json_extract(d.payload_json,'$.id')
          AND json_extract(d.payload_json,'$.assignment_ref')=q.assignment_ref
         JOIN runtime_events m ON m.task_id=q.task_id AND m.type='WORKER_QUESTION_MEDIATION_FAILED'
          AND m.actor='runtime' AND m.id<d.id
          AND json_extract(m.payload_json,'$.mediation_ref')=json_extract(d.payload_json,'$.mediation_ref')
          AND json_extract(m.payload_json,'$.assignment_ref')=q.assignment_ref
          AND json_extract(m.payload_json,'$.revision')=json_extract(d.payload_json,'$.revision')
          AND json_array_length(m.payload_json,'$.original_questions')=1
         WHERE q.task_id=? AND q.id=? AND (q.status='open' OR EXISTS(
           SELECT 1 FROM runtime_events r WHERE r.task_id=q.task_id
            AND r.type='WORKER_QUESTION_SOURCE_RECORDED' AND r.actor='runtime' AND r.id>e.id
            AND json_extract(r.payload_json,'$.question_id')=q.id
            AND json_extract(r.payload_json,'$.restored_legacy_mediation_event')=m.id))
         LIMIT 2",
    )?;
    let mut rows = statement.query((task, question))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let version = row.get(0)?;
    let mediation: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
    let opening: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
    if rows.next()?.is_some() {
        return Err(CoreError::Refused("worker_question_binding_changed"));
    }
    Ok(Some(from_recorded(version, &mediation, &opening)?))
}

pub(crate) fn from_recorded(
    version: i64,
    mediation: &Value,
    opening: &Value,
) -> CoreResult<LegacyCard> {
    let source = &mediation["original_questions"][0];
    let form = QuestionForm {
        question: source["question"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_question_form"))?
            .to_owned(),
        description: source["description"].as_str().map(str::to_owned),
        options: source["options"]
            .as_array()
            .ok_or(CoreError::Refused("invalid_question_form"))?
            .clone(),
    };
    validate_forms(std::slice::from_ref(&form))?;
    let obsolete_options = opening["options"]
        .as_array()
        .ok_or(CoreError::Refused("invalid_question_form"))?
        .clone();
    let asked_by = mediation["worker_role"]
        .as_str()
        .and_then(|role| role.strip_prefix("worker-"))
        .filter(|role| !role.is_empty())
        .unwrap_or("worker")
        .to_owned();
    Ok(LegacyCard {
        version,
        form,
        topic: source["topic"].as_str().map(str::to_owned),
        asked_by,
        source: source.clone(),
        obsolete_options,
    })
}

impl LegacyCard {
    pub(super) fn restore_for_answer(
        self,
        db: &Transaction<'_>,
        task: &str,
        question: &str,
        text: &str,
    ) -> CoreResult<()> {
        // ACP providers can send an old option as text without the Workspace
        // option ID/version. Never let a retired generic option act as an answer.
        let label = text.split("\n\n").next().unwrap_or_default().trim();
        if self
            .obsolete_options
            .iter()
            .any(|o| option_label(o) == Some(label))
            && !self
                .form
                .options
                .iter()
                .any(|o| option_label(o) == Some(label))
        {
            return Err(CoreError::Refused("stale_version"));
        }
        let updated = db.execute(
            "UPDATE pending_questions SET text=?,options_json=? WHERE task_id=? AND id=? AND status='open'",
            (&self.form.question, serde_json::to_string(&self.form.options)?, task, question),
        )?;
        if updated != 1 {
            return Err(CoreError::Refused("worker_question_binding_changed"));
        }
        let mut source = self.source;
        source["question_id"] = json!(question);
        source["restored_legacy_mediation_event"] = json!(self.version);
        event_tx(db, task, "WORKER_QUESTION_SOURCE_RECORDED", source)?;
        record_question_scope_tx(
            db,
            task,
            question,
            self.topic.as_deref(),
            self.form.description.as_deref(),
        )
    }
}
