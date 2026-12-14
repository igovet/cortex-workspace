//! Durable coordinator authoring for owner decisions backed by runtime evidence.
use super::{automatic::delivery, domain, event_tx};
use crate::{channels, ownership, CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

const REQUESTED: &str = "OWNER_ROUTING_QUESTION_REQUESTED";
const ADMITTED: &str = "OWNER_ROUTING_QUESTION_ADMITTED";
const SETTLED: &str = "OWNER_ROUTING_QUESTION_SETTLED";
const PREFIX: &str = "owner-routing:";

pub struct Request<'a> {
    pub kind: &'a str,
    pub facts: Value,
    pub ordered_actions: &'a [(&'a str, &'a str)],
    pub required_literals: Vec<String>,
    pub opening: Value,
    pub retry: bool,
}

pub struct Consultation {
    pub key: String,
    pub action: &'static str,
    pub packet: Value,
}

pub fn stage(db: &Transaction<'_>, task: &str, request: Request<'_>) -> CoreResult<()> {
    let (phase, revision) = domain::task_tx(db, task)?;
    if phase == TaskState::WaitingUser || phase.terminal() {
        return Err(CoreError::Refused("owner_routing_question_not_current"));
    }
    let actions = request
        .ordered_actions
        .iter()
        .map(|(id, consequence)| json!({"id":id,"consequence":consequence}))
        .collect::<Vec<_>>();
    let fingerprint = crate::digest(&serde_json::to_vec(&json!([
        request.kind,
        revision,
        phase,
        request.facts,
        actions,
        request.opening
    ]))?);
    let used_retry: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=?1 AND r.type=?2 AND r.actor='runtime'
          AND json_extract(r.payload_json,'$.fingerprint')=?3 AND json_extract(r.payload_json,'$.outcome')='retry'
          AND r.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0))",
        (task, SETTLED, &fingerprint),
        |row| row.get(0),
    )?;
    event_tx(
        db,
        task,
        REQUESTED,
        json!({
            "kind":request.kind,"phase":phase,"revision":revision,"fingerprint":fingerprint,
            "facts":request.facts,"ordered_actions":actions,"required_literals":request.required_literals,
            "opening":request.opening,"retry":request.retry && !used_retry
        }),
    )?;
    domain::apply_tx(
        db,
        task,
        super::transition::task::Command::Ask,
        Some("owner_question_authoring_pending"),
    )
}

fn active(db: &Connection, task: &str) -> CoreResult<Option<(i64, Value)>> {
    let result: Option<(i64, String)> = db.query_row(
        "SELECT r.id,r.payload_json FROM runtime_events r JOIN runtime_tasks t USING(task_id)
         WHERE r.task_id=?1 AND r.type=?2 AND r.actor='runtime' AND t.state='WAITING_USER'
          AND t.blocker='owner_question_authoring_pending'
          AND r.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type=?2 AND actor='runtime')
          AND json_extract(r.payload_json,'$.revision')=t.revision
          AND r.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
          AND NOT EXISTS(SELECT 1 FROM pending_questions q WHERE q.task_id=?1
              AND q.status='open' AND q.assignment_ref IS NULL)
          AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=?1 AND s.type=?3 AND s.id>r.id
              AND json_extract(s.payload_json,'$.basis')=r.id
              AND json_extract(s.payload_json,'$.outcome') IN ('retry','ask_owner'))
         ORDER BY r.id DESC LIMIT 1",
        (task, REQUESTED, SETTLED),
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    Ok(result
        .map(|(id, raw)| Ok::<_, serde_json::Error>((id, serde_json::from_str(&raw)?)))
        .transpose()?)
}

pub fn pending(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(active(db, task)?.is_some())
}

struct Attempt {
    admission: i64,
    action: String,
    started: i64,
    settled: Option<String>,
    ended: Option<i64>,
    epoch: i64,
}

fn last_attempt(db: &Connection, task: &str, basis: i64) -> CoreResult<Option<Attempt>> {
    Ok(db.query_row(
        "SELECT a.id,json_extract(a.payload_json,'$.action'),unixepoch(a.created_at),
           json_extract(s.payload_json,'$.outcome'),unixepoch(s.created_at),json_extract(a.payload_json,'$.owner_epoch')
         FROM runtime_events a LEFT JOIN runtime_events s ON s.task_id=a.task_id AND s.type=?4
           AND json_extract(s.payload_json,'$.admission')=a.id
         WHERE a.task_id=?1 AND a.type=?2 AND a.actor='runtime'
           AND json_extract(a.payload_json,'$.basis')=?3
         ORDER BY a.id DESC LIMIT 1",
        (task, ADMITTED, basis, SETTLED),
        |row| Ok(Attempt {
            admission: row.get(0)?,
            action: row.get(1)?,
            started: row.get(2)?,
            settled: row.get(3)?,
            ended: row.get(4)?,
            epoch: row.get(5)?,
        }),
    ).optional()?)
}

fn delivery_limit(db: &Connection, task: &str, basis: i64, request: &Value) -> CoreResult<bool> {
    if request["kind"] != delivery::KIND {
        return Ok(false);
    }
    let attempts: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=? AND actor='runtime'
          AND json_extract(payload_json,'$.basis')=?",
        (task, ADMITTED, basis),
        |row| row.get(0),
    )?;
    Ok(attempts >= super::automatic::CONSULTATION_ATTEMPT_LIMIT)
}

pub fn begin(
    db: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
) -> CoreResult<Option<Consultation>> {
    ownership::check_tx(db, task, owner)?;
    let Some((basis, request)) = active(db, task)? else {
        return Ok(None);
    };
    let last = last_attempt(db, task, basis)?;
    // A restart fences the old channel, but a decision committed before
    // takeover still belongs to this exact active request and admission.
    if let Some(attempt) = last.as_ref().filter(|a| a.settled.is_none()) {
        let key = format!("{PREFIX}{basis}:{}", attempt.admission);
        if let Some(decision) = channels::technical_recovery_decision(db, task, &key)? {
            let bound = (basis, request, attempt.admission, attempt.action.clone());
            apply_outcome(db, task, &key, bound, &decision)?;
            return Ok(None);
        }
    }
    if let Some(attempt) = last.filter(|a| a.epoch == owner.epoch) {
        let now: i64 = db.query_row("SELECT unixepoch('now')", [], |row| row.get(0))?;
        if attempt.settled.is_none() {
            if now.saturating_sub(attempt.started) < 300 {
                return Ok(None);
            }
            let key = format!("{PREFIX}{basis}:{}", attempt.admission);
            settle(db, task, owner, &key, "admission_expired")?;
            return Ok(None);
        }
        let attempts: u32 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type=?2
              AND json_extract(payload_json,'$.basis')=?3 AND json_extract(payload_json,'$.owner_epoch')=?4",
            (task, ADMITTED, basis, owner.epoch),
            |row| row.get(0),
        )?;
        let backoff = (60_i64 << attempts.saturating_sub(1).min(5)).min(1800);
        if now.saturating_sub(attempt.ended.unwrap_or(attempt.started)) < backoff {
            return Ok(None);
        }
    }
    // Takeovers recover a committed decision first and never renew the budget.
    if delivery_limit(db, task, basis, &request)? {
        delivery::input_tx(db, task, basis, &request["facts"])?;
        return Ok(None);
    }
    let action = if request["retry"] == true {
        "retry"
    } else {
        "ask_owner"
    };
    let admission = event_tx(
        db,
        task,
        ADMITTED,
        json!({
            "basis":basis,"action":action,"owner_epoch":owner.epoch
        }),
    )?;
    let key = format!("{PREFIX}{basis}:{admission}");
    let mut facts = request["facts"].clone();
    if request["kind"] == delivery::KIND {
        facts["retry"] = json!(action == "retry");
        if let Some(details) = facts["details"].as_object_mut() {
            details.remove("available_recovery_strategies");
        }
    }
    Ok(Some(Consultation {
        key,
        action,
        packet: json!({"kind":request["kind"],"facts":facts,
            "ordered_actions":request["ordered_actions"],"required_literals":request["required_literals"]}),
    }))
}

fn binding(
    db: &Connection,
    task: &str,
    key: &str,
) -> CoreResult<Option<(i64, Value, i64, String)>> {
    let Some((basis, admission)) = key
        .strip_prefix(PREFIX)
        .and_then(|ids| ids.split_once(':'))
        .and_then(|(basis, admission)| {
            Some((basis.parse::<i64>().ok()?, admission.parse::<i64>().ok()?))
        })
    else {
        return Ok(None);
    };
    if key != format!("{PREFIX}{basis}:{admission}") {
        return Ok(None);
    }
    let Some((current, request)) = active(db, task)? else {
        return Ok(None);
    };
    if current != basis {
        return Ok(None);
    }
    let epoch: i64 = db.query_row(
        "SELECT epoch FROM task_owners WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    let Some(attempt) = last_attempt(db, task, basis)? else {
        return Ok(None);
    };
    Ok(
        (attempt.epoch == epoch && attempt.admission == admission && attempt.settled.is_none())
            .then_some((basis, request, admission, attempt.action)),
    )
}

pub fn admitted(db: &Connection, task: &str, key: &str, action: &str) -> CoreResult<bool> {
    Ok(binding(db, task, key)?.is_some_and(|(_, _, _, admitted)| admitted == action))
}

pub fn actions(db: &Connection, task: &str, key: &str) -> CoreResult<Vec<String>> {
    Ok(binding(db, task, key)?
        .map(|(_, request, _, _)| {
            request["ordered_actions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|action| action["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

pub fn required_literals(db: &Connection, task: &str, key: &str) -> CoreResult<Vec<String>> {
    Ok(binding(db, task, key)?
        .map(|(_, request, _, _)| {
            request["required_literals"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|value| value.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default())
}

pub(crate) fn validate_delivery_decision(
    db: &Connection,
    task: &str,
    key: &str,
    reason: &str,
    question: Option<&channels::TechnicalRecoveryQuestion>,
) -> CoreResult<()> {
    let Some((_, request, _, _)) = binding(db, task, key)? else {
        return Err(CoreError::Refused("technical_recovery_not_current"));
    };
    if request["kind"] != delivery::KIND {
        return Ok(());
    }
    if let Some(question) = question {
        let form = json!({"question":question.text,"description":question.description,
            "options":question.stored_options()});
        super::owner_gate::check(&form)?;
        if form.to_string().to_lowercase().contains("retry now")
            || form
                .to_string()
                .to_lowercase()
                .contains("accept unverified")
        {
            return Err(CoreError::Refused(super::owner_gate::PROCESS_MATTER));
        }
    } else if !delivery::changed_approach(db, task, &request["facts"], reason)? {
        return Err(CoreError::Refused("consultation_same_approach"));
    }
    Ok(())
}

pub fn settle(
    db: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
    key: &str,
    outcome: &str,
) -> CoreResult<()> {
    ownership::check_tx(db, task, owner)?;
    let Some(bound) = binding(db, task, key)? else {
        return Ok(());
    };
    let recorded = channels::technical_recovery_decision(db, task, key)?;
    let mut outcome = recorded.as_deref().unwrap_or(outcome);
    if recorded.is_none() && matches!(outcome, "ask_owner" | "retry") {
        outcome = "decision_missing";
    }
    apply_outcome(db, task, key, bound, outcome)
}

fn apply_outcome(
    db: &Transaction<'_>,
    task: &str,
    key: &str,
    (basis, request, admission, action): (i64, Value, i64, String),
    outcome: &str,
) -> CoreResult<()> {
    if outcome == "retry" {
        if action != "retry" {
            return Err(CoreError::Refused("owner_routing_question_not_current"));
        }
        let phase = request["phase"]
            .as_str()
            .and_then(|phase| phase.parse().ok())
            .ok_or(CoreError::Refused("invalid_resume_state"))?;
        if request["kind"] == delivery::KIND {
            delivery::continue_tx(db, task, key, &request["facts"])?;
        } else {
            domain::apply_tx(
                db,
                task,
                super::transition::task::Command::RestoreQuestion(phase),
                None,
            )?;
        }
    } else if outcome == "ask_owner" {
        let question = channels::technical_recovery_question(db, task, key)?
            .ok_or(CoreError::Refused("technical_recovery_question_required"))?;
        let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
        let options = json!(question.stored_options());
        let mut opening = request["opening"].clone();
        if !opening.is_object() {
            return Err(CoreError::Refused("owner_routing_question_not_current"));
        }
        db.execute(
            "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
             VALUES (?,?,?,?,?,'open',?)",
            (&id, task, key, &question.text, options.to_string(), crate::now()),
        )?;
        opening["question_id"] = json!(id);
        opening["question"] = json!(question.text);
        opening["description"] = json!(question.description);
        opening["options"] = options;
        opening["option_actions"] = json!(question.action_ids());
        opening["resume_state"] = request["phase"].clone();
        opening["revision"] = request["revision"].clone();
        opening["asked_by"] = json!("coordinator");
        opening["technical_recovery_request"] = json!(key);
        let blocker = opening["blocker"].as_str();
        db.execute(
            "UPDATE runtime_tasks SET blocker=?,updated_at=? WHERE task_id=?",
            (blocker, crate::now(), task),
        )?;
        event_tx(db, task, "USER_QUESTION_REQUESTED", opening)?;
    } else if delivery_limit(db, task, basis, &request)? {
        delivery::input_tx(db, task, basis, &request["facts"])?;
    }
    event_tx(
        db,
        task,
        SETTLED,
        json!({
            "basis":basis,"admission":admission,"outcome":outcome,"fingerprint":request["fingerprint"]
        }),
    )?;
    Ok(())
}
