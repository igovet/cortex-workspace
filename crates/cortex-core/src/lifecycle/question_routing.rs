//! Durable coordinator authoring for owner decisions backed by runtime evidence.
use super::{domain, event_tx};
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
    domain::state_tx(
        db,
        task,
        TaskState::WaitingUser,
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

fn last_attempt(
    db: &Connection,
    task: &str,
    basis: i64,
    epoch: i64,
) -> CoreResult<Option<(i64, String, i64, Option<String>, Option<i64>)>> {
    Ok(db.query_row(
        "SELECT a.id,json_extract(a.payload_json,'$.action'),unixepoch(a.created_at),
           json_extract(s.payload_json,'$.outcome'),unixepoch(s.created_at)
         FROM runtime_events a LEFT JOIN runtime_events s ON s.task_id=a.task_id AND s.type=?5
           AND json_extract(s.payload_json,'$.admission')=a.id
         WHERE a.task_id=?1 AND a.type=?2 AND a.actor='runtime'
           AND json_extract(a.payload_json,'$.basis')=?3 AND json_extract(a.payload_json,'$.owner_epoch')=?4
         ORDER BY a.id DESC LIMIT 1",
        (task, ADMITTED, basis, epoch, SETTLED),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
    ).optional()?)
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
    if let Some((admission, _, started, settled, ended)) =
        last_attempt(db, task, basis, owner.epoch)?
    {
        let now: i64 = db.query_row("SELECT unixepoch('now')", [], |row| row.get(0))?;
        let key = format!("{PREFIX}{basis}:{admission}");
        // A decision may have committed just before the host stopped. Reconcile
        // that receipt through the original admission before issuing a turn.
        if settled.is_none() {
            if let Some(decision) = channels::technical_recovery_decision(db, task, &key)? {
                settle(db, task, owner, &key, &decision)?;
                return Ok(None);
            }
            if now.saturating_sub(started) < 300 {
                return Ok(None);
            }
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
        if now.saturating_sub(ended.unwrap_or(started)) < backoff {
            return Ok(None);
        }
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
    Ok(Some(Consultation {
        key,
        action,
        packet: json!({"kind":request["kind"],"facts":request["facts"],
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
    let epoch = db.query_row(
        "SELECT epoch FROM task_owners WHERE task_id=?",
        [task],
        |row| row.get(0),
    )?;
    let Some((latest, action, _, None, _)) = last_attempt(db, task, basis, epoch)? else {
        return Ok(None);
    };
    Ok((latest == admission).then_some((basis, request, admission, action)))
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

pub fn settle(
    db: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
    key: &str,
    outcome: &str,
) -> CoreResult<()> {
    ownership::check_tx(db, task, owner)?;
    let Some((basis, request, admission, action)) = binding(db, task, key)? else {
        return Ok(());
    };
    let recorded = channels::technical_recovery_decision(db, task, key)?;
    let mut outcome = recorded.as_deref().unwrap_or(outcome);
    if recorded.is_none() && matches!(outcome, "ask_owner" | "retry") {
        outcome = "decision_missing";
    }
    if outcome == "retry" {
        if action != "retry" {
            return Err(CoreError::Refused("owner_routing_question_not_current"));
        }
        let phase = request["phase"]
            .as_str()
            .and_then(|phase| phase.parse().ok())
            .ok_or(CoreError::Refused("invalid_resume_state"))?;
        domain::state_tx(db, task, phase, None)?;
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
