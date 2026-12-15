//! Runtime-owned, bounded coordinator-to-coordinator messages.
//!
//! This is deliberately separate from owner steering: the authenticated
//! channel is the source principal, and a message can only target a task in
//! the same Workspace project.  No model or task can impersonate the owner.

use crate::{
    channels::Identity,
    error::refuse,
    lifecycle::request_tx,
    store::journal::peer::{self as bodies, MAX_BODY},
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub const PEER_COORDINATION: &str = "peer_coordination";
const MAX_PROMPT_MESSAGES: usize = 20;
const MAX_PROMPT_BYTES: usize = 24_000;

fn text<'a>(v: &'a Value, key: &str) -> CoreResult<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or(CoreError::Refused("invalid_arguments"))
}

fn project(db: &Connection, runtime_task: &str) -> CoreResult<String> {
    db.query_row(
        "SELECT t.project_id FROM workspace_executions e
         JOIN workspace_tasks t ON t.task_id=e.task_id AND t.execution_id=e.execution_id
         WHERE e.runtime_task_id=?",
        [runtime_task],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(CoreError::Refused("peer_task_unbound"))
}

fn runtime_for(db: &Connection, id: &str) -> CoreResult<String> {
    db.query_row(
        "SELECT e.runtime_task_id FROM workspace_tasks t
         JOIN workspace_executions e ON e.task_id=t.task_id AND e.execution_id=t.execution_id
         WHERE t.task_id=?1 OR e.runtime_task_id=?1",
        [id],
        |r| r.get(0),
    )
    .optional()?
    .ok_or(CoreError::Refused("peer_target_outside_project"))
}

fn same_project(db: &Connection, source: &str, target: &str) -> CoreResult<()> {
    if source == target {
        return refuse("peer_target_self");
    }
    let shares_owner: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_owners a JOIN task_owners b USING(owner_ref)
                       WHERE a.task_id=? AND b.task_id=?)",
        (source, target),
        |r| r.get(0),
    )?;
    if !shares_owner || project(db, source)? != project(db, target)? {
        return refuse("peer_target_outside_project");
    }
    Ok(())
}

fn send(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
    target: &str,
    kind: &str,
    parent: Option<&str>,
) -> CoreResult<Value> {
    let body = text(args, "body")?;
    if serde_json::to_vec(body)?.len().saturating_sub(2) > MAX_BODY {
        return refuse("peer_message_too_large");
    }
    same_project(db, &identity.task, target)?;
    let recipient_state: String = db.query_row(
        "SELECT state FROM runtime_tasks WHERE task_id=?",
        [target],
        |r| r.get(0),
    )?;
    if matches!(
        recipient_state.as_str(),
        "COMPLETED" | "CANCELLED" | "FAILED"
    ) {
        return refuse("peer_target_ended");
    }
    let key = text(args, "request_key")?;
    let id = format!("pm_{}", uuid::Uuid::new_v4().simple());
    db.execute(
        "INSERT INTO peer_messages(message_id,request_key,source_task_id,source_assignment_ref,
         source_attempt_id,source_channel_id,source_owner_epoch,target_task_id,in_reply_to,
         kind,body,state,created_at) VALUES (?,?,?,?,?,?,?,?,?,?,'','pending',?)",
        (
            &id,
            key,
            &identity.task,
            identity.assignment.as_deref(),
            &identity.attempt,
            channel,
            identity.epoch,
            target,
            parent,
            kind,
            crate::now(),
        ),
    )?;
    let body = bodies::store(db, &id, body)?;
    db.execute(
        "UPDATE peer_messages SET body=? WHERE message_id=?",
        (body, &id),
    )?;
    let envelope = json!({"message_id":id,"kind":kind,"source_task_id":identity.task,
                          "target_task_id":target,"in_reply_to":parent});
    crate::lifecycle::event_tx(db, &identity.task, "PEER_MESSAGE_SENT", envelope.clone())?;
    crate::lifecycle::event_tx(db, target, "PEER_MESSAGE_AVAILABLE", envelope)?;
    Ok(
        json!({"message_id":id,"status":"queued","recipient_state":recipient_state,"source_task_id":identity.task,"target_task_id":target}),
    )
}

pub fn peer_coordination(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    if identity.role != "coordinator" {
        return refuse("wrong_channel");
    }
    let action = text(args, "action")?;
    match action {
        "context" | "discover" | "inbox" => read_peer_coordination(db, identity, args),
        "send" | "reply" => request_tx(
            db,
            &identity.task,
            channel,
            text(args, "request_key")?,
            PEER_COORDINATION,
            args,
            || {
                if action == "reply" {
                    let parent = text(args, "message_id")?;
                    let target: String = db.query_row(
                        "SELECT source_task_id FROM peer_messages WHERE message_id=? AND target_task_id=?",
                        (parent, &identity.task), |r| r.get(0),
                    ).optional()?.ok_or(CoreError::Refused("peer_message_not_found"))?;
                    return send(db, identity, channel, args, &target, "reply", Some(parent));
                }
                let kind = args["kind"].as_str().unwrap_or("inform");
                if !matches!(kind, "inform" | "ask") {
                    return refuse("invalid_arguments");
                }
                let target = runtime_for(db, text(args, "target_task_id")?)?;
                send(db, identity, channel, args, &target, kind, None)
            },
        ),
        "wait_for_task" => {
            let target = runtime_for(db, text(args, "target_task_id")?)?;
            same_project(db, &identity.task, &target)?;
            super::peer_task_wait::register_tx(db, identity, channel, args, &target)
        }
        "cancel_task_wait" => super::peer_task_wait::cancel_tx(db, identity, channel, args),
        "yield_offer" | "yield_accept" | "yield_decline" | "yield_withdraw" => request_tx(
            db,
            &identity.task,
            channel,
            text(args, "request_key")?,
            PEER_COORDINATION,
            args,
            || {
                super::peer_yield::tool_action_tx(
                    db,
                    &identity.task,
                    action,
                    args,
                    |target| {
                        let target = runtime_for(db, target)?;
                        same_project(db, &identity.task, &target)?;
                        Ok(target)
                    },
                    |target, kind, body| {
                        same_project(db, &identity.task, target)?;
                        send(
                            db,
                            identity,
                            channel,
                            &json!({"request_key":args["request_key"],"body":body}),
                            target,
                            kind,
                            None,
                        )
                    },
                )
            },
        ),
        _ => refuse("invalid_arguments"),
    }
}

pub fn read_peer_coordination(
    db: &Connection,
    identity: &Identity,
    args: &Value,
) -> CoreResult<Value> {
    if identity.role != "coordinator" {
        return refuse("wrong_channel");
    }
    match text(args, "action")? {
        "context" => {
            let target = runtime_for(db, text(args, "target_task_id")?)?;
            same_project(db, &identity.task, &target)?;
            let summary = db.query_row(
                "SELECT substr(goal,1,1600),state,substr(blocker,1,480),revision
                 FROM runtime_tasks WHERE task_id=?", [&target],
                |r| Ok(json!({"goal":r.get::<_,String>(0)?, "state":r.get::<_,String>(1)?,
                              "blocker":r.get::<_,Option<String>>(2)?, "revision":r.get::<_,i64>(3)?})),
            )?;
            let mut query = db.prepare(
                "SELECT role,substr(objective,1,320) FROM runtime_nodes
                 WHERE task_id=? AND revision=? AND status='running' ORDER BY node_id LIMIT 8",
            )?;
            let active = query
                .query_map((&target, summary["revision"].as_i64()), |r| {
                    Ok(json!({"role":r.get::<_,String>(0)?, "objective":r.get::<_,String>(1)?}))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let external_operations = super::peer_task_wait::external_operations(db, &target)?;
            Ok(json!({"task_id":target,"summary":summary,"active":active,
                "task_wait":super::peer_task_wait::context(db,&target)?,"external_operation_waits":external_operations}))
        }
        "discover" => {
            let p = project(db, &identity.task)?;
            let limit = args["limit"].as_u64().unwrap_or(20).min(50) as i64;
            let after = args["cursor"]
                .as_str()
                .unwrap_or("0")
                .parse::<i64>()
                .map_err(|_| CoreError::Refused("invalid_cursor"))?;
            let sprint = args["sprint_id"].as_str();
            let mut s = db.prepare("SELECT w.sequence,w.task_id,e.runtime_task_id,substr(w.description,1,240),r.state FROM workspace_tasks w JOIN workspace_executions e ON e.task_id=w.task_id AND w.execution_id=e.execution_id LEFT JOIN runtime_tasks r ON r.task_id=e.runtime_task_id LEFT JOIN workspace_task_options o ON o.task_id=w.task_id WHERE w.project_id=?1 AND e.runtime_task_id<>?2 AND EXISTS(SELECT 1 FROM task_owners a JOIN task_owners b USING(owner_ref) WHERE a.task_id=?2 AND b.task_id=e.runtime_task_id) AND w.sequence>?3 AND (? IS NULL OR json_extract(o.options_json,'$.sprintWorktree.sprintId')=? OR json_extract(o.options_json,'$.sprintDeliverables.sprintId')=?) ORDER BY w.sequence LIMIT ?")?;
            let mut rows = s.query_map((&p,&identity.task,after,sprint,sprint,sprint,limit+1), |r| Ok(json!({"sequence":r.get::<_,i64>(0)?,"task_id":r.get::<_,String>(1)?,"runtime_task_id":r.get::<_,String>(2)?,"description":r.get::<_,String>(3)?,"state":r.get::<_,Option<String>>(4)?})))?.collect::<Result<Vec<_>,_>>()?;
            let more = rows.len() > limit as usize;
            rows.truncate(limit as usize);
            let next_cursor = if more {
                rows.last()
                    .and_then(|v| v["sequence"].as_i64())
                    .map(|n| n.to_string())
            } else {
                None
            };
            Ok(json!({"project_id":p,"sprint_id":sprint,"tasks":rows,"next_cursor":next_cursor}))
        }
        "inbox" => {
            let limit = args["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
            let before = args["cursor"]
                .as_str()
                .map(str::parse::<i64>)
                .transpose()
                .map_err(|_| CoreError::Refused("invalid_cursor"))?
                .unwrap_or(i64::MAX);
            let mut query = db.prepare(
                "SELECT id,message_id,kind,source_task_id,target_task_id,in_reply_to,body,state,created_at
                 FROM peer_messages WHERE target_task_id=? AND id<? ORDER BY id DESC LIMIT ?",
            )?;
            let mut messages = query.query_map((&identity.task,before,(limit+1) as i64), |r| {
                Ok((r.get::<_,i64>(0)?,r.get::<_,rusqlite::types::Value>(6)?,json!({
                    "message_id":r.get::<_,String>(1)?, "kind":r.get::<_,String>(2)?,
                    "source_task_id":r.get::<_,String>(3)?, "target_task_id":r.get::<_,String>(4)?,
                    "in_reply_to":r.get::<_,Option<String>>(5)?,
                    "state":r.get::<_,String>(7)?, "created_at":r.get::<_,String>(8)?
                })))
            })?.collect::<Result<Vec<_>,_>>()?;
            let more = messages.len() > limit;
            messages.truncate(limit);
            let next_cursor = messages
                .last()
                .filter(|_| more)
                .map(|(id, _, _)| id.to_string());
            let messages = messages
                .into_iter()
                .map(|(_, body, message)| hydrate(db, message, body))
                .collect::<CoreResult<Vec<_>>>()?;
            Ok(json!({"messages":messages,"next_cursor":next_cursor}))
        }
        _ => refuse("invalid_arguments"),
    }
}

fn hydrate(db: &Connection, mut message: Value, body: rusqlite::types::Value) -> CoreResult<Value> {
    let body = bodies::resolve(db, text(&message, "message_id")?, body)?;
    message["body"] = Value::String(body);
    Ok(message)
}

type HandoffRow = (rusqlite::types::Value, Value);

/// Each hydrated body is bound to the message ID and journal digest in its
/// ordered row envelope. Legacy rows bind the exact inline text.
pub struct PreparedPeerHandoff {
    identity: Identity,
    channel: String,
    rows: Vec<HandoffRow>,
    messages: Vec<Value>,
}

fn handoff_rows(
    db: &Connection,
    identity: &Identity,
    channel: &str,
) -> CoreResult<Vec<HandoffRow>> {
    if identity.role != "coordinator" {
        return Ok(Vec::new());
    }
    let from = if identity.stage.as_deref() == Some("peer_coordination") {
        db.query_row(
            "SELECT json_extract(payload_json,'$.through') FROM runtime_events
              WHERE task_id=? AND type='PEER_COORDINATOR_STARTED'
                AND json_extract(payload_json,'$.channel_id')=? ORDER BY id DESC LIMIT 1",
            (&identity.task, channel),
            |row| row.get::<_, i64>(0),
        )?
    } else {
        0
    };
    let mut stmt = db.prepare(
        "SELECT message_id,kind,source_task_id,source_assignment_ref,source_attempt_id,
                source_channel_id,target_task_id,target_assignment_ref,target_attempt_id,
                in_reply_to,body,state,created_at
           FROM peer_messages m
          WHERE m.target_task_id=?1 AND m.state='pending' AND m.id>=?5
            AND (m.target_attempt_id IS NULL OR m.target_attempt_id=?2)
            AND NOT EXISTS (
                SELECT 1 FROM runtime_events h
                 WHERE h.task_id=?1 AND h.type='PEER_MESSAGE_HANDED'
                   AND json_extract(h.payload_json,'$.message_id')=m.message_id
                   AND json_extract(h.payload_json,'$.attempt_id')=?2
                   AND json_extract(h.payload_json,'$.session_id')=coalesce(?3,'') )
          ORDER BY m.id
          LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(
            (
                &identity.task,
                &identity.attempt,
                identity.session.as_deref().unwrap_or(""),
                MAX_PROMPT_MESSAGES as i64,
                from,
            ),
            |r| {
                Ok((
                    r.get::<_, rusqlite::types::Value>(10)?,
                    json!({
                        "message_id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?,
                        "source_task_id": r.get::<_, String>(2)?,
                        "source_assignment_ref": r.get::<_, Option<String>>(3)?,
                        "source_attempt_id": r.get::<_, String>(4)?,
                        "source_channel_id": r.get::<_, String>(5)?,
                        "target_task_id": r.get::<_, String>(6)?,
                        "target_assignment_ref": r.get::<_, Option<String>>(7)?,
                        "target_attempt_id": r.get::<_, Option<String>>(8)?,
                        "in_reply_to": r.get::<_, Option<String>>(9)?,
                        "state": r.get::<_, String>(11)?,
                        "created_at": r.get::<_, String>(12)?
                    }),
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Resolve the bounded prompt outside the project writer.
pub fn prepare_handoff(
    db: &Connection,
    identity: &Identity,
    channel: &str,
) -> CoreResult<PreparedPeerHandoff> {
    let rows = handoff_rows(db, identity, channel)?;
    let mut messages = Vec::new();
    let mut bytes = 0usize;
    for (body, message) in &rows {
        let message = hydrate(db, message.clone(), body.clone())?;
        let size = serde_json::to_vec(&message)?.len();
        if !messages.is_empty() && bytes.saturating_add(size) > MAX_PROMPT_BYTES {
            break;
        }
        bytes = bytes.saturating_add(size);
        messages.push(message);
    }
    Ok(PreparedPeerHandoff {
        identity: identity.clone(),
        channel: channel.to_owned(),
        rows,
        messages,
    })
}

/// Claim the same ordered set after reauthentication by the caller. A new
/// attempt can reclaim a message that was handed but never delivered.
pub fn handoff_tx(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    prepared: PreparedPeerHandoff,
) -> CoreResult<Vec<Value>> {
    if &prepared.identity != identity || prepared.channel != channel {
        return refuse("channel_identity_changed");
    }
    if handoff_rows(db, identity, channel)? != prepared.rows {
        return refuse("peer_handoff_changed");
    }
    for message in &prepared.messages {
        crate::lifecycle::event_tx(
            db,
            &identity.task,
            "PEER_MESSAGE_HANDED",
            json!({
                "message_id": message["message_id"], "attempt_id": identity.attempt,
                "session_id": identity.session,
                "channel_id": channel, "source_task_id": message["source_task_id"],
                "kind": message["kind"]
            }),
        )?;
    }
    Ok(prepared.messages)
}

/// Confirm processing only after the peer envelope was included in a prompt
/// transmitted to the authenticated coordinator channel.  Repeating this
/// after a restart is idempotent and never changes a message owned by another
/// task.
pub fn confirm_delivery_tx(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    messages: &[Value],
) -> CoreResult<()> {
    for message in messages {
        let id = text(message, "message_id")?;
        let changed = db.execute(
            "UPDATE peer_messages SET state='read',read_at=?1
               WHERE message_id=?2 AND target_task_id=?3 AND state='pending'",
            (crate::now(), id, &identity.task),
        )?;
        if changed != 0 {
            crate::lifecycle::event_tx(
                db,
                &identity.task,
                "PEER_MESSAGE_DELIVERED",
                json!({"message_id":id,"attempt_id":identity.attempt,"channel_id":channel,
                       "source_task_id":message["source_task_id"],"kind":message["kind"]}),
            )?;
        }
    }
    Ok(())
}

/// Human-readable, provenance-preserving prompt section.  The source IDs are
/// runtime-derived values; the body is explicitly not owner/user input.
pub fn guidance_prompt(messages: &[Value]) -> String {
    let mut out = String::from(
        "Peer task messages (runtime-delivered; these are from other tasks, not the owner):\n",
    );
    for message in messages {
        let envelope = json!({
            "source_task_id": message["source_task_id"],
            "source_attempt_id": message["source_attempt_id"],
            "kind": message["kind"],
            "message_id": message["message_id"],
            "in_reply_to": message["in_reply_to"],
            "body": message["body"]
        });
        out.push_str(&envelope.to_string());
        out.push('\n');
    }
    out
}
