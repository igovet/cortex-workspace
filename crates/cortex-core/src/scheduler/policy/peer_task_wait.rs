//! An owner-sourced wait on the current state of one exact peer task.
use crate::{
    channels::Identity,
    error::refuse,
    lifecycle::{event_tx, request_tx, steering},
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

fn field<'a>(v: &'a Value, name: &str) -> CoreResult<&'a str> {
    v[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(CoreError::Refused("invalid_arguments"))
}

pub fn context(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    match db.query_row(
        "SELECT w.wait_id,w.target_task,coalesce(r.state,'UNAVAILABLE'),w.until_state,
             EXISTS(SELECT 1 FROM capacity_reservations c WHERE c.task_id=w.waiter_task
                  AND c.kind='worker' AND c.state!='released')
         FROM peer_task_waits w LEFT JOIN runtime_tasks r ON r.task_id=w.target_task WHERE w.waiter_task=?",
        [task], |row| Ok(json!({"wait_id":row.get::<_,i64>(0)?,
          "target_task_id":row.get::<_,String>(1)?,"target_state":row.get::<_,String>(2)?,
          "until":row.get::<_,String>(3)?,"status":"waiting",
          "phase":if row.get::<_,bool>(4)? {"draining"} else {"waiting"}})),
    ).optional() {
        Ok(value) => Ok(value),
        Err(rusqlite::Error::SqliteFailure(_,Some(message))) if message == "no such table: peer_task_waits" => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn reached(state: &str, until: &str) -> bool {
    state == "COMPLETED" || until == "terminal" && matches!(state, "FAILED" | "CANCELLED")
}

pub fn held(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(context(db, task)?.is_some())
}

pub(super) fn waits_for(db: &Connection, waiter: &str, target: &str) -> CoreResult<bool> {
    Ok(context(db, waiter)?.is_some_and(|wait| wait["target_task_id"] == target))
}

pub fn reconcile_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    let Some(wait) = context(db, task)? else {
        return Ok(());
    };
    let current = field(&wait, "target_state")?;
    let until = field(&wait, "until")?;
    let target_state: Option<String> = db.query_row(
        "SELECT json_extract(payload_json,'$.state') FROM runtime_events
         WHERE task_id=? AND id>? AND type='TASK_STATE_CHANGED'
           AND (json_extract(payload_json,'$.state')='COMPLETED'
                OR (?='terminal' AND json_extract(payload_json,'$.state') IN ('FAILED','CANCELLED')))
         ORDER BY id LIMIT 1",
        (field(&wait,"target_task_id")?,wait["wait_id"].as_i64(),until),|row| row.get(0),
    ).optional()?;
    if let Some(target_state) =
        target_state.or_else(|| reached(current, until).then(|| current.to_owned()))
    {
        db.execute("DELETE FROM peer_task_waits WHERE waiter_task=?", [task])?;
        event_tx(
            db,
            task,
            "PEER_TASK_WAIT_SATISFIED",
            json!({
                "wait_id":wait["wait_id"],"target_task_id":wait["target_task_id"],"target_state":target_state
            }),
        )?;
    }
    Ok(())
}

pub(super) fn register_tx(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
    target: &str,
) -> CoreResult<Value> {
    let source = field(args, "source_request")?;
    let key = field(args, "request_key")?;
    let until = field(args, "until")?;
    let task = &identity.task;
    if identity.role != "coordinator"
        || identity.stage.as_deref() != Some(steering::ACTIVE_STAGE)
        || !steering::source_was_handed(db, task, channel, source)?
    {
        return refuse("active_steering_source_not_handed");
    }
    if !matches!(until, "completed" | "terminal") {
        return refuse("invalid_arguments");
    }
    request_tx(
        db,
        task,
        &format!("active-steering:{source}"),
        key,
        "peer_task_wait",
        args,
        || {
            let state: String = db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id=?",
                [target],
                |row| row.get(0),
            )?;
            let source_event: i64 = db.query_row(
                "SELECT max(id) FROM runtime_events WHERE task_id=? AND type='USER_STEERING'
                AND json_extract(payload_json,'$.request')=?",
                (task, source),
                |row| row.get(0),
            )?;
            let original: Option<(i64,String)> = db.query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='PEER_TASK_WAIT_REGISTERED'
                AND json_extract(payload_json,'$.source_event')=? ORDER BY id LIMIT 1",
            (task,source_event), |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional()?;
            if let Some((id, raw)) = original {
                let previous: Value = serde_json::from_str(&raw)?;
                if previous["target_task_id"] != target || previous["until"] != until {
                    return refuse("peer_task_wait_source_used");
                }
                let status: Option<(String,Option<String>)> = db.query_row(
                    "SELECT type,json_extract(payload_json,'$.target_state') FROM runtime_events
                     WHERE task_id=? AND type IN ('PEER_TASK_WAIT_SATISFIED','PEER_TASK_WAIT_CANCELLED')
                       AND json_extract(payload_json,'$.wait_id')=? ORDER BY id LIMIT 1",
                    (task,id), |row| Ok((row.get(0)?,row.get(1)?)),
                ).optional()?;
                let (status, state) = match status {
                    Some((kind, observed)) if kind == "PEER_TASK_WAIT_SATISFIED" => {
                        ("satisfied", json!(observed))
                    }
                    Some(_) => ("cancelled", json!(state)),
                    None if reached(field(&previous, "target_state")?, until) => {
                        ("satisfied", previous["target_state"].clone())
                    }
                    None => ("waiting", json!(state)),
                };
                return Ok(
                    json!({"wait_id":id,"target_task_id":target,"target_state":state,"until":until,"status":status}),
                );
            }
            let source_applied: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='STEERING_APPLIED'
                  AND json_extract(payload_json,'$.request')=?)", (task,source), |row| row.get(0),
            )?;
            if source_applied {
                return refuse("peer_task_wait_source_used");
            }
            let cycle: bool = db.query_row(
                "WITH RECURSIVE edges(waiter,target) AS (
                SELECT waiter_task,target_task FROM peer_task_waits
                UNION SELECT holder_task,waiter_task FROM peer_yields WHERE status!='offered'
             ), reachable(task) AS (
                VALUES (?2) UNION SELECT e.target FROM edges e JOIN reachable r ON e.waiter=r.task
             ) SELECT EXISTS(SELECT 1 FROM reachable WHERE task=?1)",
                (task, target),
                |row| row.get(0),
            )?;
            if cycle {
                return refuse("peer_task_wait_cycle");
            }
            if held(db, task)? || super::peer_yield::held(db, task)? {
                return refuse("peer_task_wait_already_open");
            }
            let satisfied = reached(&state, until);
            let id = event_tx(
                db,
                task,
                "PEER_TASK_WAIT_REGISTERED",
                json!({
                    "source_request":source,"source_event":source_event,"target_task_id":target,
                    "target_state":state,"until":until
                }),
            )?;
            if !satisfied {
                db.execute(
                    "INSERT INTO peer_task_waits VALUES (?,?,?,?)",
                    (task, target, id, until),
                )?;
            }
            event_tx(
                db,
                task,
                "STEERING_APPLIED",
                json!({"request":source,"state":"EXECUTING","channel_id":channel,"wait_id":id}),
            )?;
            Ok(
                json!({"wait_id":id,"target_task_id":target,"target_state":state,"until":until,
            "status":if satisfied {"satisfied"} else {"waiting"}}),
            )
        },
    )
}

pub(super) fn cancel_tx(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    let source = field(args, "source_request")?;
    let key = field(args, "request_key")?;
    let id = args["wait_id"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(CoreError::Refused("invalid_arguments"))?;
    let task = &identity.task;
    if identity.role != "coordinator"
        || identity.stage.as_deref() != Some(steering::ACTIVE_STAGE)
        || !steering::source_was_handed(db, task, channel, source)?
    {
        return refuse("active_steering_source_not_handed");
    }
    request_tx(
        db,
        task,
        &format!("active-steering:{source}"),
        key,
        "peer_task_wait_cancel",
        args,
        || {
            let source_used: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='PEER_TASK_WAIT_REGISTERED'
                  AND json_extract(payload_json,'$.source_request')=?)", (task,source), |row| row.get(0),
            )?;
            if source_used {
                return refuse("peer_task_wait_source_used");
            }
            if db.execute(
                "DELETE FROM peer_task_waits WHERE waiter_task=? AND wait_id=?",
                (task, id),
            )? != 1
            {
                return refuse("peer_task_wait_not_current");
            }
            event_tx(
                db,
                task,
                "PEER_TASK_WAIT_CANCELLED",
                json!({"wait_id":id,"source_request":source}),
            )?;
            event_tx(
                db,
                task,
                "STEERING_APPLIED",
                json!({"request":source,"state":"EXECUTING","channel_id":channel,"wait_id":id}),
            )?;
            Ok(json!({"wait_id":id,"status":"cancelled"}))
        },
    )
}

pub(super) fn external_operations(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let mut statement = db.prepare(
        "SELECT json_extract(e.payload_json,'$.wait_id')
         FROM runtime_events e WHERE e.task_id=? AND e.type='WORKER_WAIT_CHANGED'
           AND json_type(e.payload_json,'$.wait_id')='text'
           AND json_extract(e.payload_json,'$.kind')='external_job'
           AND json_extract(e.payload_json,'$.status')='open'
           AND NOT EXISTS(SELECT 1 FROM runtime_events newer
             WHERE newer.task_id=e.task_id AND newer.type=e.type AND newer.id>e.id
               AND json_extract(newer.payload_json,'$.wait_id')=json_extract(e.payload_json,'$.wait_id'))
         ORDER BY e.id DESC LIMIT 8",
    )?;
    let rows = statement.query_map([task], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(json!({"wait_id":row?,"status":"open"})))
        .collect()
}
