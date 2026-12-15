//! A question blocks mutations before the worker ends its turn. Release its
//! canonical reservation only at that boundary, once earlier effects settled.
use super::*;
use crate::scheduler::{policy, SchedulingPolicy};

pub(crate) fn yielded(db: &Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db
        .query_row(
            "SELECT type='WORKER_WRITE_SCOPE_YIELDED' FROM runtime_events
         WHERE task_id=? AND actor='runtime'
           AND type IN ('WORKER_WRITE_SCOPE_YIELDED','WORKER_WRITE_SCOPE_RECLAIMED')
           AND json_extract(payload_json,'$.assignment_ref')=?
         ORDER BY id DESC LIMIT 1",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

fn record(db: &Transaction<'_>, w: &Value, event: &str) -> CoreResult<()> {
    let questions: Vec<_> = match w["batch_members"].as_array() {
        Some(members) => members
            .iter()
            .map(|member| field(member, "question_id").map(str::to_owned))
            .collect::<CoreResult<_>>()?,
        None => question_ids(w),
    };
    event_tx(
        db,
        field(w, "task_id")?,
        event,
        json!({
            "wait_id":w["wait_id"],"assignment_ref":w["assignment_ref"],
            "attempt_id":w["attempt_id"],"channel_id":w["channel_id"],
            "revision":w["revision"],"node_id":w["node_id"],"question_ids":questions
        }),
    )?;
    Ok(())
}

/// Cooperative channels without an engine process can keep their session.
/// Native sessions always use retire_question_writer_tx and a confirmed exit.
pub fn poll_question_scope_tx(db: &Transaction<'_>, w: &Value) -> CoreResult<bool> {
    if !w["question_id"].is_string()
        || w["continuation_required"] == true
        || !matches!(w["status"].as_str(), Some("open" | "ready"))
    {
        return Ok(false);
    }
    let task = field(w, "task_id")?;
    let assignment = field(w, "assignment_ref")?;
    if yielded(db, task, assignment)? {
        return Ok(w["status"] == "ready" && !can_reclaim(db, w)?);
    }
    if w["status"] != "open"
        || !valid_tx(db, w)?
        || current_tx(db, task, assignment)?.as_ref() != Some(w)
    {
        return Ok(false);
    }
    let (role, stage, scope): (String, String, String) = db.query_row(
        "SELECT role,stage,scope_json FROM runtime_nodes WHERE task_id=? AND revision=?
         AND node_id=? AND assignment_ref=? AND status='running'",
        (
            task,
            w["revision"].as_i64(),
            field(w, "node_id")?,
            assignment,
        ),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if stage != "execution"
        || policy::node_read_only(
            db,
            task,
            w["revision"].as_i64().unwrap(),
            field(w, "node_id")?,
            &role,
            &stage,
        )?
        || policy::effective_scope_tx(db, task, Some(assignment), &scope)?.is_empty()
        || crate::workspace::worktrees::assignments::selected(db, task, assignment)?
    {
        return Ok(false);
    }
    // A native engine can retain direct write authority even between turns.
    // Its session loop must retire it instead of yielding a live reservation.
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capacity_reservations
         WHERE task_id=? AND assignment_ref=? AND kind='worker')",
        (task, assignment),
        |r| r.get::<_, bool>(0),
    )? || !settled(db, w, field(w, "channel_id")?)?
    {
        return Ok(true);
    }
    record(db, w, "WORKER_WRITE_SCOPE_YIELDED")?;
    Ok(false)
}

fn settled(db: &Connection, w: &Value, channel: &str) -> CoreResult<bool> {
    let task = field(w, "task_id")?;
    if crate::lifecycle::effects::claim_blocked(
        db,
        task,
        field(w, "assignment_ref")?,
        Some(field(w, "attempt_id")?),
    )? {
        return Ok(false);
    }
    let pending: bool = db.query_row(
        "WITH started AS (
           SELECT id,json_extract(payload_json,'$.ref') AS ref FROM runtime_events
           WHERE task_id=?1 AND actor='runtime' AND type='NATIVE_COMMAND_STARTED'
           AND json_extract(payload_json,'$.channel_id')=?2)
         SELECT EXISTS(SELECT 1 FROM started GROUP BY ref HAVING count(*)!=1)
         OR EXISTS(SELECT 1 FROM started s WHERE
           (SELECT count(*) FROM runtime_events f JOIN runtime_requests r
             ON r.task_id=f.task_id AND r.actor=?2
             AND r.operation IN ('command_run','outside_command','project_git')
             AND json_extract(r.result_json,'$.tool_call_ref')=s.ref
             AND json_extract(r.result_json,'$.settled')=1
             AND json_extract(r.result_json,'$.outcome') IS NOT 'unknown'
             WHERE f.task_id=?1 AND f.actor='runtime' AND f.id>s.id AND f.type='NATIVE_COMMAND_FINISHED'
             AND json_extract(f.payload_json,'$.receipt.tool_call_ref')=s.ref
             AND (r.operation='project_git' OR (
               json_extract(f.payload_json,'$.receipt.channel_id')=?2
               AND json_extract(f.payload_json,'$.receipt.request_key')=r.request_key))
             AND json_extract(f.payload_json,'$.receipt.observation.settled')=1
             AND json_extract(f.payload_json,'$.receipt.observation.outcome') IS NOT 'unknown')!=1)",
        (task,channel), |r|r.get(0))?;
    Ok(!pending)
}

fn can_reclaim(db: &Transaction<'_>, w: &Value) -> CoreResult<bool> {
    policy::NativePolicy::default().may_claim(db, field(w, "task_id")?, field(w, "node_id")?)
}

pub(super) fn reclaim(db: &Transaction<'_>, w: &Value) -> CoreResult<bool> {
    if yielded(db, field(w, "task_id")?, field(w, "assignment_ref")?)? {
        if !can_reclaim(db, w)? {
            return Ok(false);
        }
        record(db, w, "WORKER_WRITE_SCOPE_RECLAIMED")?;
    }
    Ok(true)
}

/// Preserve the question before revocation. The ordinary reservation still
/// protects the checkout until the native shutdown transaction confirms exit.
pub fn retire_question_writer_tx(
    db: &Transaction<'_>,
    w: &mut Value,
    reservation: &str,
) -> CoreResult<bool> {
    if w["status"] != "open"
        || !w["question_id"].is_string()
        || w["continuation_required"] == true
        || !valid_tx(db, w)?
    {
        return Ok(false);
    }
    let task = field(w, "task_id")?;
    let assignment = field(w, "assignment_ref")?;
    let exact: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM capacity_reservations
        WHERE task_id=? AND reservation_id=? AND assignment_ref=? AND attempt_id=?
        AND kind='worker' AND state='reserved')",
        (task, reservation, assignment, field(w, "attempt_id")?),
        |r| r.get(0),
    )?;
    if !exact
        || crate::workspace::worktrees::assignments::selected(db, task, assignment)?
        || current_tx(db, task, assignment)?.as_ref() != Some(&*w)
    {
        return Ok(false);
    }
    let mut peers = db.prepare(
        "SELECT t.task_id FROM runtime_tasks t WHERE t.task_id!=?
        AND t.state IN ('EXECUTING','REVIEWING','VERIFYING','RECONCILING','ANSWER_READY')
        AND NOT EXISTS(SELECT 1 FROM pending_deletions p WHERE p.task_id=t.task_id)
        AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=t.task_id)",
    )?;
    for peer in peers.query_map([task], |r| r.get::<_, String>(0))? {
        let peer = peer?;
        if policy::write_conflict_tx(db, &peer)?
            .is_some_and(|c| c["holder_task"] == task && c["holder_assignment"] == assignment)
        {
            if !settled(db, w, field(w, "channel_id")?)? {
                return Ok(false);
            }
            record(db, w, "WORKER_QUESTION_WRITER_RETIRING")?;
            w["continuation_required"] = json!(true);
            w["reason"] = json!("native_session_lost");
            w["writer_retiring"] = json!(true);
            change_tx(db, w)?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keep an exact reference to this node's decision even when newer decisions
/// from siblings have pushed it out of the task-wide preview.
pub fn retired_writer_answers(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
          AND type='WORKER_QUESTION_WRITER_RETIRING'
          AND json_extract(payload_json,'$.revision')=? AND json_extract(payload_json,'$.node_id')=?
          ORDER BY id DESC LIMIT 1",
            (task, revision, node),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let event: Value = serde_json::from_str(&raw)?;
    let mut sources = Vec::new();
    for id in event["question_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_questions
             WHERE task_id=? AND id=? AND status='answered' AND answer_text IS NOT NULL)",
            (task, id),
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(None);
        }
        sources.push(json!({"question":format!("{id}:question"),"answer":format!("{id}:answer")}));
    }
    Ok((!sources.is_empty()).then(||json!({
        "previous_assignment":event["assignment_ref"],"sources":sources,
        "guidance":"Read the retained questions and answers with read_source. The checkout was released to another task. Read current files again and preserve intervening edits."
    })))
}
