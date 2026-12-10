//! Runtime-owned custody and scheduling for a preserved assignment merge conflict.
use crate::{
    channels::Identity,
    error::refuse,
    lifecycle::{domain, event_tx, request_tx},
    workspace::worktrees::assignments,
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub const STAGE: &str = "shared_conflict";
pub const ASSIGN: &str = "shared_conflict_assign";
pub const READ: &str = "shared_conflict_read";
pub const SUBMIT: &str = "shared_conflict_submit";
pub const ASSIGNED: &str = "SHARED_CONFLICT_ASSIGNED";
const SUBMITTED: &str = "SHARED_CONFLICT_SUBMITTED";
pub const PAGE_BYTES: usize = 96_000;
pub const FILE_BYTES: usize = 4 * 1024 * 1024;
const PAGE: &str = "shared_conflict_page";

fn page_actor(channel: &str) -> String {
    format!("conflict-pages:{channel}")
}

fn page_prefix(path: &str) -> String {
    crate::digest(path.as_bytes())
}

fn last_page(
    db: &Connection,
    task: &str,
    actor: &str,
    prefix: &str,
) -> CoreResult<Option<(u32, bool)>> {
    Ok(db
        .query_row(
            "SELECT json_extract(result_json,'$.end'),json_extract(result_json,'$.complete')
         FROM runtime_requests WHERE task_id=? AND actor=? AND operation=? AND request_key GLOB ?
         ORDER BY request_key DESC LIMIT 1",
            (task, actor, PAGE, format!("{prefix}:*")),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn append_page(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    conflict: &Value,
    page: &Value,
) -> CoreResult<Value> {
    let path = string(page, "path")?;
    let text = string(page, "text")?;
    let offset = page["offset"]
        .as_u64()
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
    let complete = page["complete"]
        .as_bool()
        .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
    let end = offset
        .checked_add(text.len())
        .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
    if !conflict["paths"]
        .as_array()
        .is_some_and(|paths| paths.iter().any(|entry| entry == path))
        || text.contains('\0')
        || text.len() > PAGE_BYTES
        || end > FILE_BYTES
        || text.is_empty() && (!complete || offset != 0)
    {
        return refuse("invalid_shared_conflict");
    }
    let actor = page_actor(channel);
    let prefix = page_prefix(path);
    let (expected, final_page) = last_page(db, task, &actor, &prefix)?.unwrap_or_default();
    if final_page || offset != expected as usize {
        return refuse("shared_conflict_page_offset");
    }
    let bytes =
        json!({"path":path,"offset":offset,"end":end,"complete":complete,"text":text}).to_string();
    let digest = crate::digest(bytes.as_bytes());
    db.execute(
        "INSERT INTO runtime_requests(task_id,actor,request_key,operation,digest,result_json)
         VALUES (?,?,?,?,?,?)",
        (
            task,
            actor,
            format!("{prefix}:{offset:08}"),
            PAGE,
            digest,
            bytes,
        ),
    )?;
    Ok(
        json!({"accepted":true,"conflict_id":conflict["conflict_id"],"path":path,
        "next_offset":end,"complete":complete}),
    )
}

fn sealed_files(
    db: &Connection,
    task: &str,
    channel: &str,
    paths: &[Value],
) -> CoreResult<serde_json::Map<String, Value>> {
    let actor = page_actor(channel);
    let mut statement = db.prepare(
        "SELECT digest,result_json FROM runtime_requests WHERE task_id=? AND actor=? AND operation=?
         AND request_key GLOB ? ORDER BY request_key",
    )?;
    let mut files = serde_json::Map::new();
    for path in paths {
        let path = path
            .as_str()
            .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
        let prefix = page_prefix(path);
        if last_page(db, task, &actor, &prefix)?.is_none_or(|(_, complete)| !complete) {
            return refuse("shared_conflict_pages_incomplete");
        }
        let mut rows = statement.query((task, &actor, PAGE, format!("{prefix}:*")))?;
        let mut content = String::new();
        let mut complete = false;
        while let Some(row) = rows.next()? {
            let digest: String = row.get(0)?;
            let raw: String = row.get(1)?;
            let page: Value = serde_json::from_str(&raw)?;
            if complete
                || digest != crate::digest(raw.as_bytes())
                || page["path"] != path
                || page["offset"] != content.len()
            {
                return refuse("invalid_shared_conflict");
            }
            content.push_str(string(&page, "text")?);
            if page["end"] != content.len() || content.len() > FILE_BYTES {
                return refuse("invalid_shared_conflict");
            }
            complete = page["complete"] == true;
        }
        if !complete {
            return refuse("shared_conflict_pages_incomplete");
        }
        files.insert(path.to_owned(), json!(content));
    }
    Ok(files)
}

pub fn designated_node(db: &Connection, task: &str, conflict: &str) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.node') FROM runtime_events
         WHERE task_id=? AND type=? AND json_extract(payload_json,'$.conflict_id')=?
         ORDER BY id DESC LIMIT 1",
            (task, ASSIGNED, conflict),
            |row| row.get(0),
        )
        .optional()?)
}

pub fn pending(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    if domain::task_tx(db, task)?.0 != TaskState::Executing {
        return Ok(None);
    }
    let Some(conflict) = assignments::active_conflict(db, task)? else {
        return Ok(None);
    };
    let id = string(&conflict, "conflict_id")?;
    Ok(designated_node(db, task, id)?.is_none().then_some(conflict))
}

fn string<'a>(value: &'a Value, key: &str) -> CoreResult<&'a str> {
    value[key]
        .as_str()
        .ok_or(CoreError::Refused("invalid_shared_conflict"))
}

pub fn assign_tx(
    db: &Transaction<'_>,
    i: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    if i.role != "coordinator" || i.stage.as_deref() != Some(STAGE) {
        return refuse("shared_conflict_authority");
    }
    let conflict_id = string(args, "conflict_id")?;
    request_tx(
        db,
        &i.task,
        channel,
        string(args, "request_key")?,
        ASSIGN,
        args,
        || {
            let issued: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='SHARED_CONFLICT_COORDINATOR_STARTED'
             AND json_extract(payload_json,'$.channel_id')=? AND json_extract(payload_json,'$.conflict_id')=?)",
            (&i.task, channel, conflict_id), |row| row.get(0),
        )?;
            let Some(conflict) = pending(db, &i.task)? else {
                return refuse("shared_conflict_not_current");
            };
            if !issued || conflict["conflict_id"] != conflict_id {
                return refuse("shared_conflict_not_current");
            }
            let (_, revision) = domain::task_tx(db, &i.task)?;
            let paths = conflict["paths"]
                .as_array()
                .filter(|paths| !paths.is_empty())
                .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
            let node = format!(
                "_shared_conflict_{}",
                &crate::digest(conflict_id.as_bytes())[..24]
            );
            let objective = "Reconcile the exact retained base, target and incoming file versions. Use shared_conflict_read and inspect all pages from each side. Preserve supported changes from both workers. Submit the full file resolutions with shared_conflict_submit, then publish the normal result. The runtime applies and independently reviews the submitted bytes.";
            db.execute(
            "INSERT INTO runtime_nodes VALUES (?,?,?,'worker-backend-dev',?,'[]',?,'execution','pending',NULL,NULL)",
            (&i.task, revision, &node, objective, Value::Array(paths.clone()).to_string()),
        )?;
            event_tx(
                db,
                &i.task,
                ASSIGNED,
                json!({
                    "revision":revision,"node":node,"conflict_id":conflict_id,
                    "source_assignment_ref":conflict["assignment_ref"],"paths":paths
                }),
            )?;
            Ok(json!({"accepted":true,"node":node,"conflict_id":conflict_id}))
        },
    )
}

pub fn resolver_conflict(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    let Some(conflict) = assignments::active_conflict(db, task)? else {
        return Ok(None);
    };
    let id = string(&conflict, "conflict_id")?;
    let Some(node) = designated_node(db, task, id)? else {
        return Ok(None);
    };
    let matches: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.node_id=? AND n.assignment_ref=?)",
        (task, node, assignment),
        |row| row.get(0),
    )?;
    Ok(matches.then_some(conflict))
}

pub fn require_resolver(db: &Connection, i: &Identity, args: &Value) -> CoreResult<Value> {
    let assignment = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("shared_conflict_authority"))?;
    let conflict = resolver_conflict(db, &i.task, assignment)?
        .ok_or(CoreError::Refused("shared_conflict_authority"))?;
    if i.role != "worker" || !i.read_only || conflict["conflict_id"] != args["conflict_id"] {
        return refuse("shared_conflict_authority");
    }
    Ok(conflict)
}

fn submitted(
    db: &Connection,
    task: &str,
    attempt: &str,
    conflict: &str,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=?
         AND json_extract(payload_json,'$.attempt')=? AND json_extract(payload_json,'$.conflict_id')=?
         ORDER BY id DESC LIMIT 1",
        (task, SUBMITTED, attempt, conflict), |row| row.get(0),
    ).optional()?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(Into::into))
        .transpose()
}

pub fn submit_tx(
    db: &Transaction<'_>,
    i: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    let conflict = require_resolver(db, i, args)?;
    let id = string(&conflict, "conflict_id")?;
    request_tx(
        db,
        &i.task,
        channel,
        string(args, "request_key")?,
        SUBMIT,
        args,
        || {
            if submitted(db, &i.task, &i.attempt, id)?.is_some() {
                return refuse("shared_conflict_already_submitted");
            }
            if let Some(page) = args.get("page") {
                return append_page(db, &i.task, channel, &conflict, page);
            }
            let paths = conflict["paths"]
                .as_array()
                .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
            if let Some(path) = args["reset_path"].as_str() {
                if !paths.iter().any(|entry| entry == path) {
                    return refuse("invalid_shared_conflict");
                }
                db.execute(
                    "DELETE FROM runtime_requests WHERE task_id=? AND actor=? AND operation=? AND request_key GLOB ?",
                    (&i.task, page_actor(channel), PAGE, format!("{}:*", page_prefix(path))),
                )?;
                return Ok(json!({"accepted":true,"conflict_id":id,"path":path,"next_offset":0}));
            }
            let files = if args["seal"] == true {
                sealed_files(db, &i.task, channel, paths)?
            } else {
                let items = args["files"]
                    .as_array()
                    .ok_or(CoreError::Refused("invalid_shared_conflict"))?;
                let mut files = serde_json::Map::new();
                let mut size = 0usize;
                for file in items {
                    let path = string(file, "path")?;
                    let body = string(file, "text")?;
                    size = size.saturating_add(body.len());
                    if body.contains('\0') || files.insert(path.to_owned(), json!(body)).is_some() {
                        return refuse("invalid_shared_conflict");
                    }
                }
                if size > 2 * PAGE_BYTES
                    || files.len() != paths.len()
                    || paths
                        .iter()
                        .any(|path| path.as_str().is_none_or(|path| !files.contains_key(path)))
                {
                    return refuse("invalid_shared_conflict");
                }
                files
            };
            let files = Value::Object(files);
            let bytes = files.to_string();
            let digest = crate::digest(bytes.as_bytes());
            // Retain payload privately in a request receipt. Lifecycle events carry
            // identifiers and digests only so file text never enters event projections.
            event_tx(
                db,
                &i.task,
                SUBMITTED,
                json!({
                    "conflict_id":id,"assignment_ref":i.assignment,"attempt":i.attempt,
                    "actor":channel,"owner_epoch":i.epoch,"request_key":args["request_key"],"sha256":digest
                }),
            )?;
            db.execute(
            "INSERT INTO runtime_requests(task_id,actor,request_key,operation,digest,result_json)
             VALUES (?,?,?,'shared_conflict_payload',?,?)",
            (&i.task, format!("conflict-private:{channel}"), id, &digest, bytes),
        )?;
            Ok(json!({"accepted":true,"conflict_id":id,"sha256":digest}))
        },
    )
}

pub fn require_submission(db: &Connection, i: &Identity) -> CoreResult<()> {
    if let Some(assignment) = &i.assignment {
        if let Some(conflict) = resolver_conflict(db, &i.task, assignment)? {
            if submitted(db, &i.task, &i.attempt, string(&conflict, "conflict_id")?)?.is_none() {
                return refuse("shared_conflict_submission_required");
            }
        }
    }
    Ok(())
}

/// A draft proposal grants no write authority. Only the completed, revoked
/// resolver attempt with confirmed process exit can supply integration bytes.
pub fn settled_resolution(
    db: &Connection,
    task: &str,
    conflict: &Value,
) -> CoreResult<Option<Value>> {
    let id = string(conflict, "conflict_id")?;
    let Some(node) = designated_node(db, task, id)? else {
        return Ok(None);
    };
    let attempt: Option<(String, String, String, i64)> = db.query_row(
        "SELECT p.attempt_id,p.channel_id,n.assignment_ref,p.owner_epoch FROM runtime_nodes n
         JOIN runtime_tasks t ON t.task_id=n.task_id AND t.revision=n.revision
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN capacity_reservations r ON r.task_id=p.task_id AND r.attempt_id=p.attempt_id
         JOIN trusted_channels c ON c.task_id=p.task_id AND c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id
         WHERE n.task_id=? AND n.node_id=? AND t.state='EXECUTING'
           AND n.status='completed' AND n.result_json IS NOT NULL AND p.status='terminated'
           AND r.assignment_ref=n.assignment_ref AND r.state='released' AND r.release_observation='process_exited'
           AND c.assignment_id=n.assignment_ref AND c.revoked_at IS NOT NULL
           AND c.owner_epoch=p.owner_epoch AND c.role='worker' AND p.role_id=n.role
           AND NOT EXISTS(SELECT 1 FROM attempt_process_registry q
               WHERE q.task_id=p.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)",
        (task, node), |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?;
    let Some((attempt, channel, assignment, epoch)) = attempt else {
        return Ok(None);
    };
    let receipt = submitted(db, task, &attempt, id)?
        .ok_or(CoreError::Refused("shared_conflict_submission_required"))?;
    if receipt["actor"] != channel
        || receipt["assignment_ref"] != assignment
        || receipt["owner_epoch"] != epoch
    {
        return refuse("shared_conflict_authority");
    }
    let (digest, raw): (String, String) = db.query_row(
        "SELECT digest,result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?
         AND operation='shared_conflict_payload'",
        (task, format!("conflict-private:{channel}"), id), |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if receipt["sha256"] != digest || crate::digest(raw.as_bytes()) != digest {
        return refuse("invalid_shared_conflict");
    }
    Ok(Some(serde_json::from_str(&raw)?))
}
